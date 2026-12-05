#!/usr/bin/env bash
# Cross enough timers to expose a late sample in GDB. Check a normal
# continue and a second fork with an edit and a pending breakpoint.
set -euo pipefail

scratch=$(mktemp -d)
trap 'rm -r "$scratch"' EXIT
export REWIND_HOME="$scratch/store"
rewind=${REWIND_BIN:-target/release/rewind}
before_first_timer=718
rounds=96
increment=12345
limit=90

mkdir "$scratch/root"
nix shell nixpkgs#pkgsStatic.stdenv.cc -c x86_64-unknown-linux-musl-cc \
    -static -pthread -O2 -DPREEMPT_ROUNDS="$rounds" tests/preempt.c -o "$scratch/root/preempt"
if [[ -z ${REWIND_BIN:-} ]]; then
    cargo build --release -p rewind
fi

# Establish the reference before attaching to a fresh fork.
"$rewind" run --root "$scratch/root" --clock branches --preempt --seed 42 \
    --epoch 1700000000 --timeout "$limit" -- /preempt >"$scratch/counts"
test "$(wc -l <"$scratch/counts")" -eq "$rounds"
timeout "$limit" "$rewind" replay @
timeout "$limit" "$rewind" gdb @ "$before_first_timer" -- -batch -ex continue \
    2>&1 | tee "$scratch/gdb"
grep -F 'exited normally' "$scratch/gdb"

# The first argument after the format string must include our edit.
read -r first <"$scratch/counts"
# GDB reads the register name literally.
# shellcheck disable=SC2016
timeout "$limit" "$rewind" gdb @ "$before_first_timer" -- -batch \
    -ex "set {unsigned long}&spins = $increment" -ex 'break printf' -ex continue \
    -ex 'printf "edited count %lu\n", $rsi' -ex detach 2>&1 | tee "$scratch/edit"
grep -F 'in printf' "$scratch/edit"
grep -Fx "edited count $((first + increment))" "$scratch/edit"
