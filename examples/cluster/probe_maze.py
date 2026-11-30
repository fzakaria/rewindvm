#!/usr/bin/env python3
"""A bug behind a chain of races, for comparing exploration modes.

Two replicas answer a client's request each round after a delay drawn from
their kernel's RNG, which every branch reseeds; the client fails if replica 2
answers first in DEPTH (12) rounds running, out of 40 (see
`probe_maze/client.py`). One run in about 270 does. The client probes each
streak length it reaches, so `rewind cluster explore`'s guided mode keeps the
run that got furthest and forks it after its streak, while a flat sweep of
seeds starts every run over.

    # Explore through the Python SDK (`rewind cluster serve` underneath):
    python3 examples/cluster/probe_maze.py --mode guided --branches 2000 --time-budget-s 300
    python3 examples/cluster/probe_maze.py --mode flat   --branches 2000 --time-budget-s 300

    # Or write the cluster spec for the CLI:
    python3 examples/cluster/probe_maze.py --write-spec /tmp/probe_maze.json
    rewind cluster explore /tmp/probe_maze.json --mode guided --branches 100000 --time-budget 300 \\
        --warm-ms 5 --json

Requires `nix` on PATH for `nixpkgs#python3`.
"""

import argparse
import asyncio
import json
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SDK_DIR = REPO_ROOT / "sdk" / "python"
GUEST_DIR = Path(__file__).with_name("probe_maze")
sys.path.insert(0, str(SDK_DIR))

# The guest side of the SDK, which needs only the standard library.
GUEST_MODULES = ["__init__.py", "cov.py", "guest.py", "hid.py", "types.py"]


def guest_files(script: str) -> dict:
    files = {f"/build/{script}": (GUEST_DIR / script).read_text(encoding="utf-8")}
    for name in GUEST_MODULES:
        files[f"/build/rewind__{name}"] = (SDK_DIR / "rewind" / name).read_text(
            encoding="utf-8"
        )
    return files


NODES = [
    ("s1", "10.0.0.1", "server.py", "service"),
    ("s2", "10.0.0.2", "server.py", "service"),
    ("client", "10.0.0.10", "client.py", "driver"),
]


def command(script: str, depth: int) -> list:
    cmd = ["python3", "-u", f"/build/{script}"]
    return cmd + [str(depth)] if script == "client.py" else cmd


def spec(depth: int) -> dict:
    """The cluster as `rewind cluster explore` reads it."""
    return {
        "name": "probe-maze",
        "mem_mib": 192,
        "stop_when": "driver",
        "max_virtual_ms": 20_000,
        "packages": ["nixpkgs#python3"],
        "network": {"subnet": "10.0.0.0/24", "latency_us": 500, "jitter_us": 100},
        "nodes": [
            {
                "name": name,
                "ip": ip,
                "role": role,
                "command": command(script, depth),
                "files": [
                    {"path": path, "contents": contents}
                    for path, contents in guest_files(script).items()
                ],
            }
            for name, ip, script, role in NODES
        ],
    }


async def explore(args: argparse.Namespace) -> dict:
    from rewind import Cluster

    async with Cluster(
        "probe-maze",
        latency_us=500,
        jitter_us=100,
        mem_mib=192,
        stop_when="driver",
        max_virtual_ms=20_000,
    ) as c:
        for name, ip, script, role in NODES:
            c.add_node(
                name,
                command(script, args.depth),
                ip=ip,
                role=role,
                packages=["nixpkgs#python3"],
                files=guest_files(script),
            )
        return await c.explore(
            mode=args.mode,
            branches=args.branches,
            time_budget_ms=args.time_budget_s * 1000 if args.time_budget_s else None,
            warm_ms=args.warm_ms,
            seed=args.seed,
            jobs=args.jobs,
        )


def main() -> None:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.add_argument(
        "--write-spec", type=Path, help="write the cluster spec JSON here and exit"
    )
    p.add_argument(
        "--depth",
        type=int,
        default=12,
        help="the streak of rounds replica 2 must win for the client to fail",
    )
    p.add_argument("--mode", choices=["guided", "flat"], default="guided")
    p.add_argument("--branches", type=int, default=2000)
    p.add_argument("--time-budget-s", type=int, default=None)
    p.add_argument("--warm-ms", type=int, default=5)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--jobs", type=int, default=None)
    args = p.parse_args()
    if args.write_spec:
        args.write_spec.write_text(json.dumps(spec(args.depth), indent=2), encoding="utf-8")
        print(f"wrote {args.write_spec}")
        return
    report = asyncio.run(explore(args))
    fail = report["first_failure"]
    print(
        json.dumps(
            {
                "mode": report["mode"],
                "branches": report["total_branches"],
                "branches_per_sec": round(report["branches_per_sec"], 2),
                "features": report["features"],
                "corpus": report["corpus_size"],
                "probes": len(report["probes"]),
                "first_failure_ms": report["first_failure_ms"],
                "first_failure_depth": fail["depth"] if fail else None,
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
