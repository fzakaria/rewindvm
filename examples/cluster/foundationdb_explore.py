#!/usr/bin/env python3
"""Unmodified FoundationDB 8.0.1 under `rewind cluster explore`.

Three fdbservers (`fdb1`..`fdb3`, `configure new double memory`) and a
client running `foundationdb/explore_client.py`, a read-your-writes workload
with probes and BUGGIFY sites, while the nemesis partitions and crashes the
servers. The exploration starts from a warm root after the database is up
(configured about 3.1 s into the run), so every branch shares
FoundationDB's boot and recovery.

    examples/cluster/foundationdb/build_image.sh      # once
    python3 examples/cluster/foundationdb_explore.py --write-spec /tmp/fdb_explore.json
    rewind cluster explore /tmp/fdb_explore.json --mode guided --nemesis --buggify \\
        --branches 100000 --warm-ms 3100 --time-budget 900 -j 3 --json
"""

import argparse
import json
import os
import platform
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SDK_DIR = REPO_ROOT / "sdk" / "python"
GUEST_DIR = Path(__file__).with_name("foundationdb")
GUEST_MODULES = ["__init__.py", "cov.py", "guest.py", "hid.py", "types.py"]


def fdb_image() -> str:
    arch = (
        "arm64-erofs"
        if platform.machine().lower() in ("arm64", "aarch64")
        else "x86_64-erofs"
    )
    path = Path(
        os.environ.get("REWIND_FDB_EROFS", REPO_ROOT / "target" / arch / "fdb.erofs")
    )
    if not path.is_file():
        raise SystemExit(
            f"FoundationDB image not found at {path}; build it with "
            "examples/cluster/foundationdb/build_image.sh or set REWIND_FDB_EROFS"
        )
    return str(path)


def files() -> list:
    out = {
        "/build/run_fdb.sh": (GUEST_DIR / "run_fdb.sh").read_text(encoding="utf-8"),
        "/build/explore_client.py": (GUEST_DIR / "explore_client.py").read_text(
            encoding="utf-8"
        ),
    }
    for name in GUEST_MODULES:
        out[f"/build/rewind__{name}"] = (SDK_DIR / "rewind" / name).read_text(
            encoding="utf-8"
        )
    return [{"path": p, "contents": c} for p, c in out.items()]


def spec(image: str) -> dict:
    servers = [
        {
            "name": f"fdb{i}",
            "ip": f"10.0.0.{i}",
            "role": "service",
            "zone": f"az-{i}",
            "root": image,
            "mem_mib": 512,
            "command": [
                "/bin/sh",
                "/build/run_fdb.sh",
                f"10.0.0.{i}",
                f"az-{i}",
                f"fdb{i}",
                "unset",
            ],
            "files": files(),
        }
        for i in range(1, 4)
    ]
    client = {
        "name": "client",
        "ip": "10.0.0.10",
        "role": "driver",
        "root": image,
        "mem_mib": 256,
        "command": ["python3", "-u", "/build/explore_client.py"],
        "files": files(),
    }
    return {
        "name": "fdb-explore",
        "stop_when": "driver",
        "max_virtual_ms": 300_000,
        "slice_us": 500,
        "network": {"subnet": "10.0.0.0/24", "latency_ms": 1},
        "nemesis": {
            "tick_ms": 200,
            "partition_prob_ppm": 40_000,
            "heal_prob_ppm": 500_000,
            "crash_prob_ppm": 20_000,
            "restart_prob_ppm": 500_000,
            "max_crashed": 1,
            "protect_nodes": ["client"],
        },
        "nodes": servers + [client],
    }


def main() -> None:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.add_argument(
        "--write-spec",
        type=Path,
        required=True,
        help="write the cluster spec JSON here",
    )
    args = p.parse_args()
    args.write_spec.write_text(
        json.dumps(spec(fdb_image()), indent=2), encoding="utf-8"
    )
    print(f"wrote {args.write_spec}")


if __name__ == "__main__":
    sys.exit(main())
