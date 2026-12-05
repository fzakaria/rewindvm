#!/usr/bin/env bash
# Compare independent recordings before replaying either of them.
# Run under nix develop with KVM and a verified branch counter.
set -euo pipefail
scratch=$(mktemp -d)
trap 'rm -r "$scratch"' EXIT
mkdir "$scratch/root"
nix shell nixpkgs#pkgsStatic.stdenv.cc -c x86_64-unknown-linux-musl-cc \
    -static -pthread -O2 tests/preempt.c -o "$scratch/root/preempt"
if [[ -z ${REWIND_BIN:-} ]]; then
    cargo build -p rewind
    REWIND_BIN="$PWD/target/debug/rewind"
fi
rewind=$REWIND_BIN
for home in first second; do
    export REWIND_HOME="$scratch/$home"
    "$rewind" run --root "$scratch/root" --clock branches --preempt \
        --seed 42 --epoch 1700000000 --timeout 20 -- /preempt
done
cmp "$scratch"/{first,second}/runs/*/trace.bin
python3 - "$scratch"/{first,second}/runs/*/manifest.json <<'PY'
import json
import sys

first, second = (json.load(open(f)) for f in sys.argv[1:])
assert first["spec"]["preemption"] == "fixed_v1"
# Each home stores the same hashed image at a different absolute path.
assert first["spec"]["image_hash"] == second["spec"]["image_hash"]
for run in (first, second):
    del run["spec"]["image"]
assert first["spec"] == second["spec"]
assert first["id"] == second["id"]
assert first["trace_hash"] and first["trace_hash"] == second["trace_hash"]
PY
"$rewind" show @ | grep -F -- '--preempt'
timeout 40 "$rewind" replay @
timeout 40 "$rewind" replay @ --from 720
# Attach just before the spin loop. Continue across a timer first with
# no traps and then with a breakpoint that must still reach gdb.
debug_step=718
timeout 40 "$rewind" gdb @ "$debug_step" -- -batch -ex continue 2>&1 | tee "$scratch/continue"
grep -F 'exited normally' "$scratch/continue"
timeout 40 "$rewind" gdb @ "$debug_step" -- -batch -ex 'break printf' \
    -ex continue -ex detach 2>&1 | tee "$scratch/break"
grep -F 'in printf' "$scratch/break"

"$rewind" fork @ 720 --schedule 3 --timeout 20
timeout 40 "$rewind" replay @
"$rewind" export @ --replayable -o "$scratch/fork.rwd"
export REWIND_HOME="$scratch/import"
"$rewind" import "$scratch/fork.rwd"
timeout 40 "$rewind" replay @
