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
$ rewind check --epoch 1793664000 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-git-gc-closure'
rewind: packing 217 store paths for nix-functional-gc-closure-2.36pre20260912_203f85b2
...
schedule  38: exited:1            64395 steps    run 10541c83a7215120
...

schedule 38 ends differently from schedule 0; finding the step that decides it
schedule 38 limited to steps 1560..64391 still ends differently
step 64390 decides it: a request to switch threads there makes the run fail

passing: run 98515113b420f6be, schedule 38 over steps 1560..64390
failing: run 8c158ae8607c232f, schedule 38 over steps 1560..64391
the two are the same run until step 64390

where /nix/store/10dxp0qxqxxsyiljrh2kp0xqhz6arhcx-bash-5.3p15/bin/bash -x -e -u -o pipefail gc-closure.sh first behaves differently:
  both          81609   359/359   fork() = 535
  both          81613   535/535   fork() = 536
  both          81616   535/535   fork() = 537
  failing       81672   536/536   SIGPIPE code=0 addr=0x0
  failing       81673   536/536   exit_group(bash) killed:SIGPIPE
  failing       81676   535/535   SIGCHLD code=1 addr=0x0
  failing       81677   535/535   exit_group(bash) exited:141
  passing       81724   536/536   exit_group(bash) exited:0
  passing       81761   535/535   SIGCHLD code=1 addr=0x0
  passing       81762   535/535   exit_group(bash) exited:0
  passing       81764   359/359   SIGCHLD code=1 addr=0x0

open both in the desktop app: rewind open 8c158ae8607c232f 81672 --compare 98515113b420f6be
```

Schedule 38 fails, and `check` narrows its perturbations to the one
step that decides it, 64390. The failing run's log has the test's last
lines:

```console
$ rewind log 8c158ae8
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
1/1 main - nix-functional-tests:gc-closure FAIL             1.01s   (exit status 141 or signal 13 SIGPIPE)
...
```

```console
$ rewind replay 8c158ae8
identical to the recording: 10721 events, 10397 context switches and 20155 read and write records over 81849 steps, and the whole machine at its 12 keyframes
```

`input2_out` got the right value, and the test still died of signal 13.

## What died

The events around the failure, and the processes just before it:

```console
$ rewind events 8c158ae8 --from 81597 --to 81697
     81609   359/359   fork() = 535
     81613   535/535   fork() = 536
     81616   535/535   fork() = 537
     81650   537/537   execve("/nix/store/2gfxiwls9hbgwdwcy43mprchwsq36mg6-coreutils-9.11/bin/head", ["head", "-n1"])
     81665   537/537   exit_group(head) exited:0
     81672   536/536   SIGPIPE code=0 addr=0x0
     81673   536/536   exit_group(bash) killed:SIGPIPE
     81676   535/535   SIGCHLD code=1 addr=0x0
     81677   535/535   exit_group(bash) exited:141
     81681   359/359   SIGCHLD code=1 addr=0x0
     81695   359/359   exit_group(bash) exited:141

$ rewind ps 8c158ae8 81656
     1 /init
    34   bash -e /nix/store/l622p70vy8k5sh7y5wizi5f2mic6ynpg-source-stdenv.sh /nix/store/shkw4qm9qcw5sc5n1k5jznc83ny02r39-default-builder.sh
   358     /nix/store/lb41b0anx1f98y9y5s9mdv97gjgsq740-python3-3.14.7/bin/python3.14 /nix/store/r72868g8znkk4m8pmwsn3cf8v3h84mr0-meson-1.12.1/bin/meson test --no-rebuild --print-errorlogs gc-closure
   359       /nix/store/10dxp0qxqxxsyiljrh2kp0xqhz6arhcx-bash-5.3p15/bin/bash -x -e -u -o pipefail gc-closure.sh
   535         /nix/store/10dxp0qxqxxsyiljrh2kp0xqhz6arhcx-bash-5.3p15/bin/bash -x -e -u -o pipefail gc-closure.sh (fork)
   536           /nix/store/10dxp0qxqxxsyiljrh2kp0xqhz6arhcx-bash-5.3p15/bin/bash -x -e -u -o pipefail gc-closure.sh (fork)
   537           head -n1
