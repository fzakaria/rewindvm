# Case study: a SIGPIPE in Nix's gc-closure test

Nix's functional test `gc-closure.sh` can fail with exit status 141. Rewind VM
failed it on the first run; the host passed it 200 times. We reported it as
[NixOS/nix#16546](https://github.com/NixOS/nix/issues/16546), and the fix
below was merged as [NixOS/nix#16547](https://github.com/NixOS/nix/pull/16547).

Scrub the recording in your browser: [open it in the viewer](https://rewindvm.dev/viewer/?url=examples/nix-gc-closure.rwd).

## The test

Lines 14 to 16 of
[gc-closure.sh](https://github.com/NixOS/nix/blob/203f85b2e851fc52e253e8e33eff5fb92936736a/tests/functional/gc-closure.sh#L14-L16)
split a derivation's two outputs:

```bash
    input2=$(nix build -f dependencies2.nix input2_drv --no-link --print-out-paths)
    input2_out=$(printf "%s" "$input2" | head -n1)
    input2_out2=$(printf "%s" "$input2" | tail -n1)
```

Meson runs each functional test as `bash -x -e -u -o pipefail`, so if `printf`
dies the pipeline fails and the test ends.

## Run it

The derivation is the functional tests of
[Nix master 203f85b2](https://github.com/NixOS/nix/commit/203f85b2e851fc52e253e8e33eff5fb92936736a),
narrowed to this one test
([flake](../../examples/case-studies/flake.nix)). `--epoch` fixes the VM's
clock, which seeds its randomness, so these are the runs you get. The
unperturbed run passes. `rewind check` runs the test under other thread
schedules and stops at the first that ends differently:

```console
$ rewind check --epoch 1794182400 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-git-gc-closure'
rewind: packing 217 store paths for nix-functional-gc-closure-2.36pre20260912_203f85b2
...
schedule  46: exited:1            64042 steps    run 6d61f382c539710d
...

schedule 46 ends differently from schedule 0; finding the step that decides it
schedule 46 limited to steps 707..62241 still ends differently
step 62240 decides it: a request to switch threads there makes the run fail

passing: run 0a9e6580e6d7d4ec, schedule 46 over steps 707..62240
failing: run 4e464182f5fe3502, schedule 46 over steps 707..62241
the two are the same run until step 62240

where /nix/store/10dxp0qxqxxsyiljrh2kp0xqhz6arhcx-bash-5.3p15/bin/bash -x -e -u -o pipefail gc-closure.sh first behaves differently:
  both          63685   359/359   fork() = 478
  both          63689   478/478   fork() = 479
  both          63692   478/478   fork() = 480
  failing       63741   479/479   SIGPIPE code=0 addr=0x0
  failing       63742   479/479   exit_group(bash) killed:SIGPIPE
  failing       63745   478/478   SIGCHLD code=1 addr=0x0
  failing       63746   478/478   exit_group(bash) exited:141
  passing       63714   479/479   exit_group(bash) exited:0
  passing       63731   478/478   SIGCHLD code=1 addr=0x0
  passing       63732   478/478   exit_group(bash) exited:0
  passing       63747   359/359   SIGCHLD code=1 addr=0x0

open both in the desktop app: rewind open 4e464182f5fe3502 63741 --compare 0a9e6580e6d7d4ec
```

Schedule 46 fails, and `check` narrows its perturbations to the one
step that decides it, 62240. The failing run's log has the test's last
lines:

```console
$ rewind log 4e464182
...
++(gc-closure.sh:14) nix build -f dependencies2.nix input2_drv --no-link --print-out-paths
...
+(gc-closure.sh:14) input2=$'/build/nix-test/main/gc-closure/store/ij8qwx0m6dvpmggqmq8zmhbaiw6ym8pg-dependencies-input-2\n/build/nix-test/main/gc-closure/store/hw6dm6rpyn ...
++(gc-closure.sh:15) printf %s $'/build/nix-test/main/gc-closure/store/ij8qwx0m6dvpmggqmq8zmhbaiw6ym8pg-dependencies-input-2\n/build/nix-test/main/gc-closure/store/hw6dm6 ...
++(gc-closure.sh:15) head -n1
+(gc-closure.sh:15) input2_out=/build/nix-test/main/gc-closure/store/ij8qwx0m6dvpmggqmq8zmhbaiw6ym8pg-dependencies-input-2
...
++(gc-closure.sh:14) nix build -f dependencies2.nix input2_drv --no-link --print-out-paths
...
+(gc-closure.sh:14) input2=$'/build/nix-test/main/gc-closure/store/ij8qwx0m6dvpmggqmq8zmhbaiw6ym8pg-dependencies-input-2\n/build/nix-test/main/gc-closure/store/hw6dm6rpyn ...
++(gc-closure.sh:15) printf %s $'/build/nix-test/main/gc-closure/store/ij8qwx0m6dvpmggqmq8zmhbaiw6ym8pg-dependencies-input-2\n/build/nix-test/main/gc-closure/store/hw6dm6 ...
++(gc-closure.sh:15) head -n1
+(gc-closure.sh:15) input2_out=/build/nix-test/main/gc-closure/store/ij8qwx0m6dvpmggqmq8zmhbaiw6ym8pg-dependencies-input-2
...
1/1 main - nix-functional-tests:gc-closure FAIL             0.68s   (exit status 141 or signal 13 SIGPIPE)
...
```

```console
$ rewind replay 4e464182
identical to the recording: 10279 events, 9791 context switches and 18611 read and write records over 63930 steps, and the whole machine at its 10 keyframes
```

`input2_out` got the right value, and the test still died of signal 13.

## What died

The events around the failure, and the processes just before it:

```console
$ rewind events 4e464182 --from 63666 --to 63766
     63668   470/471   exit_group(nix) exited:0
     63670   359/359   SIGCHLD code=1 addr=0x0
     63685   359/359   fork() = 478
     63689   478/478   fork() = 479
     63692   478/478   fork() = 480
     63708   480/480   execve("/nix/store/2gfxiwls9hbgwdwcy43mprchwsq36mg6-coreutils-9.11/bin/head", ["head", "-n1"])
     63734   480/480   exit_group(head) exited:0
     63741   479/479   SIGPIPE code=0 addr=0x0
     63742   479/479   exit_group(bash) killed:SIGPIPE
     63745   478/478   SIGCHLD code=1 addr=0x0
     63746   478/478   exit_group(bash) exited:141
     63750   359/359   SIGCHLD code=1 addr=0x0
     63764   359/359   exit_group(bash) exited:141

$ rewind ps 4e464182 63714
     1 /init
    34   bash -e /nix/store/l622p70vy8k5sh7y5wizi5f2mic6ynpg-source-stdenv.sh /nix/store/shkw4qm9qcw5sc5n1k5jznc83ny02r39-default-builder.sh
   358     /nix/store/lb41b0anx1f98y9y5s9mdv97gjgsq740-python3-3.14.7/bin/python3.14 /nix/store/r72868g8znkk4m8pmwsn3cf8v3h84mr0-meson-1.12.1/bin/meson test --no-rebuild --print-errorlogs gc-closure
   359       /nix/store/10dxp0qxqxxsyiljrh2kp0xqhz6arhcx-bash-5.3p15/bin/bash -x -e -u -o pipefail gc-closure.sh
   478         /nix/store/10dxp0qxqxxsyiljrh2kp0xqhz6arhcx-bash-5.3p15/bin/bash -x -e -u -o pipefail gc-closure.sh (fork)
   479           /nix/store/10dxp0qxqxxsyiljrh2kp0xqhz6arhcx-bash-5.3p15/bin/bash -x -e -u -o pipefail gc-closure.sh (fork)
   480           head -n1
```

478 is the command substitution, 479 runs `printf` and 480
runs `head`. `head` exits 0, then 479 dies of SIGPIPE and the test
exits 141.

## Count the writes

`rewind cat` reads a file in a fork of the run at any step. `/proc/<pid>/io`
counts each process's writes:

```console
$ for step in 63719 63733 63741; do echo "step $step"; rewind cat 4e464182 $step /proc/479/io | grep -E '^(wchar|syscw)' | sed 's/^/  479 /'; rewind cat 4e464182 $step /proc/480/io | grep -E '^(wchar|syscw)' | sed 's/^/  480 /'; done
step 63719
  479 wchar: 224
  479 syscw: 1
  480 wchar: 30
  480 syscw: 1
step 63733
  479 wchar: 316
  479 syscw: 2
  480 wchar: 30
  480 syscw: 1
step 63741
  479 wchar: 316
  479 syscw: 3
rewind: /proc/480/io: no such file at this step
```

The first write of each is its `bash -x` trace line. At 63719 both
have made theirs, and `printf` has written no store path yet. By
63733 `printf` has written the first store path. In the
next step, 63734, `head` echoes that store path, the
92 bytes `input2_out` holds with its newline, and exits, so no
step shows its count after the echo. At 63741 `printf`'s third write
adds no bytes: the pipe has no reader left.

## Root cause

bash line-buffers its own standard output, so `printf` writes one line per
`write` call. On the host, with the same bash and the two paths from the run:

```console
$ export X=$'/build/nix-test/main/gc-closure/store/ij8qwx0m6dvpmggqmq8zmhbaiw6ym8pg-dependencies-input-2\n/build/nix-test/main/gc-closure/store/hw6dm6rpynd7hmhl1mnp0z4m28lfbx4b-dependencies-input-2-out2'
$ strace -f -e trace=write -o /dev/stdout bash -c 'set -o pipefail; y=$(printf "%s" "$X" | cat)' | grep write
1281845 write(1, "/build/nix-test/main/gc-closure/"..., 92) = 92
1281845 write(1, "/build/nix-test/main/gc-closure/"..., 96) = 96
```

The buffering is set in `shell_initialize` in bash 5.3's
[shell.c](https://git.savannah.gnu.org/cgit/bash.git/tree/shell.c?h=bash-5.3).
`head -n1` exits after the first line. If it does so between the two writes,
the second write raises SIGPIPE, `pipefail` makes the pipeline's status 141,
and `-e` ends the test.

## Who had the CPU

`rewind threads` prints which process held the CPU through each stretch of
steps:

```console
$ rewind threads 4e464182 --from 63708 --to 63746
     63708      63719       480/480  head
     63720      63720       479/479  bash
     63721      63731       358/358  meson
     63732      63732     kernel 11  ksoftirqd/0
     63733      63734       480/480  head
     63735      63735     kernel 11  ksoftirqd/0
     63736      63737       359/359  bash
     63738      63738       478/478  bash
     63739      63739     kernel 11  ksoftirqd/0
     63740      63742       479/479  bash
     63743      63743     kernel 11  ksoftirqd/0
     63744      63746       478/478  bash
```

`head` blocks in `read` by 63719. `printf` writes the first store
path at 63720, which wakes `head`. `head` runs at 63733 and exits,
and `printf` only gets the CPU back at 63740; its next write, at
63741, raises the SIGPIPE.

## How often it fails

```console
$ rewind check --epoch 1794182400 --all --schedules 256 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-git-gc-closure'
schedule   0: exited:0            79735 steps  a50a5ab6d992  run 03ce8677456d9d29
schedule   1: exited:0            94533 steps  a50a5ab6d992  run ce99be13b494b1e4
...
schedule  46: exited:1            64042 steps    run 6d61f382c539710d
...
schedule  56: exited:1            64832 steps    run c1858c310df7dedd
...
schedule 129: exited:1            84056 steps    run e4929e31bae925d1
...
schedule 160: exited:1            43854 steps    run a921fb7765f2eda4
...
4 of 256 other schedules ended differently

schedule 46 ends differently from schedule 0; finding the step that decides it
schedule 46 limited to steps 707..62241 still ends differently
step 62240 decides it: a request to switch threads there makes the run fail

passing: run 0a9e6580e6d7d4ec, schedule 46 over steps 707..62240
failing: run 4e464182f5fe3502, schedule 46 over steps 707..62241
the two are the same run until step 62240

where /nix/store/10dxp0qxqxxsyiljrh2kp0xqhz6arhcx-bash-5.3p15/bin/bash -x -e -u -o pipefail gc-closure.sh first behaves differently:
  both          63685   359/359   fork() = 478
  both          63689   478/478   fork() = 479
  both          63692   478/478   fork() = 480
  failing       63741   479/479   SIGPIPE code=0 addr=0x0
  failing       63742   479/479   exit_group(bash) killed:SIGPIPE
  failing       63745   478/478   SIGCHLD code=1 addr=0x0
  failing       63746   478/478   exit_group(bash) exited:141
  passing       63714   479/479   exit_group(bash) exited:0
  passing       63731   478/478   SIGCHLD code=1 addr=0x0
  passing       63732   478/478   exit_group(bash) exited:0
  passing       63747   359/359   SIGCHLD code=1 addr=0x0

open both in the desktop app: rewind open 4e464182f5fe3502 63741 --compare 0a9e6580e6d7d4ec
```

4 of the 257 schedules fail, 46, 56, 129 and 160; the other 253 pass, the unperturbed one among them.

```console
$ rewind check --run 4e464182 --schedule-from 63689 --schedules 1024 --all --no-narrow
schedule   0: exited:1            63930 steps    run 4e464182f5fe3502
schedule   1: exited:0            93097 steps  a50a5ab6d992  run 5c8afa5af83f9443
schedule   2: exited:0            93207 steps  a50a5ab6d992  run d85143d7177db2ee
...
schedule   8: exited:1            63941 steps    run a44f0131bcef88f0
...
schedule 231: exited:1            63951 steps    run fb546a01a50b766d
...
schedule 286: exited:1            63962 steps    run 083c3373afc1b2b3
...
schedule 677: exited:1            83194 steps    run 0a2e472c621c3d84
...
schedule 1024: exited:1            63941 steps    run e85cc174a3bc31e0
run 4e464182f5fe3502 failed; 1019 of 1024 other schedules ended differently
```

Perturbing only from step 63689, where the pipeline forks `printf`,
moves 1019 of 1024 schedules off the failing order. Schedule
8 fails the same way: `head` exits between `printf`'s two
writes, and `printf`, process 479, dies of SIGPIPE.

```console
$ rewind check --epoch 1794182400 --all --schedules 1024 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-gc-closure'
rewind: packing 217 store paths for nix-functional-gc-closure-2.35.2
...
schedule 738: exited:1            82726 steps    run 3e6e3b2ecf98fe38
...
schedule 990: exited:1            63679 steps    run 6497bd0e8aef7671
...
2 of 1024 other schedules ended differently
...
```

Nix 2.35.2 from nixpkgs has the same line, and 2 of its
1025 runs fail, all with SIGPIPE.

On the host it fails only when the writer is made the low-priority task on its
CPU:

| What ran on the host                                       | Failed       |
| ---------------------------------------------------------- | ------------ |
| `gc-closure` from Nix master, 200 times in one build       | 0 of 200     |
| line 15 in a loop, 16 CPUs                                 | 0 of 5000    |
| line 15 in a loop, pinned to one CPU                       | 0 of 5000    |
| the same, with a busy loop sharing that CPU                | 0 of 20000   |
| the same, with the `printf` subshell reniced to 19, pinned | 1802 of 2000 |
| the same, reniced, not pinned                              | 1 of 2000    |

## The fix

Give `head` its input without a pipe, so there is no writer to kill:

```diff
-    input2_out=$(printf "%s" "$input2" | head -n1)
+    input2_out=$(head -n1 <<< "$input2")
```

Line 16 needs no change: `tail` reads to the end. With the fix, all 65
schedules pass:

```console
$ rewind check --epoch 1794182400 --all 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-git-gc-closure-fixed'
schedule   0: exited:0            79624 steps  a50a5ab6d992  run ddf3a8a6af39e3b8
schedule   1: exited:0            94164 steps  a50a5ab6d992  run f59e16a9d945b5b3
...
0 of 64 other schedules ended differently
same result under all 65 schedules
```

## The recording

Both files are in the
[case-studies release](https://github.com/fzakaria/rewindvm/releases/tag/case-studies):

- [nix-gc-closure-sigpipe.rwd](https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-gc-closure-sigpipe.rwd)
  (320.1 KB), the trace, for `rewind events`, `rewind log` and the app; the
  [viewer](https://rewindvm.dev/viewer/?url=examples/nix-gc-closure.rwd) opens it in a browser.
- [nix-gc-closure-sigpipe-replayable.rwd](https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-gc-closure-sigpipe-replayable.rwd)
  (605.9 MB), with the kernel, input image and keyframes, for `rewind replay`
  and `rewind shell` on an AMD Zen 2 or later.

```console
$ rewind import https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-gc-closure-sigpipe-replayable.rwd
$ rewind replay 4e464182
$ rewind shell 4e464182 <step>
$ rewind-app https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-gc-closure-sigpipe.rwd
```

The run ids above come from the derivations in the
[example flake](../../examples/case-studies/flake.nix), on nixpkgs
[b4fd65b1](https://github.com/NixOS/nixpkgs/commit/b4fd65b198c599cbe814fcb9f42d25d021595ec9),
at the epoch the commands pass. Any change to a derivation gives a different
set of runs.
