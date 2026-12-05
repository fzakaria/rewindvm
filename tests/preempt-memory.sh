#!/usr/bin/env bash
# Measure peak RSS of a parallel batch and compare each schedule's trace
# across two fresh stores. Run under nix develop on a host with KVM and
# an exact counter. Set REWIND_BIN to compare another build.
set -euo pipefail

scratch=$(mktemp -d)
trap 'rm -r "$scratch"' EXIT
mkdir "$scratch/root"
busybox=$(nix build --no-link --print-out-paths nixpkgs#pkgsStatic.busybox)
cp "$busybox/bin/busybox" "$scratch/root/busybox"
timer=$(nix build --no-link --print-out-paths nixpkgs#time)
if [[ -z ${REWIND_BIN:-} ]]; then
    cargo build --release -p rewind
    REWIND_BIN="$PWD/target/release/rewind"
fi

# Alternate the order. Each invocation also runs the unperturbed job.
jobs=4
schedules=4
for batch in branches1 fixed1 fixed2 branches2; do
    export REWIND_HOME="$scratch/$batch"
    flags=()
    if [[ $batch == fixed* ]]; then
        flags+=(--preempt)
    fi

    "$timer/bin/time" -f "$batch peak_kib=%M seconds=%e" \
        "$REWIND_BIN" check --root "$scratch/root" --clock branches "${flags[@]}" \
        --jobs "$jobs" --schedules "$schedules" --seed 42 --epoch 1700000000 \
        --timeout 30 -- /busybox awk 'BEGIN { for (i=0; i<1000000; i++) s+=i; print s }'
done

# Compare by run id. A worker that changed a shared page can corrupt a
# peer's rollback without changing the process exit code.
for mode in branches fixed; do
    first="$scratch/${mode}1"
    second="$scratch/${mode}2"
    for trace in "$first"/runs/*/trace.bin; do
        cmp "$trace" "$second/${trace#"$first"/}"
    done
done
