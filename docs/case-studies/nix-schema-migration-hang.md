# Case study: a hang in Nix's store schema migration

A Nix master build from April 2026 could hang when several `nix` commands
opened a new store at once, printing `SQLite database ... is busy` every ten
seconds. It was reported as
[NixOS/nix#15693](https://github.com/NixOS/nix/issues/15693) and fixed upstream
in two steps, not by us. Rewind VM reproduced it, gdb in the VM pinned the
hang to `SQLITE_BUSY_SNAPSHOT`, and checks showed why the first fix,
[#15694](https://github.com/NixOS/nix/pull/15694), left the hang in place and
the second, [#15967](https://github.com/NixOS/nix/pull/15967), removed it.

Scrub the recording in your browser: [open it in the viewer](https://rewindvm.dev/viewer/?url=examples/nix-schema-migration-hang.rwd).

## The code

On a new store, every `nix` process runs the schema migrations while holding
the store's big lock in shared mode only, so several can migrate at once. At
[a94dee99e](https://github.com/NixOS/nix/blob/a94dee99e1805b1df24daefcdfa86a3d50c63685/src/libstore/local-store.cc#L566-L601),
the version the issue names, each migration runs in its own transaction:

```cpp
    auto doUpgrade = [&](const std::string & migrationName, const std::string & stmt) {
        if (schemaMigrations.contains(migrationName))
            return;

        debug("executing Nix database schema migration '%s'...", migrationName);

        SQLiteTxn txn(state.db);
        state.db.exec(stmt + fmt(";\ninsert into SchemaMigrations values('%s')", migrationName));
        txn.commit();

        schemaMigrations.insert(migrationName);
    };
```

`SQLite::exec`
([sqlite.cc](https://github.com/NixOS/nix/blob/a94dee99e1805b1df24daefcdfa86a3d50c63685/src/libstore/sqlite.cc#L130-L136))
retries its statement with no limit for as long as SQLite says the database is
busy.

## Run it

The test is
[ca/concurrent-builds.sh](https://github.com/NixOS/nix/blob/a94dee99e1805b1df24daefcdfa86a3d50c63685/tests/functional/ca/concurrent-builds.sh):
six `nix build` processes on an empty store. The derivation is Nix's
`nix-functional-tests` at a94dee99e, narrowed to this test, with gdb in its
inputs ([flake](../../examples/case-studies/flake.nix)). `--epoch` fixes the
VM's clock, which seeds its randomness, so these are the runs you get:

```console
$ rewind check --epoch 1791936000 --all --schedules 256 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-concurrent-builds-15693-gdb'
rewind: packing 260 store paths for nix-functional-concurrent-builds-gdb-2.35.0pre20260414_a94dee9
schedule   0: exited:0            32513 steps  a50a5ab6d992  run b7ea5b62b074239f
schedule   1: exited:0            43095 steps  a50a5ab6d992  run a121372d1de214c4
...
schedule  45: exited:1           445499 steps    run 8e6b4a32d3698a11
...
schedule  54: exited:1           595286 steps    run 9b780797f1c98c8f
...
schedule  85: exited:1           447164 steps    run 72eb9ebe6b82fd8f
...
schedule  94: exited:1           595430 steps    run 9a4c9e4b3ae0fdd1
...
schedule 125: exited:1           449608 steps    run 632589109c09fc95
...
schedule 128: exited:1           594165 steps    run 6ebffad43494ceb4
...
schedule 130: exited:1           448319 steps    run 1a9a2e2bfc810bb1
...
schedule 159: exited:1           447942 steps    run 4ce521809e05d314
...
schedule 191: exited:1           598117 steps    run b5acc2e35bb1ab9b
...
schedule 209: exited:1           600787 steps    run 066ad743c5dd1c00
...
schedule 211: exited:1           443826 steps    run f767f70bcb89d76c
...
schedule 213: exited:1           445906 steps    run 2f9f12a9928b8abb
...
schedule 215: exited:1           446562 steps    run 74383778f24e718a
...
schedule 223: exited:1           446183 steps    run e46e67bd7cd56865
...
schedule 240: exited:1           447968 steps    run b7f3a374a7c56bda
...
15 of 256 other schedules ended differently

schedule 45 ends differently from schedule 0; finding the step that decides it
schedule 45 limited to steps 1448..28127 still ends differently
step 28126 decides it: a request to switch threads there makes the run fail

passing: run 1320aafa1ce36790, schedule 45 over steps 1448..28126
failing: run 39e700132f40c7d9, schedule 45 over steps 1448..28127
the two are the same run until step 28126

where /nix/store/...-bash-5.3p3/bin/bash -x -e -u -o pipefail concurrent-builds.sh first behaves differently:
  both          22406   188/188   fork() = 225
  both          22409   188/188   fork() = 226
  both          38781   188/188   SIGCHLD code=1 addr=0x0
  failing      271102   188/188   SIGTERM code=0 addr=0x0
  failing      271103   188/188   exit_group(bash) killed:SIGTERM
  passing       37600   188/188   exit_group(bash) exited:0

open both in the desktop app: rewind open 39e700132f40c7d9 271102 --compare 1320aafa1ce36790
```

Schedule 0 passes and 15 of the other 256 fail. The step that decides
schedule 45, 28126, falls inside the race, after the test
starts its first `nix build` at step 22341: one `nix` process is
executing an SQLite statement there, and a single switch at that moment
decides whether all six get through the migrations. On the host the test
passed 51 of 51 runs.

## What the failing run shows

Schedule 130 ends with meson's 300 second timeout, reached in seconds
of wall time since the VM skips ahead while it sleeps:

```console
$ rewind log 1a9a2e2b | grep -E 'UNIQUE|is busy|TIMEOUT' | sort | uniq -c
      1 1/1 nix-functional-tests:ca / concurrent-builds TIMEOUT        300.02s   killed by signal 15 SIGTERM
      1 1/1 nix-functional-tests:ca / concurrent-builds        TIMEOUT        300.02s   killed by signal 15 SIGTERM
      2        insert into SchemaMigrations values('20251017-ca-derivations')': constraint failed, UNIQUE constraint failed: SchemaMigrations.migration (in '/build/nix-test/ca/concurrent-builds/var/nix/db/db.sqlite')
     28 warning: SQLite database '/build/nix-test/ca/concurrent-builds/var/nix/db/db.sqlite' is busy

$ rewind events 1a9a2e2b | grep -E 'exit_group\(nix\)'
     28665   224/230   exit_group(nix) exited:1
     29410   225/234   exit_group(nix) exited:1
     33835   239/239   exit_group(nix) killed:SIGTERM
     38762   226/235   exit_group(nix) exited:0
     42006   223/228   exit_group(nix) exited:0
     49443   222/227   exit_group(nix) exited:0
    448122   221/229   exit_group(nix) exited:1
```

Both failures from the issue are in this run. 224 and 225 lost the race to
record a migration and exited with the UNIQUE error. 221 hung until meson
killed the test at step 448122. (239 is the build hook, which often
ends with SIGTERM in passing runs too.)

## Where the hung process is

At step 200000, with the VM idle while 221 sleeps between two
retries, only 221 is left, and it holds every lock:

```console
$ rewind ps 1a9a2e2b 200000
     1 /init
    34   bash -e /nix/store/...-source-stdenv.sh /nix/store/...-default-builder.sh
   187     /nix/store/...-python3-3.13.11/bin/python3.13 /nix/store/...-meson-1.9.1/bin/meson test --no-rebuild --print-errorlogs concurrent-builds
   188       /nix/store/...-bash-5.3p3/bin/bash -x -e -u -o pipefail concurrent-builds.sh
   221         nix build --no-link --file ./racy.nix
   229           (thread)

$ rewind cat 1a9a2e2b 200000 /proc/locks
1: POSIX  ADVISORY  READ 221 00:03:1812 124 124
2: POSIX  ADVISORY  READ 221 00:03:1812 128 128
3: POSIX  ADVISORY  READ 221 00:03:1809 1073741826 1073742335
4: FLOCK  ADVISORY  READ 221 00:03:1808 0 EOF
```

221 holds the big lock shared (inode 1808), SQLite's lock on the
database (1809) and a read mark in the WAL index (1812). It is
inside a read transaction, and nothing else is in its way.

## Ask gdb

`rewind shell` opens a shell in a throwaway fork of the run at a step. gdb
attaches to 221 there, stops it where it handles SQLite's next busy
answer, and catches the retry after that. The shell reads these
lines from [gdb.sh](../templates/nix-schema-migration-hang-gdb.sh); typed in, they do the same:

```console
$ rewind shell 1a9a2e2b 200000 --pid 221 < gdb.sh
rewind: a shell at step 200000 of 1a9a2e2bfc810bb1; exit it to leave
...
[rewind] /build/source/tests/functional/ca # cat > /tmp/g.cmd <<'END'
> set pagination off
> handle SIGSTOP nostop noprint nopass
> set unwind-on-signal on
> break nix::handleSQLiteBusy
> continue
> bt
> delete
> break sqlite3_exec
> continue
> set $db = $rdi
> printf "statement: %.200s\n", (char *) $rsi
> finish
> printf "sqlite3_exec returned %d\n", (int) $rax
> printf "extended error code %d\n", (int) sqlite3_extended_errcode($db)
> printf "errmsg %s\n", (char *) sqlite3_errmsg($db)
> printf "autocommit %d\n", (int) sqlite3_get_autocommit($db)
> detach
> END
[rewind] /build/source/tests/functional/ca # gdb -p 221 -batch -x /tmp/g.cmd 2>&1 | grep -vE "^warning|auto-load|add-auto-load|line to your|To (enable|completely)|set auto-load|For more information|info .\(gdb\)|^$"
[New LWP 229]
...
Breakpoint 1 at 0x7ff740d84b76
Thread 1 "nix" hit Breakpoint 1, 0x00007ff740d84b76 in nix::handleSQLiteBusy(nix::SQLiteBusy const&, long&) () from /nix/store/...-nix-store-2.35.0pre/lib/libnixstore.so.2.35.0
#0  0x00007ff740d84b76 in nix::handleSQLiteBusy(nix::SQLiteBusy const&, long&) () from /nix/store/...-nix-store-2.35.0pre/lib/libnixstore.so.2.35.0
#1  0x00007ff740c2d8d5 in void nix::retrySQLite<void, nix::SQLite::exec(std::__cxx11::basic_string<char, std::char_traits<char>, std::allocator<char> > const&)::{lambda()#1}>(nix::SQLite::exec(std::__cxx11::basic_string< ...
#2  0x00007ff740d2b37e in nix::LocalStore::upgradeDBSchema(nix::LocalStore::State&)::{lambda(std::__cxx11::basic_string<char, std::char_traits<char>, std::allocator<char> > const&, std::__cxx11::basic_string<char, std::c ...
#3  0x00007ff740d2d8a9 in nix::LocalStore::upgradeDBSchema(nix::LocalStore::State&) () from /nix/store/...-nix-store-2.35.0pre/lib/libnixstore.so.2.35.0
#4  0x00007ff740d2e605 in nix::LocalStore::LocalStore(nix::ref<nix::LocalStoreConfig const>) () from /nix/store/...-nix-store-2.35.0pre/lib/libnixstore.so.2.35.0
#5  0x00007ff740d28046 in nix::LocalStoreConfig::openStore() const () from /nix/store/...-nix-store-2.35.0pre/lib/libnixstore.so.2.35.0
#6  0x00007ff74046eddc in nix::StoreCommand::createStore() () from /nix/store/...-nix-cmd-2.35.0pre/lib/libnixcmd.so.2.35.0
#7  0x00007ff74046eedc in nix::StoreCommand::getStore() () from /nix/store/...-nix-cmd-2.35.0pre/lib/libnixcmd.so.2.35.0
...
Breakpoint 2 at 0x7ff73f244a68
Thread 1 "nix" hit Breakpoint 2, 0x00007ff73f244a68 in sqlite3_exec () from /nix/store/...-sqlite-3.50.4/lib/libsqlite3.so
statement: drop index if exists IndexReferrer;
insert into SchemaMigrations values('20260309-drop-redundant-indexreferrer')
...
sqlite3_exec returned 5
extended error code 517
errmsg database is locked
autocommit 0
[Inferior 1 (process 221) detached]
[rewind] /build/source/tests/functional/ca # exit
```

221 is retrying the second migration. SQLite returns `SQLITE_BUSY` (5)
with the extended code 517, `SQLITE_BUSY_SNAPSHOT`, and `autocommit 0` says
the connection is still inside the migration's transaction.

## Root cause

`SQLITE_BUSY_SNAPSHOT`
([SQLite docs](https://www.sqlite.org/rescode.html#busy_snapshot)) is what a WAL connection gets when it tries to write after another connection has
committed since its read. Its snapshot stays stale until the transaction ends.

221 began the migration and read the schema, which fixed its snapshot.
Another `nix` process committed a migration. 221's write was refused, and
`SQLite::exec` retried the statement inside the same transaction, on the same
stale snapshot, forever: 28 warnings, ten seconds apart. A process whose
read came before the other commit but whose snapshot was still current ran
the migration again and failed with the UNIQUE error instead.

## Check the two fixes

[#15694](https://github.com/NixOS/nix/pull/15694) changed the insert to
`insert or ignore`. That removes the UNIQUE error, but not the stale snapshot.
At its merge commit
[c390460cd](https://github.com/NixOS/nix/commit/c390460cdf7ee8b3208d982e09f91555f980759e):

```console
$ rewind check --epoch 1791936000 --all --schedules 256 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-concurrent-builds-15694'
rewind: packing 216 store paths for nix-functional-concurrent-builds-2.35.0pre20260416_c390460
schedule   0: exited:0            33681 steps  a50a5ab6d992  run 8779b7d68183768a
...
schedule   2: exited:1           446660 steps    run 82f87b887afe6b44
...
schedule   5: exited:1           452062 steps    run 45c2195f0eebb4d8
schedule   6: exited:1           448811 steps    run 4b3cf6087dcd2bdd
...
schedule  10: exited:1           447296 steps    run 5ebf0f9aaea81810
...
schedule  23: exited:1           448799 steps    run eb0047dfe7b666bc
...
schedule  25: exited:1           451131 steps    run a654949ee3e78e7f
...
schedule  51: exited:1           451432 steps    run 3759af1cefb5507e
...
schedule  54: exited:1           448360 steps    run 45e582d8db2b1550
...
schedule  56: exited:1           447107 steps    run 4496fa6850345ac2
...
schedule 102: exited:1           448341 steps    run 9fbaf733e771a488
...
schedule 104: exited:1           449252 steps    run 6cedede37fba1f7d
...
schedule 125: exited:1           451894 steps    run 7f43665b6446448d
...
schedule 128: exited:1           451796 steps    run 798c4b26b81b54df
...
schedule 152: exited:1           450160 steps    run 23a3aaf6987995de
...
schedule 182: exited:1           449558 steps    run f6a53a5299cd4399
...
schedule 205: exited:1           451694 steps    run 1d62ba839e8d6e9a
...
schedule 208: exited:1           452081 steps    run c20f15936672c8bc
...
schedule 241: exited:1           448624 steps    run 8a182cd184288100
...
schedule 246: exited:1           451859 steps    run e3e2ffca1e95baaf
...
19 of 256 other schedules ended differently
...
```

```console
$ rewind log 82f87b88 | grep -E 'UNIQUE|is busy|TIMEOUT' | sort | uniq -c
      1 1/1 nix-functional-tests:ca / concurrent-builds TIMEOUT        300.03s   killed by signal 15 SIGTERM
      1 1/1 nix-functional-tests:ca / concurrent-builds        TIMEOUT        300.03s   killed by signal 15 SIGTERM
     28 warning: SQLite database '/build/nix-test/ca/concurrent-builds/var/nix/db/db.sqlite' is busy
```

All 19 failing runs hang the same way, with no UNIQUE error.
[#15967](https://github.com/NixOS/nix/pull/15967) takes the big lock
exclusively while a migration runs, so no other process can commit during its
transaction. Nix 2.35.2 from nixpkgs has both fixes and passes every schedule:

```console
$ rewind check --epoch 1791936000 --all --schedules 256 'github:fzakaria/rewindvm?dir=examples/case-studies#nix-concurrent-builds'
rewind: packing 217 store paths for nix-functional-concurrent-builds-2.35.2
schedule   0: exited:0            36497 steps  a50a5ab6d992  run 3751b34375d1413c
...
0 of 256 other schedules ended differently
same result under all 257 schedules
```

## The recording

Both files are in the
[case-studies release](https://github.com/fzakaria/rewindvm/releases/tag/case-studies):

- [nix-schema-migration-hang.rwd](https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-schema-migration-hang.rwd)
  (223.1 KB), the trace, for `rewind events`, `rewind log` and the app; the
  [viewer](https://rewindvm.dev/viewer/?url=examples/nix-schema-migration-hang.rwd) opens it in a browser.
- [nix-schema-migration-hang-replayable.rwd](https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-schema-migration-hang-replayable.rwd)
  (526.4 MB), with the kernel, input image and keyframes, for `rewind replay`
  and `rewind shell` on an AMD Zen 2 or later.

```console
$ rewind import https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-schema-migration-hang-replayable.rwd
$ rewind replay 1a9a2e2b
$ rewind shell 1a9a2e2b <step>
$ rewind-app https://github.com/fzakaria/rewindvm/releases/download/case-studies/nix-schema-migration-hang.rwd
```
