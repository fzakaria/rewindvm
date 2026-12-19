# The Rewind SDK

`rewind check` runs a job under many schedules and seeds and looks for one
that goes wrong. On its own it can only see how a run ended and what its
processes did. The SDK lets the program say what "wrong" means from the
inside: a balance that must add up, a cache that must never return a
stale value, which test is running.

Each call writes one line to `/dev/rewind`. The trace keeps the line with
the process, thread and step that wrote it, and `rewind check` judges
every run by them. Outside Rewind there is no `/dev/rewind` and every call
does nothing, so the calls can stay in production code.

## The calls

`always(condition, id)` says the condition holds every time the program
gets here. A run where it is false once violates the `sdk` property, at
the step it was false. Use it for invariants: the ledger balances, the
queue never holds more than its capacity.

`sometimes(condition, id)` says some run should make the condition true
here. It never fails a run. After the search, check counts the runs that made
each one true and lists each one no run made true. Use it to check the search itself, on a state that is legal but
risky: two tellers mid-deposit at once, a read racing a cache's
invalidation. `always` says the program handled that state, and
`sometimes` says the search reached it. If no run did, "no failure found"
says nothing about that case, and you need more schedules or a different
test. Mark the risky state rather than the bug: a condition true only when
the bug happens is never true once the bug is fixed.

`unreachable(id)` says no run should get here. A run that does violates
the `sdk` property at that step. Use it for branches that mean a bug: a
retry after shutdown, a fallback that should never trigger.

`test_begin(name)` and `test_end(name, result)` mark a test's boundaries
and result. A test that passed in schedule 0 and fails, or never
finishes, in another run violates the `sdk` property. The pytest plugin
and the JUnit 5 extension make these calls for you.

`point()` is a schedule point. Rewind switches threads only where the
guest makes an exit, such as a system call it reports, so two threads that
race in pure computation, an atomic load and the store computed from it,
never interleave there. A point is an exit in the middle: `rewind check`
can switch to another thread at it, or hold this one up, as at any other
step. It writes nothing to the run's trace and fails no run, so put one at
each place a switch matters and judge the runs with `always` or the job's
own result. It is a write of nothing to `/dev/rewind`, which C, C++, Rust,
Go and Python make; Java's streams and the shell skip a write of nothing,
so their libraries have no `point`.

An id has no spaces. A message, where a call takes one, is shown when the
call fails. Each library writes a pass or a hit once, and a failure or a
miss once, per id and process, since every write costs the VM an exit.

`rewind check` judges the `sdk` property by itself when the job writes any
of these lines.

## Probes and BUGGIFY

Cluster nodes have a coverage region, `/dev/rewind-cov`: RAM every process
of the node maps shared, which the monitor reads straight from guest memory.
A probe or a BUGGIFY call is a few stores into it and makes no exit at all,
so unlike the calls above it moves no step and can go in a hot loop.

