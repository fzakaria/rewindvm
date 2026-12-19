// SPDX-License-Identifier: MIT

// Package autocov automatically bridges Go `-cover` basic-block counters into
// Rewind's `/dev/rewind-cov` shared coverage region at process startup.
//
// Add a single blank import to any Go service main package and build with
// `go build -cover -covermode=atomic -coverpkg=./...`:
//
//	import _ "github.com/fzakaria/rewindvm/sdk/go/autocov"
//
// Outside Rewind (no `/dev/rewind-cov`) or when built without
// `-cover -covermode=atomic`, init is a zero-cost no-op. Set
// REWIND_GO_COV_INTERVAL_MS to override the default 25ms counter flush period.
package autocov

import (
	"os"
	"strconv"
	"time"

	rewind "github.com/fzakaria/rewindvm/sdk/go"
)

func init() {
	interval := 25 * time.Millisecond
	if raw := os.Getenv("REWIND_GO_COV_INTERVAL_MS"); raw != "" {
		if ms, err := strconv.Atoi(raw); err == nil && ms > 0 {
			interval = time.Duration(ms) * time.Millisecond
		}
	}
	_ = rewind.StartCoverage(interval)
}
