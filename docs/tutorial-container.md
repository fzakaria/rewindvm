# Tutorial: a flaky test in a container

This tutorial takes a container image whose tests fail now and then, has
Rewind VM find a failing run, looks at the crash, and checks the fix across 64
thread interleavings. It needs no Nix.

The image is built from `mylib`, a small C thread pool in
[examples/mylib](https://github.com/fzakaria/rewindvm/tree/main/examples/mylib),
with the Containerfile next to its source. Its `pool_shutdown` frees the job
queue before joining the workers, so a worker still finishing a job can write
through a freed, nulled pointer.

Every transcript below is real output from `rewind` on a 16 core AMD laptop.

## Install

You need x86_64 Linux with KVM, Docker or Podman, and gdb.

```console
$ curl -fsSL https://rewindvm.dev/install | REWIND_WITH_DEBUG=1 sh
$ ls -l /dev/kvm
crw-rw-rw- 1 root kvm 10, 232 Oct  1 20:17 /dev/kvm
```

The script unpacks the latest
[release](https://github.com/fzakaria/rewindvm/releases) under
`~/.local/share/rewind`, links `rewind` and `rewind-app` into `~/.local/bin`,
and with `REWIND_WITH_DEBUG=1` adds the VM kernel's debug symbols for `rewind
gdb`. The command is static and brings the VM's kernel, so the host needs
nothing else. If `/dev/kvm` is not yours to use, add yourself to the `kvm`
group. On AMD, run `sudo rewind pmu enable` once after each boot;
[Counter time](pmu.md) says why.

## The flaky test

Clone the repository and build the image, which compiles mylib on Debian:

```console
$ git clone https://github.com/fzakaria/rewindvm
$ cd rewindvm/examples/mylib
$ docker build -t mylib -f Containerfile .
```

On the host, `docker run --rm mylib` runs `make check` and usually passes.
Run 60 times, it failed 3 times:

```console
$ docker run --rm mylib
running tests/test_pool_basic
...
running tests/test_pool_shutdown
...
worker picked job 17
job 16 done: 5986
Segmentation fault (core dumped)
make: *** [Makefile:18: check] Error 1
```

Run it again and it usually passes, leaving nothing to look at.

## Run it in Rewind VM

`rewind` runs a command in any root filesystem, such as the tarball `docker
export` writes, inside a deterministic virtual machine:

```console
$ docker export $(docker create mylib) -o mylib.tar
$ rewind run --root mylib.tar --cwd /src -- make check
...
round 3: ok
test_pool_shutdown: ok
rewind: run 4eaed34300224e34 exited:0 after 1786 steps, 0.019s virtual, 0.196s wall (poweroff)
```

It passes, in the same 1786 steps every time. Nothing the command
writes reaches your disk. A run's id is the hash of its inputs, so your image
makes ids other than these.

## Find a failing interleaving

`rewind check` runs it again under perturbed schedules, which reschedule and
stall the VM's threads at different points, and stops at the first batch in
which a run ends differently:

```console
$ rewind check --root mylib.tar --cwd /src -- make check
schedule   0: exited:0             1786 steps    run 4eaed34300224e34
schedule   1: exited:2             1469 steps    run 4e59d4ad15ce52e5
schedule   2: exited:0             2055 steps    run a357aad8ebf5d788
schedule   3: exited:2             1235 steps    run 7b30fc716bbe0001
schedule   4: exited:2             1577 steps    run cf12fe15a395a35e
schedule   5: exited:0             2225 steps    run ed5ae4c2aab39032
schedule   6: exited:0             1997 steps    run ae809a4edbd53399
schedule   7: exited:0             2047 steps    run 9df3bc82e12f8452
schedule   8: exited:2             2073 steps    run af94ed5479b07d76
schedule   9: exited:0             2032 steps    run f7d3eded7494777d
schedule  10: exited:0             2062 steps    run ed237f005741ba63
schedule  11: exited:2             1260 steps    run ec7564289fc3a864
schedule  12: exited:0             2003 steps    run b2b8be753c9b5333
schedule  13: exited:0             2018 steps    run bb1c2b0bde05259f
schedule  14: exited:2             1910 steps    run 16cf9cf4ce0cc247
schedule  15: exited:0             2134 steps    run 2ee1b9503d13d5aa
schedule  16: exited:0             1984 steps    run f3d18beafd8bc669

schedule 1 ends differently from schedule 0; finding the step that decides it
schedule 1 limited to steps 823..1137 still ends differently
step 1136 decides it: a request to switch threads there makes the run fail

passing: run 3d7ec15b6f22051a, schedule 1 over steps 823..1136
failing: run f071149602e5e139, schedule 1 over steps 823..1137
the two are the same run until step 1136

where ./tests/test_pool_shutdown first behaves differently:
  both           1124    39/41    write(1, "job 15 done: 42559\n")
  both           1125    39/41    write(1, "worker picked job 17\n")
  both           1136    39/40    write(1, "job 16 done: 5986\n")
  failing        1140    39/41    write(1, "job 17 done: 43360\n")
  failing        1141    39/41    write(1, "worker picked job 18\n")
  failing        1150    39/40    SIGSEGV code=1 addr=0x108
  failing        1157    39/40    thread exit(test_pool_shutd) killed:SIGSEGV
  passing        1137    39/40    write(1, "worker picked job 18\n")
  passing        1143    39/41    write(1, "job 17 done: 43360\n")
  passing        1144    39/41    write(1, "worker picked job 19\n")
  passing        1157    39/40    thread exit(test_pool_shutd) exited:0

open both in the desktop app: rewind open f071149602e5e139 1140 --compare 3d7ec15b6f22051a
```

`check` narrows schedule 1's failure to one step, 1136. The
passing run perturbs the same steps less that one, and only the failing run
gets a request to switch threads there. The last block shows where the test's own output
then differs. The search took 3 seconds. `--all` tries every
schedule:

```console
$ rewind check --all --root mylib.tar --cwd /src -- make check | grep 'ended differently'
16 of 64 other schedules ended differently
```

## Look at the failure

```console
$ rewind log f0711496 --steps | tail -4
      1140    39  job 17 done: 43360
      1141    39  worker picked job 18
      1170    35  Segmentation fault
      1176    34  make: *** [Makefile:18: check] Error 1

$ rewind events f0711496 --from 1136 --to 1152
      1136    39/40    write(1, "job 16 done: 5986\n")
      1140    39/41    write(1, "job 17 done: 43360\n")
      1141    39/41    write(1, "worker picked job 18\n")
      1148     0/0     console "[    0.013715] test_pool_shutd[40]: segfault at 108 ip 000055f03582f412 sp 00007f7e3cdb2ea0 error 6 in test_pool_shutdown[1412,55f03582f000+1000] likely on CPU 0 (core 0, socket 0)"
      1149     0/0     console "[    0.013720] Code: 5f c3 0f b7 d3 44 89 f6 48 8d 3d 48 0c 00 00 b8 00 00 00 00 e8 6f fc ff ff 48 8b 3d 90 2c 00 00 e8 c3 fc ff ff 49 8b 44 24 58 <83> 80 08 01 00 00 01 e9 c6 fe ff ff 55 53 48 83 ec 08 be 78 00 00"
      1150    39/40    SIGSEGV code=1 addr=0x108
```

The kernel's report marks the faulting instruction, `<83> 80 08 01 00 00 01`:
`addl $1, 0x108(%rax)`, which is `p->queue->completed++` with `p->queue`
null. The processes alive at the crash:

```console
$ rewind ps f0711496 1150
     1 /init
    34   make check
    35     /bin/sh -c for t in tests/test_pool_basic tests/test_pool_shutdown; do echo "running $t"; ./$t || exit 1; done
    39       ./tests/test_pool_shutdown
    40         (thread)
    41         (thread)
```

## Look inside the VM

`rewind cat`, `rewind shell` and `rewind gdb` work on a throwaway fork of the
run at a step. At the SIGSEGV, step 1150:

```console
$ rewind cat f0711496 1150 src/pool.c --pid 39 | sed -n '/^void pool_shutdown/,/^}/p'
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

$ printf 'pwd; ls; exit\n' | rewind shell f0711496 1150 --pid 39
rewind: a shell at step 1150 of f071149602e5e139; exit it to leave
[rewind] /src # pwd; ls; exit
/src
Containerfile  Makefile  libmylib.a  src  tests
```

`rewind gdb` loads the symbols of the VM's kernel and of the process running
at the step. Debian strips its libc; `DEBUGINFOD_URLS` names Debian's
debuginfod server, which has its symbols. From step 1136, thread
40's last write, continue to the line that faulted:

```console
$ DEBUGINFOD_URLS=https://debuginfod.debian.net rewind gdb f0711496 1136 -- -batch -ex 'break src/pool.c:77 if p->queue == 0' -ex continue -ex 'bt 3' -ex 'p p->queue' -ex list
rewind: step 1136 ran in process 39; loading symbols for 3 of its files
rewind: fetched 12 source files from the VM
rewind: gdb at step 1136 of f071149602e5e139
Downloading 3.97 M separate debug info for /home/fmzakari/.cache/rewind-record/home/gdb/3480874-0/newroot/usr/lib/x86_64-linux-gnu/libc.so.6...
Downloading 539.96 K separate debug info for /home/fmzakari/.cache/rewind-record/home/gdb/3480874-0/newroot/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2...
arch_local_irq_restore (flags=514) at ./arch/x86/include/asm/irqflags.h:146
146		return !(flags & X86_EFLAGS_IF);
[Switching to thread 3 (Thread 1.40)]
Download failed: Invalid argument.  Continuing without source file ./io/../sysdeps/unix/sysv/linux/write.c.
#0  __GI___libc_write (nbytes=18, buf=0x7f7e34000b70, fd=1) at ../sysdeps/unix/sysv/linux/write.c:26
⚠️ warning: 26	../sysdeps/unix/sysv/linux/write.c: No such file or directory
Breakpoint 1 at 0x55f03582f40d: file src/pool.c, line 77.

Thread 3 hit Breakpoint 1, worker (arg=0x55f03ecbb2a0) at src/pool.c:77
77				p->queue->completed++;
#0  worker (arg=0x55f03ecbb2a0) at src/pool.c:77
#1  0x00007f7e3ce401f5 in start_thread (arg=<optimized out>) at ./nptl/pthread_create.c:442
#2  0x00007f7e3cec08ec in clone3 () at ../sysdeps/unix/sysv/linux/x86_64/clone3.S:81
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

Debian's server has libc's symbols but not its sources, so libc's frames show
no source and gdb prints `Download failed: Invalid argument` for each.

Images built on Fedora, Ubuntu or Arch have debuginfod servers of their own,
listed by [elfutils](https://sourceware.org/elfutils/Debuginfod.html).

## Replay it

```console
$ rewind replay f0711496
identical to the recording: 275 events, 522 context switches and 13 read and write records over 1185 steps, and the whole machine at its 4 keyframes

$ rewind replay f0711496 --from 823
identical to the recording from the keyframe at step 256 to the end, and the whole machine at its 3 keyframes (0.12s)
```

`--from` starts at the nearest keyframe before the step. A run replays on any
machine with the same CPU vendor that has the features of the run's CPU model.

## Fork it

```console
$ rewind fork 4eaed343 823 --schedule 1 --quiet
rewind: run f60cb490fdc49c5a exited:2 after 1187 steps, 0.014s virtual, 0.055s wall (poweroff)
rewind: the fork first differs from its parent at step 838
rewind: open it beside its parent in the desktop app: rewind open f60cb490fdc49c5a 838 --compare 4eaed34300224e34

$ rewind fork 4eaed343 823 --schedule 2 --quiet
rewind: run e7953109e7676274 exited:0 after 2035 steps, 0.022s virtual, 0.062s wall (poweroff)
rewind: the fork first differs from its parent at step 836
rewind: open it beside its parent in the desktop app: rewind open e7953109e7676274 836 --compare 4eaed34300224e34

$ rewind fork 4eaed343 823 --schedule 3 --quiet
rewind: run be906743e5e25573 exited:0 after 2035 steps, 0.021s virtual, 0.063s wall (poweroff)
rewind: the fork first differs from its parent at step 838
rewind: open it beside its parent in the desktop app: rewind open be906743e5e25573 838 --compare 4eaed34300224e34

$ rewind fork 4eaed343 823 --schedule 4 --quiet
rewind: run aa88a049cdf2e51a exited:0 after 1984 steps, 0.021s virtual, 0.061s wall (poweroff)
rewind: the fork first differs from its parent at step 837
rewind: open it beside its parent in the desktop app: rewind open aa88a049cdf2e51a 837 --compare 4eaed34300224e34
```

From step 823 of the schedule 0 run, some schedules crash and
some pass.

## Scrub it in the app

The desktop app shows a run on a timeline: drag the playhead to any step for
the output, processes, files and event there, jump to the failure or to where
the run left the passing one, and fork from the playhead.

```console
$ rewind-app ~/.local/share/rewind/runs/f071149602e5e139 --compare ~/.local/share/rewind/runs/3d7ec15b6f22051a
```

Press f to jump to the failure at step 1150, then s to open the
source panel. After a few seconds it shows `worker` at `src/pool.c:77`, with
`p->queue->completed++;` marked: the line that read the queue after
`pool_shutdown` had set it to NULL. The t key shows which thread held the CPU
around where the two runs part.

## Fix it and check the fix

In `src/pool.c`, count the job under the lock, and free the queue after the
workers are joined:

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

Rebuild the image, export it, and check again:

```console
$ docker build -q -t mylib -f Containerfile . && docker export $(docker create mylib) -o mylib.tar
sha256:d9627d9925f167a51859c2d70954b0e2792c4b05f9671c97094eeb5cf3b6db16

$ rewind check --all --root mylib.tar --cwd /src -- make check
...
0 of 64 other schedules ended differently
same result under all 65 schedules
```

Before the fix, 16 of the same 64 schedules crashed.

## Limits

The VM has one vCPU, so threads interleave but never run at the same instant:
a race between plain loads and stores with no system call between them is out
of reach, while races across a system call, a lock or a sleep, like this one,
are in reach. The container runs with no network. [Design](design.md#limits)
has the full list.

## What to read next

- [The Nix tutorial](tutorial-nix.md): the same bug as a Nix derivation.
- [The advanced tutorial](tutorial-advanced.md): threads, watchpoints, the
  kernel's side of a crash, sharing a run and more.
- [Counter time](pmu.md): how the VM's clock follows its work.
