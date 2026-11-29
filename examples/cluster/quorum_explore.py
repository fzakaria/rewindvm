#!/usr/bin/env python3
"""quorum, a small replicated key-value store with bugs planted in it, under
`rewind cluster explore`.

Three replicas (`examples/cluster/quorum`, Rust: Raft's election and log
replication, and reads a leader serves under a lease) and a client, a writer
and a reader putting and getting three keys through the leader, that then
checks that what they saw is what one copy of each key could have shown.
The nemesis partitions and pauses the replicas; BUGGIFY sites cut a replica
off from its peers, slow its votes, duplicate its appends and so on. `--bug` plants one
mistake in the replicas:

- `none`: none; no run should fail.
- `lease`: a leader extends its lease when it sends heartbeats rather than
  when a majority answers them.
- `stale-vote`: a candidate counts a vote granted in an earlier term.
- `truncate`: a follower truncates its log to the end of every append, even
  a stale one.
- `delta-snapshot`: a replica's snapshots keep only the keys changed since
  its previous one, and a leader sends one to a follower too far behind
  for its log as if it were the whole state. The follower loses the cold key
  the writer put once, first; the bug shows when that follower later leads
  and the reader reads the key. Reaching it takes a chain: a replica cut off
  long enough to fall behind the leader's log, its catch-up from a
  snapshot, and its election.

`--build sancov` (the default) runs the build that counts every edge of the
program in the coverage region, `--build plain` the one with only its probes.

    # Explore through the Python SDK (`rewind cluster serve` underneath):
    python3 examples/cluster/quorum_explore.py --bug lease --mode guided --time-budget-s 300

    # Or write the cluster spec for the CLI:
    python3 examples/cluster/quorum_explore.py --bug lease --write-spec /tmp/quorum.json
    rewind cluster explore /tmp/quorum.json --mode guided --nemesis --buggify \\
        --branches 100000 --time-budget 300 --warm-ms 5 --json

Requires `nix` on PATH, which builds `.#quorum` or `.#quorum-plain`.
"""

import argparse
import asyncio
import json
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "sdk" / "python"))

BUGS = ["none", "lease", "stale-vote", "truncate", "delta-snapshot"]
REPLICAS = ["10.0.0.1", "10.0.0.2", "10.0.0.3"]
CLIENT_IP = "10.0.0.10"
OPS = 200
NETWORK = {"subnet": "10.0.0.0/24", "latency_us": 500, "jitter_us": 300}
NEMESIS = {
    "tick_ms": 50,
    "partition_prob_ppm": 30_000,
    "heal_prob_ppm": 600_000,
    "pause_prob_ppm": 20_000,
    "max_crashed": 1,
    "protect_nodes": ["client"],
}
MEM_MIB = 128
MAX_VIRTUAL_MS = 30_000


def package(build: str) -> str:
    """The store path of quorum's `build` ("sancov" or "plain")."""
    attr = {"sancov": "quorum", "plain": "quorum-plain"}[build]
    out = subprocess.run(
        ["nix", "build", "--no-link", "--print-out-paths", f".#{attr}"],
        cwd=REPO_ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    return out.stdout.strip().splitlines()[-1]


def nodes(bug: str) -> list:
    """(name, ip, role, command) of each node."""
    peers = ",".join(REPLICAS)
    out = [
        (
            f"s{i + 1}",
            ip,
            "service",
            ["quorum", "server", "--id", str(i), "--bug", bug, "--peers", peers],
        )
        for i, ip in enumerate(REPLICAS)
    ]
    out.append(
        (
            "client",
            CLIENT_IP,
            "driver",
            ["quorum", "client", "--ops", str(OPS), "--peers", peers],
        )
    )
    return out


def spec(bug: str, pkg: str) -> dict:
    """The cluster as `rewind cluster explore` reads it."""
    return {
        "name": "quorum",
        "mem_mib": MEM_MIB,
        "stop_when": "driver",
        "max_virtual_ms": MAX_VIRTUAL_MS,
        "packages": [pkg],
        "network": NETWORK,
        "nemesis": NEMESIS,
        "nodes": [
            {"name": name, "ip": ip, "role": role, "command": command}
            for name, ip, role, command in nodes(bug)
        ],
    }


async def explore(args: argparse.Namespace, pkg: str) -> dict:
    from rewind import Cluster

    async with Cluster(
        "quorum",
        latency_us=NETWORK["latency_us"],
        jitter_us=NETWORK["jitter_us"],
        mem_mib=MEM_MIB,
        stop_when="driver",
        max_virtual_ms=MAX_VIRTUAL_MS,
        nemesis=NEMESIS,
    ) as c:
        for name, ip, role, command in nodes(args.bug):
            c.add_node(name, command, ip=ip, role=role, packages=[pkg])
        return await c.explore(
            mode=args.mode,
            branches=args.branches,
            time_budget_ms=args.time_budget_s * 1000 if args.time_budget_s else None,
            warm_ms=args.warm_ms,
            seed=args.seed,
            jobs=args.jobs,
            nemesis=True,
            buggify=True,
            sites_from=[f"{pkg}/bin/quorum"],
        )


def main() -> None:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.add_argument("--bug", choices=BUGS, default="lease")
    p.add_argument("--build", choices=["sancov", "plain"], default="sancov")
    p.add_argument(
        "--write-spec", type=Path, help="write the cluster spec JSON here and exit"
    )
    p.add_argument("--mode", choices=["guided", "flat"], default="guided")
    p.add_argument("--branches", type=int, default=100_000)
    p.add_argument("--time-budget-s", type=int, default=300)
    p.add_argument("--warm-ms", type=int, default=5)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--jobs", type=int, default=None)
    args = p.parse_args()
    pkg = package(args.build)
    if args.write_spec:
        args.write_spec.write_text(
            json.dumps(spec(args.bug, pkg), indent=2), encoding="utf-8"
        )
        print(f"wrote {args.write_spec}")
        return
    report = asyncio.run(explore(args, pkg))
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
                "unreached_probes": report.get("unreached_probes"),
                "first_failure_ms": report["first_failure_ms"],
                "first_failure_depth": fail["depth"] if fail else None,
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
