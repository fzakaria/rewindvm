# Tutorial: a flaky Nix build

This tutorial takes a derivation whose tests fail now and then, has Rewind VM
find a failing run, looks at the crash, and checks the fix across 64 thread
interleavings.

The derivation is `mylib`, a small C thread pool in
[examples/mylib](https://github.com/fzakaria/rewindvm/tree/main/examples/mylib).
Its `pool_shutdown` frees the job queue before joining the workers, so a
worker still finishing a job can write through a freed, nulled pointer.

Every transcript below is real output from `rewind` on a 16 core AMD laptop.

## Install

You need x86_64 Linux with KVM and Nix with flakes enabled.

```console
$ nix profile install github:fzakaria/rewindvm
$ ls -l /dev/kvm
crw-rw-rw- 1 root kvm 10, 232 Oct  1 20:16 /dev/kvm
```

The build comes from `rewindvm.cachix.org`; say yes when Nix asks to trust
it. The desktop app is `github:fzakaria/rewindvm#app`. On NixOS, use the
module instead:

```nix
inputs.rewind.url = "github:fzakaria/rewindvm";

# with inputs.rewind.nixosModules.default imported
programs.rewind.enable = true;
programs.rewind.app.enable = true;
# AMD only: make the branch counter exact at every boot
programs.rewind.amdBranchCounterWorkaround = true;
```

If `/dev/kvm` is not yours to use, add yourself to the `kvm` group. On AMD,
run `sudo rewind pmu enable` once after each boot; [Counter time](pmu.md)
says why.

## The flaky build

On the host the build usually passes. Rebuilt 45 times, it failed twice:

```console
$ nix build --rebuild -L github:fzakaria/rewindvm#mylib
...
mylib> running tests/test_pool_shutdown
...
mylib> job 16 done: 5986
mylib> worker picked job 18
mylib> job 17 done: 43360
mylib> /nix/store/...-bash-5.3p15/bin/bash: line 1:   133 Segmentation fault         (core dumped) ./$t
mylib> make: *** [Makefile:18: check] Error 1
error: Cannot build '/nix/store/hvp2d0h9l97d19d3xp5k3vf6xwhg4axr-mylib-0.3.0.drv'.
```

Run it again and it usually passes, leaving nothing to look at.

## Build it in Rewind VM

`rewind nix` builds a derivation as the Nix sandbox would, inside a
deterministic virtual machine:

```console
$ rewind nix --epoch 1790985600 github:fzakaria/rewindvm#mylib
rewind: packing 62 store paths for mylib-0.3.0
...
rewind: run a6166188b6904790 exited:0 after 6032 steps, 0.215s virtual, 0.679s wall (poweroff)
/nix/store/f6a9gy362szw6nxx3ikrklr8glr6rdln-mylib-0.3.0 a9d703ba89774f3d  matches your store, rewindvm.cachix.org
```

It passes, in the same 6032 steps every time. A step is a point
where the VM stops and hands control to Rewind, such as a system call that
reports a file or a process; steps number a run's events and are where you
look inside it. `--epoch` fixes the
VM's clock at boot, one of the run's inputs, so your runs are the ones shown
here. The last line says the output matches the copy in your store.

## Find a failing interleaving

`rewind check` builds it again under perturbed schedules, which reschedule
and stall the VM's threads at different points, and stops at the first batch
in which a build ends differently:

```console
$ rewind check --epoch 1790985600 github:fzakaria/rewindvm#mylib
schedule   0: exited:0             6032 steps  a9d703ba8977  run a6166188b6904790
schedule   1: exited:0             7621 steps  a9d703ba8977  run c274513d278730fd
schedule   2: exited:0             7540 steps  a9d703ba8977  run 7685cfc246714791
schedule   3: exited:0             7848 steps  a9d703ba8977  run 71fa2ba100d0a5cf
schedule   4: exited:0             7878 steps  a9d703ba8977  run 7ce2fad4b5b87cfe
schedule   5: exited:0             7610 steps  a9d703ba8977  run 8a88d0f7a9163dcb
schedule   6: exited:0             7664 steps  a9d703ba8977  run a572d3a70cd00112
schedule   7: exited:0             7650 steps  a9d703ba8977  run 94b3f3f1d76dc792
schedule   8: exited:0             7624 steps  a9d703ba8977  run 0e044a5e7dd574e5
schedule   9: exited:0             7604 steps  a9d703ba8977  run 1434b29223cc9340
schedule  10: exited:0             7537 steps  a9d703ba8977  run 0d4cc4ed3d6d0d8a
schedule  11: exited:0             7614 steps  a9d703ba8977  run c810801818277912
schedule  12: exited:0             7676 steps  a9d703ba8977  run e20024c8b7914da2
schedule  13: exited:0             7624 steps  a9d703ba8977  run 9de27a3bd106a05e
schedule  14: exited:0             7711 steps  a9d703ba8977  run 2f3c12778f88cebf
schedule  15: exited:0             7712 steps  a9d703ba8977  run 8c809aa19ad2b6df
schedule  16: exited:0             7779 steps  a9d703ba8977  run f35bbb91b1730b90
schedule  17: exited:2             6061 steps    run a1310ac910a5667e
schedule  18: exited:0             7498 steps  a9d703ba8977  run 524b84320f6b3c30
schedule  19: exited:2             5885 steps    run e3c843f6b285e273
schedule  20: exited:0             7784 steps  a9d703ba8977  run b4bfd2032efebba0
schedule  21: exited:0             7776 steps  a9d703ba8977  run d86ce4cce01375bb
schedule  22: exited:0             7580 steps  a9d703ba8977  run 4fd752c4a7e33bf3
schedule  23: exited:2             6172 steps    run fb8e35f653d5406a
schedule  24: exited:0             7773 steps  a9d703ba8977  run 9f675979cfee955e
schedule  25: exited:0             7540 steps  a9d703ba8977  run 7862be61dece292c
schedule  26: exited:2             5864 steps    run 8a0087679adb1b28
schedule  27: exited:0             7698 steps  a9d703ba8977  run 096ff61158e0427b
schedule  28: exited:2             5631 steps    run 0859e268382d2cd3
schedule  29: exited:2             6068 steps    run 1f44d92be87268f9
schedule  30: exited:0             7612 steps  a9d703ba8977  run ec5dc20cef3e33a3
schedule  31: exited:0             7877 steps  a9d703ba8977  run a3193b9fac2b5f5a
schedule  32: exited:2             6188 steps    run 284e9dce3de2680b

schedule 17 ends differently from schedule 0; finding the step that decides it
schedule 17 limited to steps 3475..4532 still ends differently
step 4531 decides it: a request to switch threads there makes the run fail

passing: run 54096e23801f931e, schedule 17 over steps 3475..4531
failing: run 3e0ec5cb8d173da5, schedule 17 over steps 3475..4532
the two are the same run until step 4531

where ./tests/test_pool_shutdown first behaves differently:
  both           4517   166/168   write(1, "worker picked job 16\n")
  both           4530   166/168   write(1, "job 16 done: 5986\n")
  both           4531   166/168   write(1, "worker picked job 17\n")
  failing        4540   166/167   write(1, "job 15 done: 42559\n")
  failing        4543   166/167   SIGSEGV code=1 addr=0x108
  failing        4550   166/167   thread exit(test_pool_shutd) killed:SIGSEGV
  failing        4554   166/166   thread exit(test_pool_shutd) killed:SIGSEGV
  passing        4539   166/167   thread exit(test_pool_shutd) exited:0
  passing        4551   166/168   thread exit(test_pool_shutd) exited:0
  passing        4554   166/166   write(1, "round 0: ok\n")
  passing        4557   166/166   clone(CLONE_THREAD) = 169

open both in the desktop app: rewind open 3e0ec5cb8d173da5 4540 --compare 54096e23801f931e
```

Schedules 17, 19, 23, 26, 28, 29 and 32 fail. `check` narrows schedule 17's failure to one step, 4531. The passing run perturbs the same steps less that one, so the two
runs are the same until 4531, and only the failing one gets
a request to switch threads there. The search took 14 seconds.

The last block shows where the test's own events then differ. At the
deciding step thread 168 prints the job it picked, 17. In
the failing run the CPU then goes to thread 167, which has run
job 15 and checks whether the pool is stopping, outside the lock.
It is not yet, so the thread goes on to report and count the job. Meanwhile
the test sees half the jobs done and shuts the pool down. The thread reports
job 15 at step 4540, and its next event is its SIGSEGV
at step 4543, when it counts the job through the queue the shutdown
freed. In the passing run the test shuts the pool down first, and thread
167 sees it stopping and exits at step 4539 without
counting its job.

`--all` tries every schedule, which measures how flaky a build is:

```console
$ rewind check --all --epoch 1790985600 github:fzakaria/rewindvm#mylib | grep 'ended differently'
19 of 64 other schedules ended differently
```

## Look at the failure

The failing run keeps every event with its step:

```console
$ rewind log 3e0ec5cb --steps | tail -4
      4531   166  worker picked job 17
      4540   166  job 15 done: 42559
      4561   162  /nix/store/...-bash-5.3p15/bin/bash: line 1:   166 Segmentation fault         ./$t
      4565   161  make: *** [Makefile:18: check] Error 1

$ rewind events 3e0ec5cb --from 4540 --to 4545
      4540   166/167   write(1, "job 15 done: 42559\n")
      4541     0/0     console "[    0.199032] test_pool_shutd[167]: segfault at 108 ip 000056419dcc2437 sp 00007fe55fecce10 error 6 in test_pool_shutdown[1437,56419dcc2000+1000] likely on CPU 0 (core 0, socket 0)"
      4542     0/0     console "[    0.199037] Code: fa 48 8d 35 2a 0c 00 00 bf 02 00 00 00 b8 00 00 00 00 e8 ac fc ff ff 48 8b 05 b5 2b 00 00 48 8b 38 e8 8d fc ff ff 49 8b 46 58 <83> 80 08 01 00 00 01 e9 b5 fe ff ff 55 48 89 e5 41 54 53 be 78 00"
      4543   166/167   SIGSEGV code=1 addr=0x108
```

The kernel's report marks the faulting instruction, `<83> 80 08 01 00 00 01`:
`addl $1, 0x108(%rax)`, which is `p->queue->completed++` with `p->queue`
null. The processes alive at the crash:

```console
$ rewind ps 3e0ec5cb 4543
     1 /init
    34   bash -e /nix/store/...-source-stdenv.sh /nix/store/...-default-builder.sh
   161     make SHELL=/nix/store/...-bash-5.3p15/bin/bash PREFIX=$(out) VERBOSE=y check
   162       /nix/store/...-bash-5.3p15/bin/bash -c for t in tests/test_pool_basic tests/test_pool_shutdown; do echo "running $t"; ./$t || exit 1; done
   166         ./tests/test_pool_shutdown
   167           (thread)
   168           (thread)
```

## Look inside the VM

`rewind cat`, `rewind shell` and `rewind gdb` work on a throwaway fork of the
run at a step. At the SIGSEGV, step 4543:

```console
$ rewind cat 3e0ec5cb 4543 src/pool.c --pid 166 | sed -n '/^void pool_shutdown/,/^}/p'
void pool_shutdown(struct pool *p)
{
	pthread_mutex_lock(&p->lock);
	p->stopping = 1;
	pthread_cond_broadcast(&p->ready);
	pthread_mutex_unlock(&p->lock);

	/* The bug: the queue goes before the workers are joined. */
	free(p->queue);
	p->queue = NULL;

	for (int i = 0; i < POOL_WORKERS; i++)
		pthread_join(p->workers[i], NULL);
	pthread_cond_destroy(&p->ready);
	pthread_mutex_destroy(&p->lock);
	free(p);
}

$ printf 'pwd; ls; exit\n' | rewind shell 3e0ec5cb 4543 --pid 166
rewind: a shell at step 4543 of 3e0ec5cb8d173da5; exit it to leave
[rewind] /build/mylib # pwd; ls; exit
/build/mylib
Containerfile  Makefile  libmylib.a  src  tests
```

`rewind gdb` loads the symbols of the VM's kernel and of the process running
at the step. From step 4540, thread 167's last write,
continue to the line that faulted:

```console
$ rewind gdb 3e0ec5cb 4540 -- -batch -ex 'break src/pool.c:77 if p->queue == 0' -ex continue -ex 'bt 3' -ex 'p p->queue' -ex list
rewind: step 4540 ran in process 166; loading symbols for 4 of its files
rewind: fetched 3 source files from the VM
rewind: gdb at step 4540 of 3e0ec5cb8d173da5
Downloading 10.70 K separate debug info for /nix/store/h4wfwic161kxrr74jlzla5lsm28hgary-glibc-2.44-25/lib/libpthread.so.0...
Downloading 4.35 M separate debug info for /nix/store/h4wfwic161kxrr74jlzla5lsm28hgary-glibc-2.44-25/lib/libc.so.6...
Downloading 658.16 K separate debug info for /nix/store/h4wfwic161kxrr74jlzla5lsm28hgary-glibc-2.44-25/lib/ld-linux-x86-64.so.2...
Downloading 3.12 K source file /build/linux-7.2.8/./arch/x86/include/asm/irqflags.h...
arch_local_irq_restore (flags=518) at ./arch/x86/include/asm/irqflags.h:146
146		return !(flags & X86_EFLAGS_IF);
[Switching to thread 3 (Thread 1.167)]
Downloading 1.79 K source file /build/glibc-2.44/nptl/../sysdeps/unix/sysv/linux/x86_64/syscall_cancel.S...
#0  __syscall_cancel_arch () at ../sysdeps/unix/sysv/linux/x86_64/syscall_cancel.S:56
56		ret
Breakpoint 1 at 0x56419dcc2433: file src/pool.c, line 77.

Thread 3 hit Breakpoint 1, worker (arg=0x5641c70ff010) at src/pool.c:77
77				p->queue->completed++;
#0  worker (arg=0x5641c70ff010) at src/pool.c:77
#1  0x00007fe55ff707d1 in start_thread (arg=<optimized out>) at pthread_create.c:454
#2  0x00007fe55fffcb1c in __GI___clone3 () at ../sysdeps/unix/sysv/linux/x86_64/clone3.S:78
$1 = (struct queue *) 0x0
72			 * the bug. */
73			long result = run_job(job);
74			if (!p->stopping) {
75				printf("job %d done: %ld\n", job, result & 0xffff);
76				fflush(stdout);
77				p->queue->completed++;
78			}
79		}
80	}
81
[Inferior 1 (process 1) detached]
```

The breakpoint is one of the CPU's debug registers, so the fork runs unchanged
until line 77 with `p->queue` null. Without `--`, gdb stays open for you to
type into.

## Replay it

```console
$ rewind replay 3e0ec5cb
identical to the recording: 1611 events, 1163 context switches and 1476 read and write records over 4590 steps, and the whole machine at its 4 keyframes

$ rewind replay 3e0ec5cb --from 3475
identical to the recording from the keyframe at step 256 to the end, and the whole machine at its 3 keyframes (0.46s)
```

`--from` starts at the nearest keyframe before the step. A keyframe is a copy
of the VM's whole state, registers and memory, that recording saves every so
many steps, so a replay can start there instead of at boot. A run replays on any
machine with the same CPU vendor that has the features of the run's CPU model.

## Fork it

A fork is its parent up to a step, then another schedule:

```console
$ rewind fork a6166188 3475 --schedule 1 --quiet
rewind: run a3c9c3c3128cfe86 exited:0 after 6975 steps, 0.229s virtual, 0.160s wall (poweroff)
rewind: the fork first differs from its parent at step 3494
rewind: open it beside its parent in the desktop app: rewind open a3c9c3c3128cfe86 3494 --compare a6166188b6904790

$ rewind fork a6166188 3475 --schedule 2 --quiet
rewind: run 51b051856b4c59e9 exited:2 after 4802 steps, 0.199s virtual, 0.109s wall (poweroff)
rewind: the fork first differs from its parent at step 3494
rewind: open it beside its parent in the desktop app: rewind open 51b051856b4c59e9 3494 --compare a6166188b6904790

$ rewind fork a6166188 3475 --schedule 3 --quiet
rewind: run 2699beeec35f5cd0 exited:0 after 6966 steps, 0.227s virtual, 0.165s wall (poweroff)
rewind: the fork first differs from its parent at step 3500
rewind: open it beside its parent in the desktop app: rewind open 2699beeec35f5cd0 3500 --compare a6166188b6904790

$ rewind fork a6166188 3475 --schedule 4 --quiet
rewind: run d7ad6ec6754c8197 exited:0 after 6802 steps, 0.224s virtual, 0.153s wall (poweroff)
rewind: the fork first differs from its parent at step 3511
rewind: open it beside its parent in the desktop app: rewind open d7ad6ec6754c8197 3511 --compare a6166188b6904790
```

From step 3475 of the schedule 0 build, schedule 2 crashes and schedules 1, 3 and 4 pass. Of schedules
1 to 32 from that step, 6 crash. `check --run` asks many
schedules at once; the
[advanced tutorial](tutorial-advanced.md#count-the-schedules-that-fail-from-a-step)
shows it.

## Scrub it in the app

The desktop app shows a run on a timeline: drag the playhead to any step for
the output, processes, files and event there, jump to the failure or to where
the run left the passing one, and fork from the playhead. Opened on `check`'s
two runs, a dashed blue mark on the timeline is step 4531, where only
the failing run gets a request to switch threads.

```console
$ rewind-app ~/.local/share/rewind/runs/3e0ec5cb8d173da5 --compare ~/.local/share/rewind/runs/54096e23801f931e
```

Press f to jump to the failure at step 4543, then s to open the
source panel. After a few seconds it shows `worker` at `src/pool.c:77`, with
`p->queue->completed++;` marked: the line that read the queue after
`pool_shutdown` had set it to NULL. The t key shows which thread held the CPU
around where the two runs part.

## Fix it and check the fix

Clone the repository to edit the flake's `mylib`:

```console
$ git clone https://github.com/fzakaria/rewindvm
$ cd rewindvm
```

In `examples/mylib/src/pool.c`, count the job under the lock, and free the
queue after the workers are joined:

```diff
@@ -71,11 +71,13 @@
 		 * stopping. The check and the count are not under the lock:
 		 * the bug. */
 		long result = run_job(job);
+		pthread_mutex_lock(&p->lock);
 		if (!p->stopping) {
 			printf("job %d done: %ld\n", job, result & 0xffff);
 			fflush(stdout);
 			p->queue->completed++;
 		}
+		pthread_mutex_unlock(&p->lock);
 	}
 }

@@ -120,12 +122,10 @@
 	pthread_cond_broadcast(&p->ready);
 	pthread_mutex_unlock(&p->lock);

-	/* The bug: the queue goes before the workers are joined. */
-	free(p->queue);
-	p->queue = NULL;
-
 	for (int i = 0; i < POOL_WORKERS; i++)
 		pthread_join(p->workers[i], NULL);
+	free(p->queue);
+	p->queue = NULL;
 	pthread_cond_destroy(&p->ready);
 	pthread_mutex_destroy(&p->lock);
 	free(p);
```

```console
$ rewind check --all --epoch 1790985600 .#mylib
...
0 of 64 other schedules ended differently
same result under all 65 schedules
```

Before the fix, 19 of the same 64 schedules crashed.

## Limits

The VM has one vCPU, so threads interleave but never run at the same instant:
a race between plain loads and stores with no system call between them is out
of reach, while races across a system call, a lock or a sleep, like this one,
are in reach. [Design](design.md#limits) has the full list.

## What to read next

- [The container tutorial](tutorial-container.md): the same bug from a Docker
  image, with no Nix.
- [The advanced tutorial](tutorial-advanced.md): threads, watchpoints, the
  kernel's side of a crash, sharing a run and more.
- [Counter time](pmu.md): how the VM's clock follows its work.
