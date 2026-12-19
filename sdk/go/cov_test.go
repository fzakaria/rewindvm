// SPDX-License-Identifier: MIT

//go:build unix

package rewind

import (
	"bytes"
	"encoding/binary"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime/coverage"
	"sync"
	"testing"
)

func setupFakeCovRegion(t *testing.T) (string, []byte) {
	t.Helper()
	dir := t.TempDir()
	p := filepath.Join(dir, "rewind-cov")
	buf := make([]byte, covSize)
	binary.LittleEndian.PutUint32(buf[0:4], covMagic)
	binary.LittleEndian.PutUint32(buf[4:8], covVersion)
	binary.LittleEndian.PutUint64(buf[covOffNowNs:covOffNowNs+8], 123_456_789)
	if err := os.WriteFile(p, buf, 0o600); err != nil {
		t.Fatalf("write fake cov file: %v", err)
	}

	prevPath := covDevicePath
	prevRegion := covRegion
	prevSlice := goCovSlice
	prevClaimed := goCovClaimed
	t.Cleanup(func() {
		covDevicePath = prevPath
		covRegion = prevRegion
		covOnce = sync.Once{}
		goCovSlice = prevSlice
		goCovClaimed = prevClaimed
	})

	covDevicePath = p
	covRegion = nil
	covOnce = sync.Once{}
	goCovSlice = nil
	goCovClaimed = false

	region := covMap()
	if region == nil {
		t.Fatalf("covMap() returned nil for valid fake region")
	}
	return p, region
}

func TestProbeProbeMaxAndBuggifyMatchCRegionABI(t *testing.T) {
	_, region := setupFakeCovRegion(t)

	// Probe increments hits and logs bucket-crossing events stamped with NOW_NS.
	Probe("raft-election")
	Probe("raft-election")
	Probe("raft-election")

	evCount := binary.LittleEndian.Uint32(region[covOffEventsUsed : covOffEventsUsed+4])
	if evCount != 3 {
		t.Fatalf("expected 3 bucket-crossing events (counts 1,2,3), got %d", evCount)
	}
	wantHash := rewindHash("raft-election")
	ev0Hash := binary.LittleEndian.Uint64(region[covEventsOffset : covEventsOffset+8])
	ev0Time := binary.LittleEndian.Uint64(region[covEventsOffset+8 : covEventsOffset+16])
	ev0Bucket := region[covEventsOffset+16]
	if ev0Hash != wantHash || ev0Time != 123_456_789 || ev0Bucket != 1 {
		t.Fatalf("unexpected event 0: hash=%x time=%d bucket=%d", ev0Hash, ev0Time, ev0Bucket)
	}

	// ProbeMax tracks peak value and stamps NOW_NS.
	ProbeMax("commit-index", 10)
	ProbeMax("commit-index", 4)
	ProbeMax("commit-index", 42)
	maxHash := rewindMaxHash("commit-index")
	maxOff := covSite(region, maxHash, "commit-index", kindMax)
	if maxOff < 0 {
		t.Fatalf("missing ProbeMax site")
	}
	if got := binary.LittleEndian.Uint64(region[maxOff+covSiteOffHits : maxOff+covSiteOffHits+8]); got != 42 {
		t.Fatalf("expected ProbeMax hits=42, got %d", got)
	}

	// Buggify stays off when BUGGIFY_ENABLED == 0.
	if Buggify("drop-append") {
		t.Fatalf("Buggify must return false when disabled")
	}

	// Enable BUGGIFY with 100% activate and 100% fire.
	binary.LittleEndian.PutUint32(region[covOffBuggifyEnabled:covOffBuggifyEnabled+4], 1)
	binary.LittleEndian.PutUint32(region[covOffBuggifyActivatePpm:covOffBuggifyActivatePpm+4], 1_000_000)
	binary.LittleEndian.PutUint32(region[covOffBuggifyFirePpm:covOffBuggifyFirePpm+4], 1_000_000)
	binary.LittleEndian.PutUint64(region[covOffBuggifySeed:covOffBuggifySeed+8], 99)
	if !Buggify("drop-append") {
		t.Fatalf("expected Buggify to fire at 100%% activate/fire")
	}
	if BuggifyWithProb("drop-append", 0.0) {
		t.Fatalf("expected BuggifyWithProb(0.0) to return false")
	}
}