```

535 is the command substitution, 536 runs `printf` and 537
runs `head`. `head` exits 0, then 536 dies of SIGPIPE and the test
exits 141.

## Count the writes

`rewind cat` reads a file in a fork of the run at any step. `/proc/<pid>/io`
counts each process's writes:

```console
$ for step in 81661 81664 81672; do echo "step $step"; rewind cat 8c158ae8 $step /proc/536/io | grep -E '^(wchar|syscw)' | sed 's/^/  536 /'; rewind cat 8c158ae8 $step /proc/537/io | grep -E '^(wchar|syscw)' | sed 's/^/  537 /'; done
step 81661
  536 wchar: 224
  536 syscw: 1
  537 wchar: 30
  537 syscw: 1
step 81664
  536 wchar: 316
  536 syscw: 2
  537 wchar: 30
  537 syscw: 1
step 81672
  536 wchar: 316
  536 syscw: 3
rewind: /proc/537/io: no such file at this step
```

The first write of each is its `bash -x` trace line. At 81661 both
have made theirs, and `printf` has written no store path yet. By
81664 `printf` has written the first store path. In the
next step, 81665, `head` echoes that store path, the
92 bytes `input2_out` holds with its newline, and exits, so no
step shows its count after the echo. At 81672 `printf`'s third write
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
$ rewind threads 8c158ae8 --from 81650 --to 81677
     81650      81661       537/537  head
     81662      81662       536/536  bash
     81663      81663     kernel 11  ksoftirqd/0
     81664      81665       537/537  head
     81666      81666     kernel 11  ksoftirqd/0
     81667      81668       359/359  bash
     81669      81669       535/535  bash
     81670      81670     kernel 11  ksoftirqd/0
     81671      81673       536/536  bash
     81674      81674     kernel 11  ksoftirqd/0
     81675      81677       535/535  bash
```

`head` blocks in `read` by 81661. `printf` writes the first store
path at 81662, which wakes `head`. `head` runs at 81664 and exits,
and `printf` only gets the CPU back at 81671; its next write, at
81672, raises the SIGPIPE.

## How often it fails

```console
$ rewind check --epoch 1793664000 --all --schedules 256 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-git-gc-closure'
schedule   0: exited:0            79650 steps  a50a5ab6d992  run d2b1b04250dea053
schedule   1: exited:0            94537 steps  a50a5ab6d992  run a900750e4fcc9464
...
schedule  38: exited:1            64395 steps    run 10541c83a7215120
...
schedule 100: exited:1            64985 steps    run 9cc44e09ef787f28
...
schedule 144: exited:1            44022 steps    run c2a127db762da6b1
...
3 of 256 other schedules ended differently

schedule 38 ends differently from schedule 0; finding the step that decides it
schedule 38 limited to steps 1560..64391 still ends differently
step 64390 decides it: a request to switch threads there makes the run fail

passing: run 98515113b420f6be, schedule 38 over steps 1560..64390
failing: run 8c158ae8607c232f, schedule 38 over steps 1560..64391
the two are the same run until step 64390

where /nix/store/10dxp0qxqxxsyiljrh2kp0xqhz6arhcx-bash-5.3p15/bin/bash -x -e -u -o pipefail gc-closure.sh first behaves differently:
  both          81609   359/359   fork() = 535
  both          81613   535/535   fork() = 536
  both          81616   535/535   fork() = 537
  failing       81672   536/536   SIGPIPE code=0 addr=0x0
  failing       81673   536/536   exit_group(bash) killed:SIGPIPE
  failing       81676   535/535   SIGCHLD code=1 addr=0x0
  failing       81677   535/535   exit_group(bash) exited:141
  passing       81724   536/536   exit_group(bash) exited:0
  passing       81761   535/535   SIGCHLD code=1 addr=0x0
  passing       81762   535/535   exit_group(bash) exited:0
  passing       81764   359/359   SIGCHLD code=1 addr=0x0

open both in the desktop app: rewind open 8c158ae8607c232f 81672 --compare 98515113b420f6be
```

