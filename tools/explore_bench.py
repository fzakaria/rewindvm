#!/usr/bin/env python3
"""Compare `rewind cluster explore`'s modes on the same workloads under the
same wall-clock budget and worker count.

    python3 tools/explore_bench.py --workload maze --budget-s 300 --seeds 1,2,3 \\
        --baseline-rev 82d908c --out target/explore-bench/maze.json
    python3 tools/explore_bench.py --workload quorum --bug lease --build sancov \\
        --nemesis --buggify --modes guided,flat --budget-s 300 --seeds 1,2,3 \\
        --out target/explore-bench/quorum-lease.json
    python3 tools/explore_bench.py --workload quorum --bug truncate --build sancov \\
        --nemesis --buggify --modes guided,guided@fac718d --budget-s 300 \\
        --seeds 1,2,3 --out target/explore-bench/quorum-truncate-layout.json

Each (workload, seed) runs:

- `guided`: this build's coverage-guided search;
- `flat`: this build's seed sweep of the warm root;
- `guided@REV`, `flat@REV`: the same, by the build at REV, on the workload
  as REV's tree has it (for quorum, REV's quorum, linked with REV's SDK);
- `multiverse`: the multiverse tree mode of the build at `--baseline-rev`
  (the RAM-hash-deduplicated, level-by-level search this branch replaced),
  when given, with `--depth-ms` levels. It has no time budget of its own, so
  it gets a run cap large enough to outlast the budget and is stopped by
  `timeout` at the budget; a search stopped that way found no failure.

Every run stops at its first failure, so `first_failure_ms` is the time to
the first failure (absent where none was found). Coverage (features, points,
probes) is this build's, read from the nodes' coverage regions; the baseline
cannot read them.

The guest kernel and initramfs come from `nix build .#kernel .#initrd`, this
build from `cargo build --release`, and the baseline from a git worktree of
`--baseline-rev` built into its own target directory. The maze's spec comes
from `examples/cluster/probe_maze.py`, quorum's (`--bug`, `--build`) from
`examples/cluster/quorum_explore.py`, which builds it with nix.
"""

import argparse
import concurrent.futures
import json
import os
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]


def run(cmd, **kw):
    print("+", " ".join(str(c) for c in cmd), flush=True)
    return subprocess.run(cmd, check=True, **kw)


def guest(out: Path) -> dict:
    out.mkdir(parents=True, exist_ok=True)
    run(
        [
            "nix",
            "build",
            "--print-out-paths",
            ".#kernel",
            ".#initrd",
            "-o",
            str(out / "result"),
        ],
        cwd=REPO,
    )
    return {
        "REWIND_KERNEL": str(out / "result" / "vmlinux"),
        "REWIND_INITRD": str(out / "result-1" / "initrd"),
    }


def this_build() -> Path:
    run(["cargo", "build", "--release", "-p", "rewind"], cwd=REPO)
    return REPO / "target" / "release" / "rewind"


def baseline_build(rev: str, work: Path) -> Path:
    src = work / f"src-{rev}"
    if not src.exists():
        run(["git", "worktree", "add", "--detach", str(src), rev], cwd=REPO)
    target = work / f"target-{rev}"
    run(
        ["cargo", "build", "--release", "-p", "rewind", "--target-dir", str(target)],
        cwd=src,
    )
    return target / "release" / "rewind"


def write_spec(args, out: Path, repo: Path = REPO) -> Path:
    """The workload's spec, as `repo`'s tree writes it, under `out`."""
    out.mkdir(parents=True, exist_ok=True)
    if args.workload == "maze":
        # The maze's spec holds its whole guest, so every build runs this
        # tree's.
        repo = REPO
        path = out / f"maze-{args.maze_depth}.json"
        cmd = ["examples/cluster/probe_maze.py", "--depth", str(args.maze_depth)]
    else:
        path = out / f"quorum-{args.bug}-{args.build}.json"
        cmd = [
            "examples/cluster/quorum_explore.py",
            "--bug",
            args.bug,
            "--build",
            args.build,
        ]
    run([sys.executable, str(repo / cmd[0]), *cmd[1:], "--write-spec", str(path)])
    return path