func makeSyntheticGoCovStream(t *testing.T, flavor uint8) []byte {
	t.Helper()
	var buf bytes.Buffer
	// 32-byte CounterFileHeader.
	hdr := make([]byte, goCovFileHeaderLen)
	hdr[0], hdr[1], hdr[2], hdr[3] = goCovMagic0, goCovMagic1, goCovMagic2, goCovMagic3
	binary.LittleEndian.PutUint32(hdr[4:8], 1)
	copy(hdr[8:24], []byte("0123456789abcdef"))
	hdr[24] = flavor
	hdr[25] = 0 // little-endian
	buf.Write(hdr)

	// 16-byte CounterSegmentHeader: 2 functions, 0 strtab, 0 args.
	shdr := make([]byte, goCovSegmentHeaderLen)
	binary.LittleEndian.PutUint64(shdr[0:8], 2)
	buf.Write(shdr)

	writeVal := func(v uint32) {
		if flavor == goCovFlavorULeb128 {
			var tmp [binary.MaxVarintLen32]byte
			n := binary.PutUvarint(tmp[:], uint64(v))
			buf.Write(tmp[:n])
		} else {
			var tmp [4]byte
			binary.LittleEndian.PutUint32(tmp[:], v)
			buf.Write(tmp[:])
		}
	}

	// Function 0: pkg 1, func 2, 3 blocks [0, 5, 300]
	writeVal(3)
	writeVal(1)
	writeVal(2)
	writeVal(0)
	writeVal(5)
	writeVal(300)

	// Function 1: pkg 2, func 7, 2 blocks [1, 0]
	writeVal(2)
	writeVal(2)
	writeVal(7)
	writeVal(1)
	writeVal(0)

	// 16-byte CounterFileFooter: 1 segment.
	ftr := make([]byte, goCovFooterLen)
	ftr[0], ftr[1], ftr[2], ftr[3] = goCovMagic0, goCovMagic1, goCovMagic2, goCovMagic3
	binary.LittleEndian.PutUint32(ftr[8:12], 1)
	buf.Write(ftr)
	return buf.Bytes()
}

func TestDecodeGoCovCountersAndFlushToRegion(t *testing.T) {
	for _, flavor := range []uint8{goCovFlavorRaw, goCovFlavorULeb128} {
		_, region := setupFakeCovRegion(t)
		payload := makeSyntheticGoCovStream(t, flavor)
		nonZero, err := flushCoverageToRegion(region, 4096, func(w io.Writer) error {
			_, err := w.Write(payload)
			return err
		})
		if err != nil {
			t.Fatalf("flavor %d flush failed: %v", flavor, err)
		}
		if nonZero != 3 {
			t.Fatalf("flavor %d expected 3 non-zero blocks, got %d", flavor, nonZero)
		}
		mods := binary.LittleEndian.Uint32(region[covOffSancovModules : covOffSancovModules+4])
		used := binary.LittleEndian.Uint32(region[covOffCountersUsed : covOffCountersUsed+4])
		if mods != 1 || used != 4096 {
			t.Fatalf("flavor %d unexpected module stats: mods=%d used=%d", flavor, mods, used)
		}
		// Count non-zero bytes in the claimed counter slice.
		hits := 0
		sawSat := false
		for _, b := range region[covCountersOffset : covCountersOffset+4096] {
			if b > 0 {
				hits++
			}
			if b == 255 {
				sawSat = true
			}
		}
		if hits < 3 || !sawSat {
			t.Fatalf("flavor %d expected >=3 non-zero bytes including 255 saturation, got hits=%d sat=%v", flavor, hits, sawSat)
		}
	}
}

func TestLiveRuntimeCoverageWriteCountersBridge(t *testing.T) {
	_, region := setupFakeCovRegion(t)
	var probe bytes.Buffer
	if err := coverage.WriteCounters(&probe); err != nil {
		t.Skip("run with `go test -cover` to exercise live runtime/coverage.WriteCounters")
	}
	nonZero, err := FlushCoverage()
	if err != nil {
		t.Fatalf("FlushCoverage failed: %v", err)
	}
	if nonZero == 0 {
		t.Fatalf("expected non-zero live basic-block counters from go test -cover")
	}
	mods := binary.LittleEndian.Uint32(region[covOffSancovModules : covOffSancovModules+4])
	if mods != 1 {
		t.Fatalf("expected sancov_modules=1, got %d", mods)
	}
}

func TestSignalHelper(t *testing.T) {
	// Outside Rewind (/dev/rewind absent), Signal is a no-op.
	if err := Signal("ready", "payload"); err != nil {
		t.Fatalf("Signal outside Rewind returned error: %v", err)
	}
	var gotPath, gotBody string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost {
			http.Error(w, "method", http.StatusMethodNotAllowed)
			return
		}
		gotPath = r.URL.Path
		b, _ := io.ReadAll(r.Body)
		gotBody = string(b)
		w.WriteHeader(http.StatusOK)
	}))
	defer srv.Close()
	if err := signalToURL(srv.URL, "cluster-ready", `{"ok":true}`); err != nil {
		t.Fatalf("signalToURL failed: %v", err)
	}
	if gotPath != "/signal/cluster-ready" || gotBody != `{"ok":true}` {
		t.Fatalf("unexpected signal request: path=%q body=%q", gotPath, gotBody)
	}
	if err := signalToURL(srv.URL, "   ", ""); err == nil {
		t.Fatalf("expected error for blank signal name")
	}
}
