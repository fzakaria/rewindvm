#!/usr/bin/env python3
"""Guest driver for `examples/cluster/foundationdb_explore.py`: a small
read-your-writes workload against unmodified FoundationDB 8.0.1, run under
`rewind cluster explore` with the nemesis partitioning and crashing the
fdbservers.

It configures the database, then writes and reads back keys through
`fdbcli`, and fails if a write `fdbcli` acknowledged reads back as anything
else. Probes mark what the client saw (each outcome class of each kind of
call, retry counts, recoveries after an error) and BUGGIFY sites vary what it
does, so the exploring host can tell runs that saw something new from runs
that saw the same thing again. Neither costs an exit: both are stores into
the node's coverage region.
"""

import subprocess
import sys
import time
from pathlib import Path

pkg_dir = Path("/tmp/rewind_pkg/rewind")
pkg_dir.mkdir(parents=True, exist_ok=True)
for src in sorted(Path("/build").glob("rewind__*.py")):
    dst = pkg_dir / src.name.removeprefix("rewind__")
    dst.write_text(src.read_text(encoding="utf-8"), encoding="utf-8")
sys.path.insert(0, "/tmp/rewind_pkg")

from rewind.guest import buggify, probe  # noqa: E402

CLUSTER_FILE = "/tmp/fdb.cluster"
Path(CLUSTER_FILE).write_text(
    "rewind:test1234@10.0.0.1:4500,10.0.0.2:4500,10.0.0.3:4500\n",
    encoding="utf-8",
)
KEYS = 6


def fdbcli(cmd: str, timeout: int) -> tuple[int, str, str]:
    p = subprocess.run(
        [
            "/usr/local/bin/fdbcli",
            "-C",
            CLUSTER_FILE,
            "--timeout",
            str(timeout),
            "--exec",
            cmd,
        ],
        capture_output=True,
        text=True,
    )
    return p.returncode, p.stdout, p.stderr


def outcome(rc: int, out: str, err: str) -> str:
    """A short class of how an fdbcli call ended, for a probe's name."""
    text = (out + err).lower()
    if rc == 0 and "error" not in text:
        return "ok"
    for word in (
        "timed out",
        "timeout",
        "unreachable",
        "not committed",
        "unknown",
        "locked",
    ):
        if word in text:
            return word.replace(" ", "-")
    return f"rc{rc}"


def set_key(i: int) -> bool:
    """Writes key `i` until fdbcli acknowledges it, up to three tries."""
    for attempt in range(3):
        timeout = 1 if buggify("client-short-timeout") else 3
        rc, out, err = fdbcli(f"writemode on; set k{i} v{i}", timeout)
        cls = outcome(rc, out, err)
        probe(f"set-{cls}")
        if cls == "ok":
            probe(f"set-retries-{attempt}")
            if attempt > 0:
                probe("set-recovered")
            return True
        if not buggify("client-no-backoff"):
            time.sleep(0.2 * (attempt + 1))
    probe("set-gave-up")
    return False


def main() -> int:
    for attempt in range(30):
        rc, out, err = fdbcli("configure new double memory", timeout=5)
        if rc == 0 and ("Database created" in out or "Configuration" in out):
            probe(f"configured-after-{min(attempt, 5)}")
            break
        time.sleep(0.5)
    else:
        probe("configure-failed")
        print(f"configure failed: rc={rc} out={out!r} err={err!r}", flush=True)
        return 1
    print(f"configured at {time.monotonic():.3f}", flush=True)

    acked = []
    for i in range(KEYS):
        if buggify("client-status"):
            rc, out, err = fdbcli("status minimal", 3)
            probe(f"status-{outcome(rc, out, err)}")
        if set_key(i):
            acked.append(i)
        # Room between writes for the nemesis to act in.
        time.sleep(1.0 if buggify("client-pause") else 0.15)

    for i in acked:
        rc, out, err = fdbcli(f"get k{i}", 8)
        cls = outcome(rc, out, err)
        probe(f"get-{cls}")
        if cls == "ok" and f"`k{i}' is `v{i}'" not in out:
            probe("lost-write")
            print(
                f"BUG: acknowledged write k{i}=v{i} read back as {out.strip()!r}",
                flush=True,
            )
            return 1
    probe(f"acked-{len(acked)}")
    print(f"ok: {len(acked)}/{KEYS} writes acknowledged and read back", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
