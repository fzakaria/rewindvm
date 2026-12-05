---
date: 2026-12-17
kind: design
revision: dff90336
---

# Can a seed determine where a computing thread stops?

Two boots with the same inputs must agree on the first interrupt before
either boot reads a trace. Otherwise a seed and a schedule from a failing
CI job cannot reproduce the failure. The [recorded interrupt design](2026-10-03-preemption.md)
can reproduce the execution given the recording. The following experiment
shows exactly what the recording supplies.

## Two fresh runs

The command below used the retired experimental flag. See the
[CLI results](2026-12-17-fixed-preemption-results.md) for the replacement.

On a Ryzen 7 7840U I ran the static [two-thread test](../../tests/preempt.c)
twice with the same guest image, one vCPU and the same clock. The main
thread increments a word in memory while waiting for the other thread.
A handoff requires a timer interrupt. Each conditional branch around
the loop adds one to the count the guest prints.

```sh
rewind run --root "$root" --clock branches --experimental-preempt \
    --seed 42 --schedule 0 --epoch 1700000000 --timeout 8 -- /preempt
rewind replay @
```

| Observation                  |         First boot |        Second boot |
| ---------------------------- | -----------------: | -----------------: |
| Run id                       | `77848e77c17f2cdf` | `6c21fc3320cb4145` |
| First interrupt step         |                720 |                720 |
| Instruction pointer          |         `0x4010b4` |         `0x4010b4` |
| Retired conditional branches |         16,695,013 |         16,695,037 |
| First count printed          |         16,678,633 |         16,678,657 |
| Total steps                  |                799 |                799 |

Both boots stopped on the load of the turn variable. The register digests
matched. The loop counter lived in memory and differed by 24. Removing
`preemption` from each spec left identical specs. Each recording replayed
its own trace and both keyframes exactly. Comparing just the step, pc or
register digest would have missed a difference visible to the program.

## Cost of a wider margin

I replayed each workload from boot through the VMM with dirty logging on,
forced one initial margin with `Machine::set_preemption_margin`, and
compared every emitted record against the saved trace. Times include boot
and execution. They exclude loading the spec and comparing keyframes.
Each cell is the median of three runs on the Ryzen. The spin test used
six interrupts. The second guest ran static BusyBox awk with
`BEGIN { for (i=0; i<500000; i++) s+=i; print s }` and took 17 interrupts.

| Branches requested early |     Spin |     awk |
| -----------------------: | -------: | ------: |
|                    1,024 |  0.325 s | 0.288 s |
|                   16,384 |  1.426 s | 0.314 s |
|                  131,072 | 10.543 s | 0.489 s |

These are forced margins, not observed skid. A wider margin arms the
hardware breakpoint earlier. Every visit to the target pc then costs a
VM exit. The spin loop hits that address every iteration. A program that
rarely revisits the address can run most of the interval at full speed.

With a zero initial margin, all six trials overshot. Retrying once from
boot with a 16,384-branch margin gave median totals of 1.759 s for spin
and 0.438 s for awk. Normal replay can restart from a compared keyframe.
The cost depends on how much work must be repeated.

## Counter accuracy and interrupt latency

The EPYC 7763 passed 11 of 12 counter self-tests without a verified AMD
workaround. One pair counted 58,072,998 and 58,073,000 branches. A Go
recording from the Ryzen missed interrupts at different steps on the
EPYC. After enabling the workaround the same recording matched 16 times
in 16 attempts. See [counter setup](../pmu.md) for the boot requirement.
An early interrupt can compensate for delivery latency. A wrong count
invalidates the position itself. Neither test host was Intel.

## A fixed boundary on independent boots

The [KVM experiment](../../crates/rewind-vmm/src/machine_tests/fixed.rs)
runs only in a test build. It boots the guest without a recording. The
CLI still uses recorded interrupts.

```sh
nix develop -c bash tests/fixed-preempt.sh
```

At a guest exit with a timer armed, compute the branch count T at the
deadline plus 10 million branches of grace. Let ordinary exits take
precedence if they arrive sooner. For a thread that keeps computing,
deliver the timer immediately after conditional branch T. The successor
of that branch gives a precise instruction boundary even when many
instructions retire at count T.

My first attempt used the debugger's branch stop to single-step the last
256 branches. At step 681 the counter read exactly 16,870,000. The guest
printed `TF leaked`. The debugger had changed the flags saved by `pushfq`.
A correct count alone could not make that execution correct.

The second attempt never asks KVM to single-step.

1. Ask perf to interrupt a margin before T. If the signal arrives at or
   beyond T, roll back. Even at T the guest can have run instructions
   past the branch. On a retry use twice the observed skid, at least
   1,024 branches and at most 131,072. Fail on a miss at the cap.
2. Find the next direct conditional jump. Put execution breakpoints at
   both successors. At the trap, verify that the counter advanced by
   exactly one. Repeat until T. Only the last trap delivers a guest timer.
3. Take a checkpoint at each delivered timer. A miss restores the last
   checkpoint or boot, discards subsequent records and recomputes the
   same target. The wider margin expires after the retry succeeds.

The counter sometimes interrupted `getpid` inside the kernel. Looking up
a kernel pc in the user program initially failed. The probe now traps
the guest kernel's `sysretq`, reads the user return pc from RCX and traps
there. The user branch count must stay fixed across both stops.

## Results and limits

The Ryzen 7 7840U and EPYC 7763 each ran three independent boots per
probe with initial margins of 256, 1,024 and zero. Zero forced a retry
at every interrupt. All 18 boots completed. Within each host and probe,
the interrupt positions, guest records and reconstructed RAM matched.
The normal keyframe comparison found no CPU or device differences at
any interrupt. I did not compare RAM between hosts.

| Static guest                         | Interrupts per boot | Check                                                     |
| ------------------------------------ | ------------------: | --------------------------------------------------------- |
| Two threads handing off three times  |                   6 | Printed counts and all six switch points agree            |
| Alternating branch in a polling loop |                   1 | Both jump directions execute and `pushfq` sees TF clear   |
| Polling loop calling `getpid`        |                   1 | Both `pushfq` and the copy of RFLAGS in R11 have TF clear |

The first interrupt in the handoff test was at step 681, branch
16,870,000, pc `0x4010b0`. The test boots the binary from an initramfs.
The earlier CLI example used a root filesystem image, hence the different
step numbers.

- On the Ryzen at step 714 a retry armed 1,024 branches early stopped
  16,993 branches past the target. The next attempt used a margin of
  36,034 and recovered the same boundary.
- On the EPYC, the six-interrupt test took 3.95 s with an initial
  margin of 1,024 and a fixed retry at 16,384. Sizing the retry from
  the observed skid took 1.21 s on the same image. These are individual
  debug-build runs including checkpoints. They give a reason to measure
  adaptive retries on a wider set of workloads.
- At step 704 on the EPYC one run reported 125 dirty pages and another 123. Comparing the lists failed. Applying each delta to its parent
  and comparing every byte in the union of changed pages passed.

The first prototype got jump addresses from `objdump` on a static probe.
The [follow-up design](2026-12-17-live-preemption.md) replaces the map
with live instruction decoding and tests the Go HTTP/2 hang on both hosts.
