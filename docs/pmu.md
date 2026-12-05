# Time inside the VM

Rewind replays a run exactly, so the programs inside the VM cannot read your
machine's real clock: two runs would see different times and could go
different ways. Rewind keeps a clock of its own for the VM instead, in one of
two ways. This page explains both, and the one setting AMD machines need. The
site publishes it at <https://rewindvm.dev/counter-time.html>, the link
`rewind` prints.

## The short version

- **Intel:** nothing to do. Rewind uses counter time. On a hybrid Intel CPU,
  with performance and efficient cores, it counts on every kind of core and
  adds the counts up, and the self-test runs on each kind: they must all
  count the same for runs to use counter time.
- **AMD Ryzen or EPYC:** run `sudo rewind pmu enable` once after each boot,
  or turn on the NixOS setting below. Until then Rewind records with exit
  time and prints:

  ```console
  rewind: recording with exit time: this AMD CPU's branch counter is not exact until rr's workaround is set. ...
  ```

  Runs still work and still replay exactly. What changes is how the VM's
  clock moves.

- `rewind pmu status` says which clock your runs will use.

## What the two clocks do

By default, Rewind advances time when the VM hands control back to the
monitor. A clock read or a system call that reports a file or a process
counts as one step. With the same inputs, each step occurs at the same
point in the program.

**Exit time** moves the clock 5 microseconds per step. When nothing is
runnable, it jumps straight to the next timer, so `sleep 10` takes ten
seconds on the VM's clock and almost none of yours.
Computation between steps takes no time at all: a program that computes for
a second of real time sees a few microseconds pass.

**Counter time** also adds the work done since the last step. Your CPU's
performance counter counts the conditional branches the VM's programs run,
and each one adds a nanosecond. Rewind adds the count to the clock at
each step. An exact counter gives the same count on every run.

Building GNU hello in the VM shows the difference:

| Clock        | Time inside the VM | Time on your machine |
| ------------ | ------------------ | -------------------- |
| Exit time    | 2.1 s              | 15.7 s               |
| Counter time | 11.7 s             | 14.2 s               |

With exit time, timing in code that computes is off. A check that some
computation finishes within a second always passes, and a timeout that
should fire during a long computation never does. Counter time gives such
code a clock close to the real one.

## Preempting a computing thread

Even with `--clock branches`, Rewind normally delivers timers at guest
exits. A thread spinning on a lock can keep the only vCPU while the
thread that could release the lock waits to run. With an exact branch
counter, `--preempt` lets a timer interrupt the loop.

Go's garbage collector can spin this way when `GOMAXPROCS` is above 1.
To keep GC enabled with `GOMAXPROCS=4`, run the job with preemption.

```console
$ rewind pmu status
$ rewind run --root ./root --cores 4 --clock branches --preempt -- /bin/job
$ rewind replay @
```

The Go 1.26.10 HTTP/2 test that previously stalled and a four-worker
allocation loop both completed with GC enabled on Ryzen and EPYC.
Without an exact counter, try `--env GOMAXPROCS=1`. Disabling automatic
collection with `--env GOGC=off` is an option if the heap fits in the VM.

On a long stretch without exits, the interrupt comes immediately after
the conditional branch that takes the thread 10 million user branches
past its timer deadline. A guest exit before that point handles the
timer normally. The run spec calls the policy `fixed_v1`. Fresh runs
compute the same position from the same inputs, including the guest
image, CPU model, seed, epoch and schedule. Use `rewind show @` to see
the command with the epoch fixed. A fork keeps the policy.

The CPU's overflow interrupt can arrive late. Rewind measures how late
in the same stretch of code, then asks for another interrupt early.
Hardware breakpoints and the instructions in guest memory tell Rewind
where the target branch went. If the counter has already reached the
target, Rewind retries that step with more lead time. A miss at the
maximum margin stops the run. The guest deadline stays fixed.

While recording, Rewind keeps one recovery point in memory and updates
it at keyframe intervals, even with `--no-keyframes`. A late interrupt
repeats the work since the last point. Before the first point, a retry
starts at boot or the inherited keyframe. Once the VM catches up,
Rewind saves the start of the missed step. Another late interrupt can
then retry from there.