`probe(name)` (FoundationDB's `CODE_PROBE`) counts a hit of the probe named
`name` in its own 64-bit count in the region's site table. `rewind cluster
explore` reads the counts to tell a run that reached something new from one
that did not, and keeps the first kind to explore from (see
`docs/design.md`).

`buggify(name)` is true only where the exploring host turned BUGGIFY on.
Then each site is active in a branch or not, a draw of the branch's seed and
the site's name, and an active site fires on a quarter of its calls, or on
`p` of them for `buggify(name, p)`. The host can force a site on or off.

| Language | Probe                       | BUGGIFY                                                 |
| -------- | --------------------------- | ------------------------------------------------------- |
| C, C++   | `REWIND_PROBE("id")`        | `REWIND_BUGGIFY("id")`, `REWIND_BUGGIFY_WITH_PROB("id", p)` |
| Rust     | `rewind_sdk::probe!("id")`  | `rewind_sdk::buggify!("id")`, `buggify!("id", p)`       |
| Go       | `rewind.Probe("id")`        | `rewind.Buggify("id")`, `rewind.BuggifyWithProb("id", p)` |
| Python   | `rewind.guest.probe("id")`  | `rewind.guest.buggify("id", p=None)`                    |

C and Rust also keep each site's kind and name in the binary's
`rewind_sites` section, so a host can list a program's sites, the ones no
run reached included, from the binary alone. Outside Rewind there is no
`/dev/rewind-cov`: a probe does nothing and BUGGIFY is false.

### Edge coverage

A program built with clang's or rustc's inline 8-bit sanitizer counters
counts every edge it takes in the region, with no change to its source:
link [`c/rewind-cov.c`](c/rewind-cov.c) (or enable `rewind-sdk`'s `sancov`
feature), which at start-up claims the binary's counter section a run of
the region's counter space and maps it over the section. The section needs
pages of its own, which [`c/rewind-cov.ld`](c/rewind-cov.ld) gives it:

```sh
clang -fsanitize-coverage=inline-8bit-counters,pc-table -fno-sanitize-link-runtime \
      -Wl,-T,sdk/c/rewind-cov.ld prog.c sdk/c/rewind-cov.c
```

Without the linker script only the section's whole pages are mapped, and
`rewind cluster explore` warns how many counters it could not see. Each edge
has a counter of its own: edge `i` of a module counts at index `i` of the
module's run, and the binary's pc-table names it. The counter space holds
about four million edges.

For Go services (both `CGO_ENABLED=0` and `CGO_ENABLED=1`), build with
`go build -cover -covermode=atomic -coverpkg=./...` (so every package in
the module is instrumented alongside `main`) and add a single blank import
to `main`:

```go
import _ "github.com/fzakaria/rewindvm/sdk/go/autocov"
```

`autocov` calls `rewind.StartCoverage(25 * time.Millisecond)` at startup,
reading Go's live basic-block counters via `runtime/coverage.WriteCounters`
and writing them straight into `/dev/rewind-cov` with no VM exits. Outside
Rewind or without `-cover -covermode=atomic`, it is a no-op.

## The region's layout

A library for another language maps the first 64 KiB of `/dev/rewind-cov`
shared and follows the layout in `crates/rewind-vmm/src/coverage.rs`: a
header (magic `RCOV`, version 2, BUGGIFY's settings), a table of 64
instrumented modules, a table of 1024 sites of 32 bytes keyed by the name's
64-bit FNV-1a hash, and a name heap; the counter space the modules' edges
count in follows, to the region's end at 4 MiB. A BUGGIFY draw is splitmix64
of the seed, the hash and the call number.

## Getting a library

Each library is one or two files with no dependencies, under the MIT
license. Install it from this repository, or copy the file into your own.

| Language | Get it                                                                           | Use it                                                             |
| -------- | -------------------------------------------------------------------------------- | ------------------------------------------------------------------ |
| C, C++   | copy [`c/rewind.h`](c/rewind.h)                                                  | `REWIND_ALWAYS(cond, "id", "fmt", ...)`                            |
| Rust     | `rewind-sdk = { git = "https://github.com/fzakaria/rewindvm" }`                  | `rewind_sdk::always!(cond, "id", "fmt", ...)`                      |
| Go       | `go get github.com/fzakaria/rewindvm/sdk/go`                                     | `rewind.Always(cond, "id", "fmt", ...)`, `rewind.Track(t)`         |
| Python   | `pip install "git+https://github.com/fzakaria/rewindvm#subdirectory=sdk/python"` | `rewind_sdk.always(cond, "id")`; the pytest plugin loads by itself |
| Java     | copy [`java/dev/rewindvm/sdk`](java/dev/rewindvm/sdk)                            | `Rewind.always(cond, "id")`, `@ExtendWith(RewindExtension.class)`  |
| Shell    | copy [`sh/rewind.sh`](sh/rewind.sh)                                              | `rewind_always id "message" test "$x" -eq 3`                       |

## The lines

A library for another language writes these, each in a single `write`,
and makes a schedule point with a `write` of zero bytes:

```text
rewind-sdk 1 always pass <id>
rewind-sdk 1 always fail <id> <message>
rewind-sdk 1 sometimes hit <id>
rewind-sdk 1 sometimes miss <id>
rewind-sdk 1 unreachable <id> <message>
rewind-sdk 1 test-begin <name>
rewind-sdk 1 test-end pass|fail|skip <name>
```

A message and a test's name are the rest of the line. The device keeps a
write of up to 4096 bytes as one line.
