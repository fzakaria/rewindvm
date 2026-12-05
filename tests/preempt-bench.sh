#!/usr/bin/env bash
# Measure elapsed VM time and fresh trace equality on the same guest images.
# Run with nix develop -c bash tests/preempt-bench.sh on a KVM host.
set -euo pipefail
scratch=$(mktemp -d)
trap 'rm -r "$scratch"' EXIT
mkdir "$scratch/root"
cargo build --release -p rewind
nix shell nixpkgs#pkgsStatic.stdenv.cc -c x86_64-unknown-linux-musl-cc \
    -static -pthread -O2 tests/preempt.c -o "$scratch/root/preempt"
busybox=$(nix build --no-link --print-out-paths nixpkgs#pkgsStatic.busybox)
cp "$busybox/bin/busybox" "$scratch/root/busybox"
CGO_ENABLED=0 nix shell nixpkgs#go -c go build -trimpath \
    -o "$scratch/root/gc" tests/preempt-gc.go
CGO_ENABLED=0 nix shell nixpkgs#go -c go test -c -trimpath \
    -o "$scratch/root/http" net/http

python3 - "$scratch" <<'PY'
import json
import os
from pathlib import Path
from statistics import median
import subprocess
import sys
import tempfile

root = Path(sys.argv[1]) / "root"
trials = 5
seed = 42
epoch = 1700000000
fixed = "fixed"
modes = {
    fixed: ["branches", "--preempt"],
    "branches": ["branches"],
    "exits": ["exits"],
}
jobs = {
    "spin": ["/preempt"],
    "awk": ["/busybox", "awk", "BEGIN { for(i=0;i<250000;i++) s+=i; print s }"],
    "http": ["/http", "-test.v", "-test.run=^TestServerKeepAlivesEnabled$/^h2$"],
    "gc": ["/gc"],
}
runs = {}
print("job mode runs median_ms distinct_id_trace_pairs", flush=True)
for iteration in range(trials):
    for job, argv in jobs.items():
        for mode, flags in modes.items():
            # Some controls spin forever. Bound those observations.
            control = mode != fixed
            if control and job != "awk" and iteration:
                continue
            limit = 3 if control else 30
            command = [
                "target/release/rewind", "run", "--root", str(root),
                "--clock", *flags, "--seed", str(seed), "--cpu", "v3-compat",
                "--epoch", str(epoch), "--no-keyframes", "--timeout", str(limit),
            ]
            if job == "http":
                command.extend(["--env", "GOMAXPROCS=4"])

            # Use a new store even when the id matches an earlier run.
            with tempfile.TemporaryDirectory(dir=root.parent) as home:
                result = subprocess.run(
                    [*command, "--", *argv],
                    env=dict(os.environ, REWIND_HOME=home),
                    capture_output=True, text=True,
                )
                paths = list(Path(home).glob("runs/*/manifest.json"))
                if len(paths) != 1:
                    sys.exit(result.stderr)
                run = json.loads(paths[0].read_text())
                if result.returncode:
                    if control and "timed-out" in result.stderr:
                        print(job, mode, "timeout", flush=True)
                        continue
                    sys.exit(result.stderr)
                key = (job, mode)
                times, traces = runs.setdefault(key, ([], set()))
                times.append(run["outcome"]["wall_ms"])
                traces.add((run["id"], run["trace_hash"]))
                if mode == fixed and len(traces) != 1:
                    sys.exit(f"{job} changed id or trace on fresh run {iteration + 1}")

for (job, mode), (times, traces) in runs.items():
    print(job, mode, len(times), median(times), len(traces))
PY
