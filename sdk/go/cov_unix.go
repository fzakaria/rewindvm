// SPDX-License-Identifier: MIT

//go:build unix

package rewind

import (
	"bytes"
	"encoding/binary"
	"io"
	"os"
	"runtime/coverage"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
	"unsafe"
)

// Constants matching crates/rewind-vmm/src/coverage.rs and sdk/c/rewind.h.
const (
	covSize        = 4 << 20
	covControlLen  = 0x28000
	covMagic       = 0x564f4352 // "RCOV"
	covVersion     = 3

	covOffBuggifyEnabled     = 8
	covOffBuggifyActivatePpm = 12
	covOffBuggifyFirePpm     = 16
	covOffBuggifySeed        = 24
	covOffNamesUsed          = 32
	covOffSitesFull          = 36
	covOffNamesFull          = 40
	covOffSancovModules      = 44
	covOffCountersUsed       = 64
	covOffModulesFull        = 68
	covOffNowNs              = 72
	covOffEventsUsed         = 80

	covModulesOffset = 0x800
	covModuleSize    = 32
	covModulesCap    = 64
	covModOffKey     = 0
	covModOffOffset  = 8
	covModOffLen     = 12
	covModOffState   = 16
	covModClaiming   = 0
	covModReady      = 1
	covModNoRoom     = 2

	covSitesOffset = 0x1000
	covSiteSize    = 32
	covSitesCap    = 1024
	covSiteOffHash = 0
	covSiteOffName = 8
	covSiteOffMeta = 12 // u16 name_len | u8 kind (bits 16..23) | u8 state (bits 24..31)
	covSiteOffCall = 16
	covSiteOffHits = 24

	covNamesOffset = 0x9000
	covNamesLen    = 0x7000

	covEventsOffset = 0x10000
	covEventSize    = 24
	covEventsCap    = 4096
	covEvOffHash    = 0
	covEvOffTime    = 8
	covEvOffBucket  = 16

	covCountersOffset = covControlLen
	covCountersLen    = covSize - covControlLen

	kindProbe   = 1
	kindBuggify = 2
	kindMax     = 4

	stateUndrawn  = 0
	stateInactive = 1
	stateActive   = 2

	noName = 0xffffffff

	// DefaultGoCovTableBytes is the default 8-bit counter slice claimed in
	// /dev/rewind-cov for Go -cover basic blocks (64 KiB = 65536 buckets).
	DefaultGoCovTableBytes = 64 << 10
)

var (
	covDevicePath = "/dev/rewind-cov"

	covOnce   sync.Once
	covRegion []byte

	goCovMu       sync.Mutex
	goCovBuf      bytes.Buffer
	goCovSlice    []byte
	goCovClaimed  bool
	goCovStartMu  sync.Mutex
	goCovStopCh   chan struct{}
)

// covMap maps /dev/rewind-cov once per process; returns nil outside Rewind.
func covMap() []byte {
	covOnce.Do(func() {
		f, err := os.OpenFile(covDevicePath, os.O_RDWR, 0)
		if err != nil {
			return
		}
		defer f.Close()
		b, err := syscall.Mmap(int(f.Fd()), 0, covSize, syscall.PROT_READ|syscall.PROT_WRITE, syscall.MAP_SHARED)
		if err != nil {
			return
		}
		magic := binary.LittleEndian.Uint32(b[0:4])
		version := binary.LittleEndian.Uint32(b[4:8])
		if magic != covMagic || version != covVersion {
			_ = syscall.Munmap(b)
			return
		}
		covRegion = b
	})
	return covRegion
}

func covU32(region []byte, off int) *uint32 {
	return (*uint32)(unsafe.Pointer(&region[off]))
}

func covU64(region []byte, off int) *uint64 {
	return (*uint64)(unsafe.Pointer(&region[off]))
}

func covSiteName(region []byte, entryOff int, name string) {
	n := len(name)
	if n > 0xffff {
		n = 0xffff
	}
	at := atomic.AddUint32(covU32(region, covOffNamesUsed), uint32(n)) - uint32(n)
	nameOff := uint32(noName)
	if at <= covNamesLen && uint32(n) <= covNamesLen-at {
		copy(region[covNamesOffset+int(at):], name[:n])
		nameOff = at
	} else {
		atomic.AddUint32(covU32(region, covOffNamesFull), 1)
	}
	// Atomically set low 16 bits (name_len) while preserving kind/state in high 16 bits.
	metaPtr := covU32(region, entryOff+covSiteOffMeta)
	for {
		old := atomic.LoadUint32(metaPtr)
		next := (old & 0xffff0000) | uint32(uint16(n))
		if atomic.CompareAndSwapUint32(metaPtr, old, next) {
			break
		}
	}
	atomic.StoreUint32(covU32(region, entryOff+covSiteOffName), nameOff)
}

