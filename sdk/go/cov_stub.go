// SPDX-License-Identifier: MIT

//go:build !unix

package rewind

import "time"

const DefaultGoCovTableBytes = 64 << 10

func Probe(name string)                        {}
func ProbeMax(name string, value uint64)       {}
func ProbeMin(name string, value uint64)       {}
func Buggify(name string) bool                 { return false }
func BuggifyWithProb(name string, p float64) bool { return false }
func FlushCoverage() (int, error)              { return 0, nil }
func StartCoverage(interval time.Duration) func() {
	return func() {}
}
