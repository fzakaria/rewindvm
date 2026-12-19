// SPDX-License-Identifier: MIT

//go:build linux

package main

import (
	"fmt"
	"os"
	"syscall"
	"time"
	"unsafe"

	rewind "github.com/fzakaria/rewindvm/sdk/go"
	_ "github.com/fzakaria/rewindvm/sdk/go/autocov"
)

func branchWork(n int) int {
	total := 0
	for i := 0; i < n; i++ {
		if i%2 == 0 {
			total += i
		} else {
			total += i * 3
		}
	}
	return total
}

func main() {
	rewind.Probe("go-cov-start")
	rewind.ProbeMax("go-cov-work", uint64(branchWork(16)))
	// Write unflushed data straight to the virtual block device's volatile
	// write cache (O_DIRECT bypasses Linux page cache without issuing FLUSH)
	// so a sudden crash exercises NetEvent::DiskPowerLoss.
	for _, devPath := range []string{"/dev/vda", "/dev/rwd0"} {
		f, err := os.OpenFile(devPath, os.O_WRONLY|syscall.O_DIRECT, 0)
		if err != nil {
			continue
		}
		raw := make([]byte, 16384+4096)
		addr := uintptr(unsafe.Pointer(&raw[0]))
		off := (4096 - (addr % 4096)) % 4096
		buf := raw[off : off+16384]
		for i := range buf {
			buf[i] = byte(i + 1)
		}
		_, _ = f.WriteAt(buf, 0)
		_ = f.Close()
		break
	}
	// Do NOT call rewind.FlushCoverage() explicitly here: verify that the
	// blank `autocov` import alone bridges `-cover` counters after Go's main
	// coverage init hook runs.
	fmt.Println("go-cov-ready")
	time.Sleep(10 * time.Second)
}