func covSite(region []byte, hash uint64, name string, kind uint8) int {
	start := int(hash % covSitesCap)
	for i := 0; i < covSitesCap; i++ {
		off := covSitesOffset + ((start+i)%covSitesCap)*covSiteSize
		slot := covU64(region, off+covSiteOffHash)
		h := atomic.LoadUint64(slot)
		if h == 0 {
			if atomic.CompareAndSwapUint64(slot, 0, hash) {
				covSiteName(region, off, name)
				h = hash
			} else {
				h = atomic.LoadUint64(slot)
			}
		}
		if h == hash {
			metaPtr := covU32(region, off+covSiteOffMeta)
			kindBit := uint32(kind) << 16
			for {
				old := atomic.LoadUint32(metaPtr)
				if old&kindBit == kindBit {
					break
				}
				if atomic.CompareAndSwapUint32(metaPtr, old, old|kindBit) {
					break
				}
			}
			return off
		}
	}
	atomic.AddUint32(covU32(region, covOffSitesFull), 1)
	return -1
}

func covRecordEvent(region []byte, hash uint64, bucket uint8) {
	idx := atomic.AddUint32(covU32(region, covOffEventsUsed), 1) - 1
	if idx >= covEventsCap {
		return
	}
	off := covEventsOffset + int(idx)*covEventSize
	now := atomic.LoadUint64(covU64(region, covOffNowNs))
	atomic.StoreUint64(covU64(region, off+covEvOffTime), now)
	region[off+covEvOffBucket] = bucket
	atomic.StoreUint64(covU64(region, off+covEvOffHash), hash)
}

// Probe counts a hit of the coverage probe named name in /dev/rewind-cov
// without causing a VM exit. Outside Rewind it is a no-op.
func Probe(name string) {
	region := covMap()
	if region == nil {
		return
	}
	hash := rewindHash(name)
	off := covSite(region, hash, name, kindProbe)
	if off < 0 {
		return
	}
	now := atomic.AddUint64(covU64(region, off+covSiteOffHits), 1)
	was := now - 1
	b := rewindBucket(now)
	if b != rewindBucket(was) {
		covRecordEvent(region, hash, b)
	}
}

// ProbeMax tracks the peak uint64 value reached at continuous progress probe
// name in /dev/rewind-cov without causing a VM exit.
func ProbeMax(name string, value uint64) {
	region := covMap()
	if region == nil {
		return
	}
	hash := rewindMaxHash(name)
	off := covSite(region, hash, name, kindMax)
	if off < 0 {
		return
	}
	hitsPtr := covU64(region, off+covSiteOffHits)
	metaPtr := covU32(region, off+covSiteOffMeta)
	for {
		cur := atomic.LoadUint64(hitsPtr)
		if value <= cur {
			if cur == 0 && (atomic.LoadUint32(metaPtr)>>24)&0xff == 0 {
				old := atomic.LoadUint32(metaPtr)
				if (old>>24)&0xff == 0 && atomic.CompareAndSwapUint32(metaPtr, old, (old&0x00ffffff)|(1<<24)) {
					now := atomic.LoadUint64(covU64(region, covOffNowNs))
					atomic.StoreUint64(covU64(region, off+covSiteOffCall), now)
				}
			}
			return
		}
		if atomic.CompareAndSwapUint64(hitsPtr, cur, value) {
			now := atomic.LoadUint64(covU64(region, covOffNowNs))
			atomic.StoreUint64(covU64(region, off+covSiteOffCall), now)
			for {
				old := atomic.LoadUint32(metaPtr)
				if (old>>24)&0xff == 1 {
					break
				}
				if atomic.CompareAndSwapUint32(metaPtr, old, (old&0x00ffffff)|(1<<24)) {
					break
				}
			}
			return
		}
	}
}

// ProbeMin tracks the minimum uint64 value reached at probe name.
func ProbeMin(name string, value uint64) {
	ProbeMax(name, ^uint64(0)-value)
}