Rewind compresses changed pages. Parallel workers can share identical
pages in the same batch. If every page differs and compresses poorly,
allow up to another copy of the RAM each guest has touched plus the
page index. Each branch left to walk also costs at least one trip from
the guest to the monitor. Keep the default for jobs that already yield
often enough.

The implementation targets ordinary 64-bit user code on one vCPU and
needs the Rewind kernel's symbols. A guest hardware breakpoint or
watchpoint enabled at the start of a step defers preemption until the
next guest exit. With `rewind gdb`, the timer reserves three hardware
debug registers. GDB has one left and can put additional software
breakpoints in mapped memory. Reverse debugging operations that need
the counter interrupt are unavailable.

When you continue in `rewind gdb`, Rewind saves the live VM so a retry
preserves your edits and breakpoints. The snapshot uses copy-on-write
where available. If the host cannot create a snapshot process, Rewind
copies the pages the guest has written.

Avoid self-modifying code and programs that debug themselves. An
unsupported transfer or unexpected count stops the run. A loop in the
kernel or without conditional branches still needs a timeout. The KVM
tests have run on AMD Zen 3 and Zen 4. Intel preemption is unverified.

## Why AMD needs a setting

Counter time needs the branch count to be the same on every run. On AMD Zen
CPUs it is not, out of the box: a speculation feature around locked
instructions makes the counter count a few extra branches, a few in tens of
millions. A second of work is billions of branches, so two runs disagree
almost at once and a recording would not replay. rr, the record and replay
debugger, has the same problem and documents the same fix: set bit 54 of the
model-specific register `0xc0011020` on every CPU, which turns that
speculation off.

`sudo rewind pmu enable` makes that change:

```console
$ sudo rewind pmu enable
set the branch counter workaround on 16 CPUs, until reboot
```

It needs root, because it writes the register through `/dev/cpu/*/msr`, and
it lasts until you reboot. It changes how the CPU speculates for every
program on the machine; Rewind has not measured what that costs them. It
also leaves a note in `/run/rewind/amd-branch-workaround`. Reading the
register back needs root too, and the note is how Rewind, running as you,
knows the setting is on.

## Checking

```console
$ rewind pmu status
cpu: AMD Zen (family 25)
amd workaround (MSR 0xc0011020 bit 54): set by `rewind pmu enable` this boot
perf_event_paranoid: 2
probe branches: 3000000 branches, as built
probe locked: 2000000 branches, as built
probe not-branches: 1000000 branches, as built
probe exits: 8192 branches, as built
self-test: 58071879 and 58071879 branches, exact at every step
runs will use counter time
```

The self-test runs a small program twice in the VM, threads adding to one
shared number, which is the pattern the miscount comes from, and compares the
branch count at every step. It also runs four probes, loops whose branch
counts are known from how they are written, and the counter must read
exactly those counts. A counter can agree with itself and still count the
wrong branches; a run recorded with it would replay differently on another
machine. Rewind uses counter time when the self-test
passes and, on AMD, the setting is on. On AMD the self-test alone is not
enough: without the setting, its two runs sometimes agree by chance. Rewind
remembers the verdict until the next boot, and `rewind pmu status` runs the
test again.

## Every boot on NixOS

Use the flake's `programs.rewind` module:

```nix
inputs.rewind.url = "github:fzakaria/rewindvm";

# in your configuration, with inputs.rewind.nixosModules.default imported
programs.rewind.enable = true;
programs.rewind.amdBranchCounterWorkaround = true;
```

The module loads the `msr` kernel module and runs `rewind pmu enable` at
boot. It also puts `/run/rewind`, where `rewind pmu enable` notes the
setting, in Nix's build sandbox, so a derivation that runs Rewind in its
build gets counter time too. With `programs.rewind.systemFeature` set, it
also runs `rewind pmu selftest` at boot, which keeps the verdict of the
self-test in `/run/rewind/pmu-selftest` for every user, so builds do not
run the self-test again.

## Choosing yourself

`--clock exits` or `--clock branches` on `rewind run`, `nix` or `check`
overrides Rewind's choice. `--clock branches` refuses where the counter is
not exact this boot, rather than record a run that would not replay. A run
remembers its clock and replays with it. A
run recorded with counter time replays exactly only on a machine whose
counter is exact too; one recorded with exit time does not depend on the
counter.