def explore(
    binary: Path,
    spec: Path,
    args: list,
    env: dict,
    timeout_s: int,
    home: Path,
    report_path: Path,
):
    """Runs one search; returns its report, or None when `timeout` stopped
    it, and keeps the whole report at `report_path`."""
    env = {**os.environ, **env, "REWIND_HOME": str(home)}
    cmd = [
        "timeout",
        str(timeout_s),
        str(binary),
        "cluster",
        "explore",
        str(spec),
        "--json",
        *args,
    ]
    print("+", " ".join(cmd), flush=True)
    started = time.monotonic()
    p = subprocess.run(cmd, env=env, capture_output=True, text=True)
    wall_s = time.monotonic() - started
    if p.returncode == 124:
        return None, wall_s
    # Exit status 1 is "a branch failed", which is what a search looks for.
    if p.returncode not in (0, 1):
        sys.stderr.write(p.stderr[-4000:])
        raise SystemExit(f"explore exited {p.returncode}")
    report_path.parent.mkdir(parents=True, exist_ok=True)
    report_path.write_text(p.stdout, encoding="utf-8")
    return json.loads(p.stdout), wall_s


def summary(mode: str, seed: int, report, wall_s: float) -> dict:
    if report is None:
        return {
            "mode": mode,
            "seed": seed,
            "stopped_at_budget": True,
            "wall_s": round(wall_s, 1),
        }
    fail = report.get("first_failure")
    first_ms = report.get("first_failure_ms")
    if fail is not None and first_ms is None:
        # The baseline's report has no time of first failure; it stops at its
        # first failure, so its whole search is the time to it.
        first_ms = report["elapsed_ms"]
    virtual_ms = sorted(o["cluster_ns"] / 1e6 for o in report.get("outcomes", []))
    return {
        "mode": mode,
        "seed": seed,
        "branches": report["total_branches"],
        "median_run_virtual_ms": (
            round(virtual_ms[len(virtual_ms) // 2]) if virtual_ms else None
        ),
        "elapsed_ms": report["elapsed_ms"],
        "branches_per_sec": round(report["branches_per_sec"], 2),
        "features": report.get("features"),
        "points": report.get("points", report.get("slots")),
        "probes": len(report["probes"]) if "probes" in report else None,
        "corpus": report.get("corpus_size"),
        "first_failure_ms": first_ms if fail is not None else None,
        "first_failure_depth": fail["depth"] if fail is not None else None,
        "errors": report.get("errors"),
        "wall_s": round(wall_s, 1),
    }


def main() -> None:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.add_argument("--workload", choices=["maze", "quorum"], required=True)
    p.add_argument(
        "--bug",
        choices=["none", "lease", "stale-vote", "truncate", "delta-snapshot"],
        default="lease",
        help="the bug planted in quorum's replicas",
    )
    p.add_argument(
        "--build",
        choices=["sancov", "plain"],
        default="sancov",
        help="quorum with its edges counted, or with only its probes",
    )
    p.add_argument(
        "--maze-depth",
        type=int,
        default=12,
        help="the streak that fails the maze's client",
    )
    p.add_argument("--budget-s", type=int, default=300)
    p.add_argument(
        "--max-runs",
        type=int,
        default=1_000_000,
        help="stop each search after this many runs, as well as at the budget",
    )
    p.add_argument(
        "--parallel",
        type=int,
        default=1,
        help="searches to run at once, each with its --jobs workers",
    )
    p.add_argument("--seeds", default="1")
    p.add_argument("--jobs", type=int, default=4)
    p.add_argument("--warm-ms", type=int, default=5)
    p.add_argument(
        "--depth-ms",
        default="1000,2000,3000",
        help="the baseline multiverse's levels, comma-separated",
    )
    p.add_argument("--nemesis", action="store_true")
    p.add_argument(
        "--buggify", action="store_true", help="BUGGIFY in this build's modes"
    )
    p.add_argument("--baseline-rev", default=None)
    p.add_argument(
        "--modes",
        default="guided,flat,multiverse",
        help="comma-separated: guided, flat, multiverse, guided@REV, flat@REV",
    )
    p.add_argument(
        "--sample-ms",
        type=int,
        default=20,
        help="guided mode's coverage sample interval",
    )
    p.add_argument("--work", type=Path, default=REPO / "target" / "explore-bench")
    p.add_argument("--out", type=Path, required=True)
    args = p.parse_args()

    args.work.mkdir(parents=True, exist_ok=True)
    env = guest(args.work / "guest")
    binary = this_build()
    modes = args.modes.split(",")
    baseline = (
        baseline_build(args.baseline_rev, args.work)
        if args.baseline_rev and "multiverse" in modes
        else None
    )
    spec = write_spec(args, args.work)
    # The build and spec of each other revision a mode names.
    at_rev = {}
    for mode in modes:
        _, _, rev = mode.partition("@")
        if rev and rev not in at_rev:
            at_rev[rev] = (
                baseline_build(rev, args.work),
                write_spec(args, args.work / f"spec-{rev}", args.work / f"src-{rev}"),
            )

    common = ["-j", str(args.jobs), "--warm-ms", str(args.warm_ms)]
    if args.nemesis:
        common.append("--nemesis")
    # Each search's whole report, next to the summary.
    reports = args.out.with_suffix("")

    def search(seed: int, mode: str):
        """One search: its summary row, or None for a mode with nothing to run."""
        home = args.work / "home" / f"{mode}-{seed}"
        name, _, rev = mode.partition("@")
        mode_binary, mode_spec = at_rev[rev] if rev else (binary, spec)
        if name in ("guided", "flat"):
            extra = [
                "--mode",
                name,
                "--branches",
                str(args.max_runs),
                "--time-budget",
                str(args.budget_s),
                "--seed",
                str(seed),
            ]
            if args.buggify:
                extra.append("--buggify")
            if name == "guided":
                extra += ["--sample-ms", str(args.sample_ms)]
            # The budget stops new runs; the ones under way finish.
            report, wall = explore(
                mode_binary,
                mode_spec,
                common + extra,
                env,
                args.budget_s + 300,
                home,
                reports / f"{mode}-{seed}.json",
            )
        elif baseline is not None:
            extra = ["--branches", "1000000", "--seed", str(seed)]
            for d in args.depth_ms.split(","):
                extra += ["--depth-ms", d]
            report, wall = explore(
                baseline,
                spec,
                common + extra,
                env,
                args.budget_s,
                home,
                reports / f"{mode}-{seed}.json",
            )
        else:
            return None
        row = summary(mode, seed, report, wall)
        print(json.dumps(row), flush=True)
        return row

    tasks = [(int(seed), mode) for seed in args.seeds.split(",") for mode in modes]
    # Searches at once: each takes --jobs workers of its own, so the host
    # needs about parallel x jobs cores for them not to slow each other.
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.parallel) as pool:
        rows = list(pool.map(lambda t: search(*t), tasks))
    results = [r for r in rows if r is not None]

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(
        json.dumps(
            {
                "workload": args.workload,
                "bug": args.bug if args.workload == "quorum" else None,
                "build": args.build if args.workload == "quorum" else None,
                "budget_s": args.budget_s,
                "jobs": args.jobs,
                "warm_ms": args.warm_ms,
                "nemesis": args.nemesis,
                "buggify": args.buggify,
                "baseline_rev": args.baseline_rev,
                "sample_ms": args.sample_ms,
                "results": results,
            },
            indent=2,
        ),
        encoding="utf-8",
    )
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