// Buggify returns true when the host enabled BUGGIFY, the site is active for
// this branch's seed, and the deterministic call draw fires at the host's
// default probability.
func Buggify(name string) bool {
	return buggifyAt(name, -1)
}

// BuggifyWithProb is like Buggify but overrides the per-call firing
// probability with p in [0, 1].
func BuggifyWithProb(name string, p float64) bool {
	if p <= 0 {
		return false
	}
	if p >= 1 {
		return buggifyAt(name, 1_000_000)
	}
	return buggifyAt(name, int64(p*1_000_000.0+0.5))
}

func buggifyAt(name string, ppm int64) bool {
	region := covMap()
	if region == nil || atomic.LoadUint32(covU32(region, covOffBuggifyEnabled)) == 0 {
		return false
	}
	hash := rewindHash(name)
	off := covSite(region, hash, name, kindBuggify)
	if off < 0 {
		return false
	}
	seed := atomic.LoadUint64(covU64(region, covOffBuggifySeed))
	metaPtr := covU32(region, off+covSiteOffMeta)
	state := uint8(atomic.LoadUint32(metaPtr) >> 24)
	if state == stateUndrawn {
		activate := atomic.LoadUint32(covU32(region, covOffBuggifyActivatePpm))
		drawn := uint8(stateInactive)
		if rewindDraw(seed, hash, 0)%1_000_000 < uint64(activate) {
			drawn = stateActive
		}
		for {
			old := atomic.LoadUint32(metaPtr)
			cur := uint8(old >> 24)
			if cur != stateUndrawn {
				state = cur
				break
			}
			next := (old & 0x00ffffff) | (uint32(drawn) << 24)
			if atomic.CompareAndSwapUint32(metaPtr, old, next) {
				state = drawn
				break
			}
		}
	}
	if state != stateActive {
		return false
	}
	call := atomic.AddUint64(covU64(region, off+covSiteOffCall), 1)
	if ppm < 0 {
		ppm = int64(atomic.LoadUint32(covU32(region, covOffBuggifyFirePpm)))
	}
	return rewindDraw(seed, hash, call)%1_000_000 < uint64(ppm)
}

func covModuleLock(fd uintptr, lockType int16) error {
	fl := syscall.Flock_t{
		Type:   lockType,
		Whence: io.SeekStart,
		Start:  1,
		Len:    1,
	}
	cmd := syscall.F_SETLKW
	if lockType == syscall.F_UNLCK {
		cmd = syscall.F_SETLK
	}
	for {
		err := syscall.FcntlFlock(fd, cmd, &fl)
		if err != syscall.EINTR {
			return err
		}
	}
}

func covClaimModule(region []byte, key uint64, tableLen uint32) []byte {
	f, err := os.OpenFile(covDevicePath, os.O_RDWR, 0)
	if err != nil {
		return nil
	}
	defer f.Close()
	if err := covModuleLock(f.Fd(), syscall.F_WRLCK); err != nil {
		return nil
	}
	defer func() { _ = covModuleLock(f.Fd(), syscall.F_UNLCK) }()

	finishClaim := func(eOff int) {
		off := atomic.AddUint32(covU32(region, covOffCountersUsed), tableLen) - tableLen
		state := uint32(covModReady)
		if off > covCountersLen || tableLen > covCountersLen-off {
			state = covModNoRoom
			atomic.AddUint32(covU32(region, covOffModulesFull), 1)
		}
		atomic.StoreUint32(covU32(region, eOff+covModOffOffset), off)
		atomic.StoreUint32(covU32(region, eOff+covModOffLen), tableLen)
		atomic.StoreUint32(covU32(region, eOff+covModOffState), state)
	}

	foundOff := -1
	for i := 0; i < covModulesCap; i++ {
		eOff := covModulesOffset + i*covModuleSize
		slot := covU64(region, eOff+covModOffKey)
		have := atomic.LoadUint64(slot)
		if have == 0 {
			atomic.StoreUint64(slot, key)
			finishClaim(eOff)
			foundOff = eOff
			break
		}
		if have == key {
			if atomic.LoadUint32(covU32(region, eOff+covModOffState)) == covModClaiming {
				finishClaim(eOff)
			}
			foundOff = eOff
			break
		}
	}
	if foundOff < 0 {
		atomic.AddUint32(covU32(region, covOffModulesFull), 1)
		return nil
	}
	if atomic.LoadUint32(covU32(region, foundOff+covModOffState)) != covModReady {
		return nil
	}
	haveLen := atomic.LoadUint32(covU32(region, foundOff+covModOffLen))
	if haveLen != tableLen {
		return nil
	}
	off := atomic.LoadUint32(covU32(region, foundOff+covModOffOffset))
	if off > covCountersLen || haveLen > covCountersLen-off {
		return nil
	}
	start := covCountersOffset + int(off)
	return region[start : start+int(haveLen)]
}