3 of the 257 schedules fail, 38, 100 and 144; the other 254 pass, the unperturbed one among them.

```console
$ rewind check --run 8c158ae8 --schedule-from 81613 --schedules 1024 --all --no-narrow
schedule   0: exited:1            81849 steps    run 8c158ae8607c232f
schedule   1: exited:0            91911 steps  a50a5ab6d992  run abbbb421ad9ec635
schedule   2: exited:0            91809 steps  a50a5ab6d992  run fb63e16b220f9ab8
...
schedule 263: exited:1            81878 steps    run 9deccc97cb3c3b4b
...
schedule 408: exited:1            81860 steps    run 4b5d74831393de73
...
schedule 538: exited:1            81906 steps    run 90c7ed9b886b262f
...
schedule 809: exited:1            81865 steps    run c899d7746a88b820
...
schedule 912: exited:1            81854 steps    run 605bed335540ad29
...
schedule 963: exited:1            81876 steps    run 484fba3ef399afcd
...
schedule 1024: exited:0            91845 steps  a50a5ab6d992  run 8355257f0d730c68
run 8c158ae8607c232f failed; 1018 of 1024 other schedules ended differently
```

Perturbing only from step 81613, where the pipeline forks `printf`,
moves 1018 of 1024 schedules off the failing order. Schedule
263 fails the same way: `head` exits between `printf`'s two
writes, and `printf`, process 536, dies of SIGPIPE.

```console
$ rewind check --epoch 1793664000 --all --schedules 1024 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-gc-closure'
rewind: packing 217 store paths for nix-functional-gc-closure-2.35.2
...
schedule  55: exited:1            82600 steps    run 92e3a8b9c2476eb4
...
schedule 193: exited:1            42591 steps    run 7eb6133262ff644e
...
schedule 401: exited:1            82210 steps    run fa908f758a83deb3
...
schedule 781: exited:1            63183 steps    run 9a1ddd78a5b944bb
...
schedule 921: exited:1            43075 steps    run 2d5949953482ab79
...
5 of 1024 other schedules ended differently
...
```

Nix 2.35.2 from nixpkgs has the same line, and 5 of its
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
$ rewind check --epoch 1793664000 --all 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-git-gc-closure-fixed'
schedule   0: exited:0            79608 steps  a50a5ab6d992  run d03a5f42e9ce7a31
schedule   1: exited:0            94102 steps  a50a5ab6d992  run 103ff1af4ad550e8
...
0 of 64 other schedules ended differently
same result under all 65 schedules
```

## The recording

Both files are in the
[case-studies release](https://github.com/fzakaria/rewindvm/releases/tag/case-studies):

- [nix-gc-closure-sigpipe.rwd](https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-gc-closure-sigpipe.rwd)
  (330.7 KB), the trace, for `rewind events`, `rewind log` and the app; the
  [viewer](https://rewindvm.dev/viewer/?url=examples/nix-gc-closure.rwd) opens it in a browser.
- [nix-gc-closure-sigpipe-replayable.rwd](https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-gc-closure-sigpipe-replayable.rwd)
  (612.2 MB), with the kernel, input image and keyframes, for `rewind replay`
  and `rewind shell` on an AMD Zen 2 or later.

```console
$ rewind import https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-gc-closure-sigpipe-replayable.rwd
$ rewind replay 8c158ae8
$ rewind shell 8c158ae8 <step>
$ rewind-app https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-gc-closure-sigpipe.rwd
```

The run ids above come from the derivations in the
[example flake](../../examples/case-studies/flake.nix), on nixpkgs
[b4fd65b1](https://github.com/NixOS/nixpkgs/commit/b4fd65b198c599cbe814fcb9f42d25d021595ec9),
at the epoch the commands pass. Any change to a derivation gives a different
set of runs.
