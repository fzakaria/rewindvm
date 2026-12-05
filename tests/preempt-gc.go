// Stress the Go scheduler and concurrent collector on a single vCPU.
package main

import (
	"fmt"
	"runtime"
	"sync"
)

const (
	workers     = 4
	live        = 2048
	allocations = 100000
	chunk       = 512
)

func main() {
	// Allocate through several GC cycles while keeping a ring of objects live.
	runtime.GOMAXPROCS(workers)
	var wg sync.WaitGroup
	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			ring := make([][]byte, live)
			for j := 0; j < allocations; j++ {
				ring[j%live] = make([]byte, chunk)
			}
			runtime.KeepAlive(ring)
		}()
	}
	wg.Wait()

	// A disabled collector would only test allocation.
	var stats runtime.MemStats
	runtime.ReadMemStats(&stats)
	if stats.NumGC == 0 {
		panic("no collections")
	}
	fmt.Println("collections", stats.NumGC)
}