func goCovModuleKey(metaHash [16]byte, tableLen uint32) uint64 {
	exe, _ := os.Executable()
	lo := binary.LittleEndian.Uint64(metaHash[0:8])
	hi := binary.LittleEndian.Uint64(metaHash[8:16])
	key := rewindDraw(rewindHash(exe)^lo, hi, uint64(tableLen))
	if key == 0 {
		return 1
	}
	return key
}

// FlushCoverage snapshots live Go basic-block counters (from binaries built
// with `go build -cover -covermode=atomic`) via runtime/coverage.WriteCounters
// and writes them directly into /dev/rewind-cov's shared counter region with
// zero VM exits.
//
// Returns the number of non-zero basic-block counters observed, or an error
// if the binary was not built with `-cover -covermode=atomic`. Outside Rewind
// it is a no-op and returns (0, nil).
func FlushCoverage() (int, error) {
	region := covMap()
	if region == nil {
		return 0, nil
	}
	return flushCoverageToRegion(region, DefaultGoCovTableBytes, coverage.WriteCounters)
}

func flushCoverageToRegion(region []byte, tableLen uint32, writeCounters func(io.Writer) error) (int, error) {
	goCovMu.Lock()
	defer goCovMu.Unlock()

	goCovBuf.Reset()
	if err := writeCounters(&goCovBuf); err != nil {
		return 0, err
	}
	data := goCovBuf.Bytes()
	if !goCovClaimed {
		// Parse header first to obtain the binary's MetaHash for a stable module key.
		hdr, _, err := decodeGoCovCounters(data, nil)
		if err != nil {
			return 0, err
		}
		atomic.AddUint32(covU32(region, covOffSancovModules), 1)
		goCovSlice = covClaimModule(region, goCovModuleKey(hdr.metaHash, tableLen), tableLen)
		goCovClaimed = true
	}
	if len(goCovSlice) == 0 {
		return 0, nil
	}
	_, nonZero, err := decodeGoCovCounters(data, goCovSlice)
	return nonZero, err
}

// StartCoverage starts a background goroutine that flushes Go `-cover`
// basic-block counters into /dev/rewind-cov every interval (defaulting to 25ms
// when interval <= 0), returning a stop function that performs one final flush.
//
// Safe to call from package init() (such as github.com/fzakaria/rewindvm/sdk/go/autocov):
// Go runs imported package init() functions before main's synthetic coverage
// initialization hook, so StartCoverage defers the first WriteCounters check
// to the background goroutine and exits cleanly if the binary was not built
// with `-cover -covermode=atomic`. Outside Rewind, it returns a no-op stop
// function without spawning a goroutine.
func StartCoverage(interval time.Duration) func() {
	if covMap() == nil {
		return func() {}
	}
	if interval <= 0 {
		interval = 25 * time.Millisecond
	}

	goCovStartMu.Lock()
	if goCovStopCh != nil {
		goCovStartMu.Unlock()
		return func() { _, _ = FlushCoverage() }
	}
	stopCh := make(chan struct{})
	goCovStopCh = stopCh
	goCovStartMu.Unlock()

	go func() {
		ticker := time.NewTicker(interval)
		defer ticker.Stop()
		everSucceeded := false
		consecutiveFailures := 0
		for {
			select {
			case <-ticker.C:
				if _, err := FlushCoverage(); err == nil {
					everSucceeded = true
					consecutiveFailures = 0
				} else if !everSucceeded {
					consecutiveFailures++
					if consecutiveFailures >= 3 {
						goCovStartMu.Lock()
						if goCovStopCh == stopCh {
							goCovStopCh = nil
						}
						goCovStartMu.Unlock()
						return
					}
				}
			case <-stopCh:
				_, _ = FlushCoverage()
				return
			}
		}
	}()

	var stopOnce sync.Once
	return func() {
		stopOnce.Do(func() {
			goCovStartMu.Lock()
			if goCovStopCh == stopCh {
				goCovStopCh = nil
				close(stopCh)
			}
			goCovStartMu.Unlock()
			_, _ = FlushCoverage()
		})
	}
}
