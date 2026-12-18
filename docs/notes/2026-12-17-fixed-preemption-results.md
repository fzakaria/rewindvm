---
date: 2026-12-17
kind: design
revision: 412c1669
---

# Fixed preemption in the CLI

Use `--preempt` when a job needs a thread switch in the middle of
computation. Keep exit-based timer delivery as the default. A job that
already yields regularly pays for extra counter interrupts and memory
for retries. See [operating limits](../pmu.md#preempting-a-computing-thread).

The [initial investigation](2026-12-17-seed-deterministic-preemption.md)
found two independent recordings 24 iterations apart. The [prototype](2026-12-17-live-preemption.md)
selected a branch before running to its successor. The CLI now uses
that algorithm in the [VMM](../../crates/rewind-vmm/src/preempt.rs).
The old hidden flag and its recording format are retired. Record jobs
again with `--preempt`. The recorded columns below refer to the old flag.

## What determines a run

The manifest stores `"preemption": "fixed_v1"`. The clock event, CPU model
and guest inputs are part of the spec as usual. Hold the epoch fixed if
repeating a command on another day. Each execution computes the target
from the settled branch count and the guest timer. A fork uses the same
rule before and after changing the schedule. The margin and overshoots
are local to the machine. An export needs no list of PCs for this mode.

For each armed step the VMM asks perf for a sample 262,144 branches
before the chosen boundary. If the guest gets that far, the observed
skid estimates how much earlier to request the next sample. The margin
is that skid plus a quarter of it and 256 branches, capped at 131,072.
A signal at or beyond the boundary is too late even at equality. Only
a synchronous successor breakpoint there can deliver the timer.

The [run loop](../../crates/rewind-core/src/run.rs) retries from the
latest recording stop or the last compared replay keyframe. Until the
first stop it uses the original starting state. The VMM checks the
counter before publishing a port or MMIO exit. It repeats the prefix
silently so observers see each record once, then saves the start of
the missed step for the next retry. Only the missed step gets
twice the measured skid, clamped to 256 through 131,072 branches. A miss
at the cap is an error.

A recorder keeps one compressed copy of RAM. The first stop includes pages
inherited from a fork. Later stops update the dirty pages and the shared
page the monitor writes. A rollback restores those pages, the vCPU,
interrupt controllers, devices and both trace encoders. With keyframes
disabled the recorder still needs the dirty log and uses the same
spacing based on guest work. The spacing targets a quarter second of
work on the reference host. A single step can take longer.

The VMM reads `entry_SYSRETQ_end` and `native_irq_return_iret` from the
guest kernel ELF. During the last stretch it traps the fault return
and up to two user successors. A block that can reach a syscall also
traps the syscall return. GDB can use the remaining register.

A fault can redirect execution even in a straight-line block. On a
return with RF set, the CPU can
pass a breakpoint at the faulting instruction. Decode the resumed
block before allowing that instruction to run. Never set TF to walk
the last branches.

## Independent boots and replay

I used the same kernel, executables and `v3-compat` on a Ryzen 7 7840U
and an EPYC 7763 with the AMD workaround active. For each of four CLI
jobs on each host I used five separate run stores, seed 42, schedule
zero and epoch 1700000000. All 40 fixed runs succeeded. The ten trace
files per job had identical SHA-256 digests and the same run id. Under
the older flag, each of the five runs per host had a different id and
trace for the spin, awk and Go allocation tests. The HTTP/2 CLI job
completed under branch time without needing a fixed interrupt.

The separate KVM test boots eight initramfs images with adaptive,
256, 1,024 and zero initial margins. Zero forces rollback. On each
host all four runs per image agreed on the records and the normal
keyframe comparison at every timer, including reconstructed RAM.
All 33 timer positions agreed across hosts. The cross-host comparison
does not include RAM. Eight other schedule seeds on the Ryzen produced
eight distinct sequences for the Go allocation loop, each reproducible
across all four margin policies.

The signal probe handles two deliberate invalid instructions. Its
control forces an ordinary exit during the walk, which initially failed
when the decoder reached `ud2`. The handler now runs and both controls
match the uninterrupted state at the next exit. The page-fault probe
adds a 16,384-branch trial and checks that the walk trapped an actual
`iretq`. The original HTTP/2 initramfs test still needs preemption.
Repackaging the executable into a root image changes the inputs.

I also ran the [allocation test](../../tests/preempt-gc.go) as `/bin/job`
with the [documented command](../pmu.md#preempting-a-computing-thread)
on the Ryzen after removing the old flag. Two fresh stores produced
byte-identical traces with 35 collections, 23,045 steps and 1,913
context switches. Both replays matched all five keyframes.

## Hybrid Intel cores

On 2026-12-18 I ran Rewind 0.20.0 (`4294438c9a05`) on a Core Ultra X9
388H with Linux 7.3.4 and APICv enabled. Linux exposes two PMUs,
`cpu_core` on CPUs 0 through 3 and `cpu_atom` on CPUs 4 through 15.
The last four CPUs have a separate L2 and report no L3. Both PMUs
counted 58,072,998 branches on each self-test boot and agreed at
every step.

I ran all 11 [KVM probes](../../tests/fixed-preempt.sh) on CPU 1, CPU 5,
CPU 13 and with unrestricted affinity. All 44 timer positions matched
across placements by step, branch count and instruction address. Within
each placement, changing the margin preserved the records and machine
state at every timer. A zero margin forced 176 late interrupts across
the four placements. All recovered.

The Go HTTP/2 test passed on all four placements. Its exit-only control
stayed at step 1,403 for another 100 million branches. With preemption,
the timer fired at branch 14,110,441, PC `0x4200dc` on Intel. The same
image on the Ryzen stopped at branch 14,105,441, PC `0x420093`.
The [CPU vendor is part of the input](../design.md#limits).

For the CLI I used `--clock branches --preempt --cpu v3-compat --seed 42
--epoch 1700000000` and a fresh store per run. I ran the spin and Go
allocation tests three times each on CPU 0, 6 and 12, with unrestricted
affinity and while cycling affinity through those CPUs. Each job produced
15 byte-identical traces. All 30 replays matched every keyframe.

I repeated the spin test with 96 handoffs. Pinning the process to CPU 0
and moving it between CPUs 0, 6 and 12 produced identical traces.
Replaying the pinned recording with a 5 ms sleep between affinity changes
matched the whole machine at all seven keyframes.

## Faulting in an instruction page

The store probe covered first writes to data pages. A separate
[fetch probe](../../tests/preempt-fetch.c) on the Ryzen put the two
bytes of a nop on different pages. The monitor used to stop at
`0x7f8098eddfff` when the decoder ran out of bytes. When the missing
page has no translation, let Linux take the fault and trap the return
before resuming the walk. A malformed opcode still stops the run.

The fetch probe matched at all four timers across five starting
margins, including zero and 16,384 branches. The earlier eight-guest
comparison across hosts predates the fetch probe.

The [cold page probes](../../tests/preempt-cold.c) discard mappings
before calling through a cold table or entering cold code. Both used
to abort. Linux now faults in the page and the monitor resumes at the
return to user mode. A return instruction that faults needs the stack
pointer from the interrupt frame to read the saved destination.

## Retrying in the middle of a build

I ran three fresh GNU hello builds with `--no-keyframes --preempt`,
seed 42, epoch 1797552000 and `v3-compat` on the Ryzen. The first used
the previous restart path and the second used the rolling copy. In a
scratch binary I forced the first timer past step 50,000 to request zero
lead time. The interrupt arrived 22 branches late at step 50,839.
The recorder restored step 49,371 and repeated 1,467 completed steps.

All three builds matched the store output and had byte-identical
traces over 111,577 steps. Peak RSS went from 341 MiB before the
change to 488 MiB with the uncompressed copy. The forced run used
489 MiB. I repeated the build with compressed recovery pages. Peak RSS
was 372 MiB and the trace and store output still matched. These are
individual runs. Memory use depends on what the guest writes.

The eleven KVM probes passed on the Ryzen. A GDB client attached to
the spin test at step 718 could continue to normal exit and, in a new
session, stop at `printf` after the timers fired.

I reran the release benchmark with the rolling copy on the Ryzen.
Each workload produced one run id and one trace hash across five
fresh stores. Median VM times were 208 ms for the handoff, 284 ms
for awk, 196 ms for HTTP/2 and 505 ms for the GC loop. With plain
branch time awk took 171 ms. The handoff and GC controls timed out.

## Continuing in GDB

Three handoffs rarely exposed a missed interrupt. With 96 handoffs,
all ten GDB sessions failed after continuing from step 718. Ordinary
replay of the same recording matched all seven keyframes. GDB resumed
the VMM directly and skipped the recorder's retry loop.

I checked the callers of `Machine::run`. GDB, reverse searches, watchpoint
searches, bisection, file inspection and timer inspection now use the
same live retry path. Single-stepping needs no overflow interrupt.
The two callers of `run_once` outside the VMM run loop handle misses
themselves. One is the core recording and replay loop. The other is
the KVM test that varies the lead time.

A debugger can change memory and stop halfway through a step. On
continue, the VMM saves the live machine, including the counter value
and the count already charged to guest time. A child process holds
RAM through copy-on-write. If the host refuses the child or a test
read of its memory, the VMM copies the written pages. The VMM refreshes
the snapshot after 100 million branches at a step boundary and after
each console poll so a retry cannot consume the same input twice.

All nine repeat sessions exited normally. I also changed `spins` by
12,345 and broke at `printf`. The first count rose from 16,678,620 to
16,690,965. The KVM test forces a miss after a stop inside a step and
compares the resulting machine with an uninterrupted run.

## Repeated misses between keyframes

One fresh recording of the 96 handoffs timed out after 90 seconds at
step 1,915. Another took 40.76 seconds. The first two keyframes were
at steps 256 and 1,676. A miss in that gap could force the recorder
to repeat more than a hundred timers. Another miss in the same gap
sent the recorder back to step 256 again.

I forced the first attempt at every timer in the awk test to arrive
late. Replay restarted from boot 16 times. Saving the prefix after
catching up brought the restart count down to one. The VMM keeps the
page numbers from each intervening dirty log read for the next keyframe.
The test reconstructs RAM from the deltas and compares every page
against a full snapshot of the reference run.

Three fresh recordings of the handoffs then took 3.28, 2.54 and
8.80 seconds. All three matched the earlier trace byte for byte
and matched all seven keyframes on replay.

## Memory per batch

The recorder skips zero pages and compresses dirty pages individually
with zstd. Pages that do not shrink stay raw. Each batch keeps a weak
reference to one candidate per guest page number. Workers compare every
byte before sharing a page. A write replaces the worker's reference,
so a peer can still restore the old contents.

I ran BusyBox awk for a million iterations on the Ryzen with four
workers, four schedules and the unperturbed job. Each measurement
started with a fresh store. RSS covers the entire process.

| Clock and recovery policy     | Peak RSS (MiB) | Wall time (s) |
| ----------------------------- | -------------: | ------------: |
| Branches without preemption   |       329, 330 |    1.80, 1.79 |
| Preemption with raw pages     |       670, 705 |    2.32, 2.34 |
| Compressed pages              |       578, 532 |    2.55, 2.52 |
| Compressed pages with sharing |       516, 525 |    2.52, 2.54 |
| Sharing and saving the prefix |       500, 464 |    2.62, 2.60 |

All 20 trace files from the last build matched the original build
byte for byte, including the runs without preemption. The memory
script below repeated the last two preemption batches at 465 and
477 MiB in 2.58 and 2.56 seconds. The savings depend on how much
memory the workers have in common.

## Release measurements before in-memory recovery

The table gives median VM wall time in milliseconds over five runs,
without keyframes. The spin and GC controls reached the three-second
timeout under both clocks without preemption. The awk loop ran under
plain branch time in 165 ms on the Ryzen and 268 ms on the EPYC.
Clock-at-exit medians were 162 and 264 ms respectively.

| Job                  | Ryzen fixed | Ryzen recorded | EPYC fixed | EPYC recorded |
| -------------------- | ----------: | -------------: | ---------: | ------------: |
| Two-thread handoff   |         129 |            103 |        263 |           146 |
| BusyBox awk          |         218 |            169 |        374 |           277 |
| Go HTTP/2            |         133 |            131 |        194 |           184 |
| Go allocation and GC |         379 |            311 |        587 |           473 |

The recorded jobs can take different schedules and do different
amounts of work. The GC numbers in particular cannot isolate monitor
overhead. On a second Ryzen batch the fixed handoff median reached
251 ms with the same trace. Skid and retries affect wall time.

On the Ryzen, two fresh GNU hello 2.12.3 builds with the release
binary took 21.55 and 14.26 seconds without keyframes. Both matched
the store output, with the same 111,698 steps and byte-identical
traces. Replay matched 26,397 events, 20,840 context switches and
57,858 read/write records. Single comparison runs took 11.50 seconds
under branch time and 11.54 under exit time. An earlier trial using
the 2023 epoch failed configure's timestamp check. The builds above
used the same current-day epoch.

## What a wide margin costs

I forced the monitor to start early on every timer in the release
KVM test. These individual Ryzen trials include boot and the test's
per-interrupt checkpoints. The automatic and forced runs agreed on
all positions, records and guest state.

| Guest               | Automatic | 16,384 branches early | 131,072 branches early |
| ------------------- | --------: | --------------------: | ---------------------: |
| Handoff, six timers |    0.22 s |                1.56 s |                11.67 s |
| awk, eight timers   |    0.33 s |                3.32 s |                22.65 s |

If the request goes out 131,072 branches early and the host delivers
it 100 branches late, 130,972 branches remain. Each needs at least one
execution breakpoint. At the same margin, a late delivery that still
lands before the target leaves less work. An overshoot adds a restart.

## Run the checks

```sh
nix develop -c bash tests/preempt.sh
nix develop -c bash tests/preempt-bench.sh
nix develop -c bash tests/fixed-preempt.sh
nix develop -c cargo test -p rewind-core a_late_counter_interrupt_retries -- --ignored
nix develop -c bash tests/preempt-gdb.sh
nix develop -c bash tests/preempt-memory.sh
```

The first script compares trace files from two fresh stores, then tests
replay, restore, GDB with and without a breakpoint, a fork and a
replayable export. The second compares the release CLI modes. The
third tests the live VMM on KVM. The core test
forces a late sample in the CLI's retry path and checks every record
against the reference run with the measured margin. The test forbids a
reboot after two keyframes and also when recording without keyframes.
The last two scripts exercise the 96 handoffs in GDB and measure peak
memory across parallel schedules.
