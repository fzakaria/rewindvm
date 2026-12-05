---
date: 2026-12-17
kind: design
revision: c930910d
---

# Fixed preemption on KVM with live guest code

See the [CLI results](2026-12-17-fixed-preemption-results.md) for the
subsequent implementation and release measurements.

Keep the experiment. On two AMD hosts the monitor broke the Go HTTP/2
hang at the same instruction on independent boots. Each boot computed
the interrupt position from the guest's execution up to that point.
The previous [24-iteration difference](2026-12-17-seed-deterministic-preemption.md)
came from letting perf choose the position.

The [prototype](../../crates/rewind-vmm/src/machine_tests/fixed.rs) runs
in a test binary. At the time of the experiment the hidden CLI flag
recorded where perf stopped the guest. The [current flag](../pmu.md#preempting-a-computing-thread)
uses the fixed boundary tested here.

## The original hang

I built Go 1.26.10's unmodified `net/http` test binary with cgo disabled.
The guest ran `TestServerKeepAlivesEnabled/h2` with `GOMAXPROCS=4`,
GC enabled and one vCPU. The test checks the subtest's PASS line because
Go can exit successfully when a filter matches nothing.

| Run                 |  Step | Retired user conditional branches | Result                                                   |
| ------------------- | ----: | --------------------------------: | -------------------------------------------------------- |
| Exit-only on Ryzen  | 1,402 |                       114,105,470 | Still waiting for the next exit                          |
| Exit-only on EPYC   | 1,402 |                       114,107,371 | Still waiting for the next exit                          |
| Fixed on both hosts | 1,403 |                        14,105,441 | Timer at `0x420093` in `runtime.unlock2`, subtest passed |

The exit-only control stops on a diagnostic overflow 100 million
branches beyond the intended interrupt. Its late arrival accounts for
the last digits in the first two rows. The control establishes a lower
bound on the wait. It cannot establish an infinite loop.

The contract requires identical inputs, including the kernel, initramfs,
CPU model, guest seed, epoch and schedule. In a second archive with the
same Go executable but different job JSON formatting, the boundary was
in `runtime.lock2`. Alternating the two archives reproduced each archive's
own position. Even a matching step and count cannot replace matching the
input image.

## Where the timer belongs

For an armed timer, let B be the settled branch count at the beginning
of the step. At the current clock rate, one branch adds one nanosecond.
Compute the target once per step.

```text
T = B + max(deadline_ns - now_ns, 0) + 10_000_000
```

The grace interval preserves the existing policy of letting an ordinary
exit handle most timers. If an exit occurs before T, process the exit
normally and compute a new target for the next step. Otherwise take one
timer step immediately after conditional branch T, before executing its
successor. Two visits to the same instruction in a spin loop have
different counts. Two instructions at the same count can have different
memory effects.

1. Arm perf at T minus a host margin. A sample below T is a place to
   start decoding. At or beyond T, discard the attempt even if the first
   indication is an I/O exit. At equality a store may have retired.
2. Read the stopped guest's code through CR3. Decode up to the next
   transfer with iced-x86. Put hardware execution breakpoints at the
   target and fallthrough of a conditional jump. If a target lies
   ahead inside the block, trap at the jump first to avoid stopping on
   the way there. Use the resume flag to pass a trap at the current pc.
3. For a direct call or jump, follow the destination. For an indirect
   transfer, first trap at the instruction so the preceding instructions
   can compute its operands. Resolve the destination from registers or
   memory, including the stack for a near return. A syscall can return
   to the next user instruction. For an overflow already inside the
   kernel, trap at the known `sysretq`, then at RCX. Only the kernel
   return site comes from `objdump`.
4. Require the expected breakpoint and counter delta on every hop.
   A conditional jump adds one. Other transfers leave the count alone.
   An ordinary exit below T ends the walk. A guard overflow at T + 1
   catches a missed trap if branches keep retiring. Fail on an
   unexplained stop. At T remove the traps, drain pending I/O and call
   `after_step(Quantum::Skip)` once. Debug exits never advance the step.
5. On a late initial sample, restore the preceding timer checkpoint or
   boot and truncate the observer's records to the saved prefix. Retry
   with twice the observed skid, clamped to [1,024, 131,072]. A miss at
   the cap fails the run. Reset the margin after a successful timer.

The argument depends on an exact counter, stable code and complete
knowledge of control flow between traps. Under those assumptions, a
trap at a successor with the expected delta proves the next boundary.
Induct over the transfers until T. The margin changes the length of the
walk. A fault or signal can invalidate the induction by redirecting
execution to a different path that later reaches the same pc and count.
The counter check alone cannot rule out that case.

## What passed

Both hosts used the AMD workaround, `v3-compat`, one vCPU, a 256 MiB
guest and the same kernel and archives. For each guest I ran three
independent boots per host. Initial margins were 256, 1,024 and zero.
Zero forces rollback on every timer. No trial gets another trial's
interrupts as input.

| Guest                                           | Timer steps per boot | What the test exercises                                                 |
| ----------------------------------------------- | -------------------: | ----------------------------------------------------------------------- |
| Two-thread handoff                              |                    6 | A one-iteration error changes the printed spin count                    |
| Alternating jump                                |                    1 | Both successors and flags saved by `pushfq`                             |
| Loop with `getpid`                              |                    1 | Kernel entry and flags saved in R11                                     |
| Static BusyBox awk                              |                    8 | An unmodified interpreter with calls and returns                        |
| [Go allocation loop](../../tests/preempt-gc.go) |                   12 | Four workers and at least one GC cycle                                  |
| Go HTTP/2                                       |                    1 | The [original scheduling problem](2026-10-03-preemption.md#the-problem) |

All 36 boots passed. Within each host, the test compared every emitted
record, all timer positions and the normal CPU and device fields at
each timer. It reconstructed RAM from the page deltas and compared the
bytes. Dirty page lists differed on some retries. Across hosts I compared
only the 29 (step, branch count, pc) tuples. All matched.

I also varied the schedule seed from 1 through 8 on the Ryzen for the Go
allocation loop. The schedules produced 9, 17, 4, 14, 25, 10, 15 and 12
timers respectively. All eight sequences differed. Each matched across
all three margins, for another 24 fresh boots.

For awk, the original static jump map failed at `0x4e208a`. The live
decoder passed. As an independent control, boot an uninterrupted guest
to its next ordinary exit at step 678. On another boot walk to the first
target, suppress the timer and continue to the same exit. On a third
boot aim one branch beyond the control's exit to force an ordinary
exit during the walk. The latter initially failed at `0x4eb869` with
`Paused`. After giving that exit precedence, both controls matched the
uninterrupted records, state and RAM on each host. This checks for
persistent effects at one exit. Transient changes can escape the check.

## Cost

On the Ryzen, forcing the initial margin to the retry cap made eight
awk interrupts cost about a minute. Each cell below is a single timed
trial in the debug build, including boot and checkpoints. Times exclude
comparison and compilation. The wide margins simulate the cost of
starting early on every interval. They say nothing about how often
such a skid occurs.

| Initial margin in branches | Handoff |     awk |
| -------------------------: | ------: | ------: |
|                        256 |  0.38 s |  0.43 s |
|                      1,024 |  0.39 s |  0.76 s |
|                     16,384 |  3.81 s |  7.40 s |
|                    131,072 | 28.23 s | 59.97 s |

The [recorded replay measurements](2026-12-17-seed-deterministic-preemption.md#cost-of-a-wider-margin)
use a known pc. The live decoder needs a VM exit for every conditional
branch left after the overflow. Indirect transfers may cost two more
exits each. Large margins hurt even when the loop rarely revisits the
final target.

On the EPYC all twelve Go allocation timers missed at an initial margin
of 1,024. The monitor recovered all twelve by retrying. Carry a recent
skid estimate between intervals as a host optimization and measure the
tradeoff against repeating work from a checkpoint. Keep a hard cap and
report the missed target if retries run out.

## How to integrate the design

1. Give fixed preemption a versioned variant in the run spec. Bind the
   counter event, branch clock and grace policy to the run identity.
   Exclude margins, retries and observed positions. Recompute each
   target on record, replay and fork. Continue reading recorded
   positions under the existing variant. A debugger can display a
   computed position without making that position a replay input.
2. Move the walk inside the VMM run loop. Before processing an I/O or
   MMIO exit, check for a missed target. Commit the exit only below T.
   Mirror the normal interrupt path, including pending delivery if the
   APIC cannot take the interrupt. Preserve a fixed target across pauses
   within a step. A keyframe at a completed step already supplies the
   deadline, branch base and virtual time to compute the next one.
3. Bound rollback storage. Keep one recent settled checkpoint and a
   trace cursor. Advance the checkpoint at timer steps and periodically
   on long stretches of ordinary exits. Retire old page versions.
   Buffer outputs until commit or verify the published prefix while
   replaying it with observer callbacks suppressed. Restore input
   cursors, pending I/O and schedule state. Never issue a visible write
   twice. The test stores every frame and all records in memory.
4. Restrict the first implementation to one vCPU and a verified exact
   PMU. Reserve the hardware debug slots and reject guest breakpoints.
   Disable competing debugger operations until they can share the
   monitor. Check pending events, interrupt shadows and RF before
   resuming. Treat a missing proof of the next instruction as an error.
   Falling back to the sampled pc would change the schedule.
5. Make kernel transitions explicit. The patched guest could report
   each user return to the monitor during the walk, including signal
   delivery and `iretq`. Validate the return address and address space
   before resuming. Test faults and instruction fetch across page
   boundaries, executable aliases and self-modifying code. Reject
   unsupported execution modes and transfers. A changing code page
   invalidates predictions even when the branch count matches.
6. Keep a host watchdog for kernel spins and loops without counted
   branches. A timeout is an incomplete run. A user branch counter
   cannot guarantee progress on either loop.

Before changing the flag, repeat the controls with deliberately injected
faults and signals, then force retries across trace writes, restores
and forks. Check for duplicate output and compare reconstructed memory.
Run on Intel hardware with the exact event validated. Neither AMD host
answers that question. Measure release-build time and peak memory on
a real build with frequent timers before considering a default change.

## Prior work

[Deterland, section 5.1](https://dedis.cs.yale.edu/cloud/papers/trios15-deterland.pdf#page=8)
already used early counter overflow and Intel Monitor Trap Flag to
stop a VM at a predetermined instruction count.
[Bedrock](https://brink.dev/blog/2026/06/25/bedrock-deterministic-hypervisor/)
describes reducing skid with Intel PEBS and using MTF for the remaining
instructions. The guest-visible TF failure in our KVM test concerns a
different mechanism from Intel's monitor trap flag.

[ReVirt](https://www.usenix.org/legacy/events/osdi02/tech/full_papers/dunlap/dunlap.pdf#page=8)
used an early branch overflow and breakpoints to reach a recorded
instruction on replay. Debuggers also have a long history of placing
breakpoints at possible next instructions.
[GDB's 2011 discussion](https://sourceware.org/legacy-ml/gdb-patches/2011-01/msg00397.html)
describes why signal delivery complicates that method.

The candidate contribution is narrower. A userspace monitor on AMD
KVM can choose a branch successor in advance by count alone, discover
the pc from live x86-64 code with hardware breakpoints, and retry from
a checkpoint on overshoot. The host needs no KVM patch. Rewind still
uses its own guest kernel and the AMD counter workaround. I found no
published implementation of that exact combination in the sources
above. The search cannot establish priority.

## Reproduce

Check `rewind pmu status` first. The script checks the AMD boot marker.
Use the same built artifacts when comparing hosts. Packaging and
compiler changes can alter the code and the schedule.

```sh
nix develop -c bash tests/fixed-preempt.sh
for seed in {1..8}; do
    FIXED_SCHEDULE=$seed nix develop -c bash tests/fixed-preempt.sh gc
done
for margin in 16384 131072; do
    FIXED_MARGIN=$margin nix develop -c bash tests/fixed-preempt.sh preempt awk
done
```

The [script](../../tests/fixed-preempt.sh) builds eleven guests by default, runs
the ignored KVM test and prints each trial's elapsed time and positions.
The wide-margin runs add one trial per guest to the normal checks.
