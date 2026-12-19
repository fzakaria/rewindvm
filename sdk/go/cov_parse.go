// SPDX-License-Identifier: MIT

package rewind

import (
	"encoding/binary"
	"errors"
	"io"
)

const (
	goCovMagic0 = 0x00
	goCovMagic1 = 0x63 // 'c'
	goCovMagic2 = 0x77 // 'w'
	goCovMagic3 = 0x6d // 'm'

	goCovFileHeaderLen    = 32
	goCovSegmentHeaderLen = 16
	goCovFooterLen        = 16

	goCovFlavorRaw     = 1
	goCovFlavorULeb128 = 2
)

var errInvalidGoCovCounters = errors.New("invalid Go coverage counter stream")

// goCovHeader holds the parsed file header from runtime/coverage.WriteCounters.
type goCovHeader struct {
	metaHash  [16]byte
	flavor    uint8
	bigEndian bool
}

// decodeGoCovCounters parses the binary payload emitted by
// runtime/coverage.WriteCounters and projects every non-zero basic-block
// counter into dst using a deterministic hash of (pkgIdx, funcIdx, blockIdx).
//
// Because WriteCounters omits unexecuted functions, function order and count
// change as execution progresses; hashing (pkgIdx, funcIdx, blockIdx) into a
// fixed-size power-of-two counter slice gives every Go basic block a stable
// edge index across snapshots, branches, and worker processes.
func decodeGoCovCounters(data []byte, dst []byte) (goCovHeader, int, error) {
	var hdr goCovHeader
	if len(data) < goCovFileHeaderLen+goCovSegmentHeaderLen+goCovFooterLen {
		return hdr, 0, errInvalidGoCovCounters
	}
	if data[0] != goCovMagic0 || data[1] != goCovMagic1 || data[2] != goCovMagic2 || data[3] != goCovMagic3 {
		return hdr, 0, errInvalidGoCovCounters
	}
	version := binary.LittleEndian.Uint32(data[4:8])
	if version != 1 {
		return hdr, 0, errInvalidGoCovCounters
	}
	copy(hdr.metaHash[:], data[8:24])
	hdr.flavor = data[24]
	hdr.bigEndian = data[25] != 0
	if hdr.flavor != goCovFlavorRaw && hdr.flavor != goCovFlavorULeb128 {
		return hdr, 0, errInvalidGoCovCounters
	}

	// Read footer to know segment count.
	ftrOff := len(data) - goCovFooterLen
	if data[ftrOff] != goCovMagic0 || data[ftrOff+1] != goCovMagic1 ||
		data[ftrOff+2] != goCovMagic2 || data[ftrOff+3] != goCovMagic3 {
		return hdr, 0, errInvalidGoCovCounters
	}
	numSegments := binary.LittleEndian.Uint32(data[ftrOff+8 : ftrOff+12])
	if numSegments == 0 {
		return hdr, 0, nil
	}

	pos := goCovFileHeaderLen
	mask := uint64(len(dst) - 1)
	pow2 := len(dst) > 0 && (len(dst)&(len(dst)-1)) == 0
	nonZero := 0

	readU32 := func() (uint32, error) {
		if hdr.flavor == goCovFlavorULeb128 {
			var shift uint
			var val uint64
			for {
				if pos >= ftrOff {
					return 0, io.ErrUnexpectedEOF
				}
				b := data[pos]
				pos++
				val |= uint64(b&0x7f) << shift
				if b&0x80 == 0 {
					return uint32(val), nil
				}
				shift += 7
				if shift >= 35 {
					return 0, errInvalidGoCovCounters
				}
			}
		}
		if pos+4 > ftrOff {
			return 0, io.ErrUnexpectedEOF
		}
		var v uint32
		if hdr.bigEndian {
			v = binary.BigEndian.Uint32(data[pos : pos+4])
		} else {
			v = binary.LittleEndian.Uint32(data[pos : pos+4])
		}
		pos += 4
		return v, nil
	}

	for seg := uint32(0); seg < numSegments; seg++ {
		if seg > 0 {
			// Skip inter-segment footer.
			if pos+goCovFooterLen > ftrOff {
				return hdr, nonZero, io.ErrUnexpectedEOF
			}
			pos += goCovFooterLen
		}
		if pos+goCovSegmentHeaderLen > ftrOff {
			return hdr, nonZero, io.ErrUnexpectedEOF
		}
		fcnEntries := binary.LittleEndian.Uint64(data[pos : pos+8])
		strTabLen := binary.LittleEndian.Uint32(data[pos+8 : pos+12])
		argsLen := binary.LittleEndian.Uint32(data[pos+12 : pos+16])
		pos += goCovSegmentHeaderLen

		skip := int(strTabLen) + int(argsLen)
		if skip < 0 || pos+skip > ftrOff {
			return hdr, nonZero, io.ErrUnexpectedEOF
		}
		pos += skip
		if rem := pos % 4; rem != 0 {
			pos += 4 - rem
		}

		for f := uint64(0); f < fcnEntries; f++ {
			nc, err := readU32()
			if err != nil {
				return hdr, nonZero, err
			}
			pkgIdx, err := readU32()
			if err != nil {
				return hdr, nonZero, err
			}
			funcIdx, err := readU32()
			if err != nil {
				return hdr, nonZero, err
			}
			fnKey := (uint64(pkgIdx) << 32) | uint64(funcIdx)
			for b := uint32(0); b < nc; b++ {
				c, err := readU32()
				if err != nil {
					return hdr, nonZero, err
				}
				if c == 0 {
					continue
				}
				nonZero++
				if len(dst) == 0 {
					continue
				}
				h := rewindDraw(fnKey, uint64(b), 0x474f434f56)
				var slot int
				if pow2 {
					slot = int(h & mask)
				} else {
					slot = int(h % uint64(len(dst)))
				}
				sat := uint8(255)
				if c < 255 {
					sat = uint8(c)
				}
				if sat > dst[slot] {
					dst[slot] = sat
				}
			}
		}
	}

	return hdr, nonZero, nil
}

// rewindHash computes 64-bit FNV-1a with 0 mapped to 1, matching sdk/c/rewind.h.
func rewindHash(name string) uint64 {
	var h uint64 = 0xcbf29ce484222325
	for i := 0; i < len(name); i++ {
		h ^= uint64(name[i])
		h *= 0x100000001b3
	}
	if h == 0 {
		return 1
	}
	return h
}

// rewindMaxHash computes the domain-separated hash for REWIND_KIND_MAX sites.
func rewindMaxHash(name string) uint64 {
	h := rewindHash(name) ^ 0x4d41585f50524f42
	if h == 0 {
		return 1
	}
	return h
}

// rewindDraw computes splitmix64 of (seed, hash, call), matching sdk/c/rewind.h.
func rewindDraw(seed, hash, call uint64) uint64 {
	z := seed ^ hash ^ (call * 0x9e3779b97f4a7c15)
	z += 0x9e3779b97f4a7c15
	z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9
	z = (z ^ (z >> 27)) * 0x94d049bb133111eb
	return z ^ (z >> 31)
}

// rewindBucket maps a probe hit count into AFL's 8-bit bucket bitmask.
func rewindBucket(count uint64) uint8 {
	switch {
	case count == 0:
		return 0
	case count <= 3:
		return uint8(1 << (count - 1))
	case count <= 7:
		return 1 << 3
	case count <= 15:
		return 1 << 4
	case count <= 31:
		return 1 << 5
	case count <= 127:
		return 1 << 6
	default:
		return 1 << 7
	}
}
