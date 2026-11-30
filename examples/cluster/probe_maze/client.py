#!/usr/bin/env python3
"""The client of `examples/cluster/probe_maze.py`.

Each round it asks both replicas at once and notes which answered first. The
"bug": if replica 2 wins DEPTH rounds in a row, the client believes a stale
replica and fails. Every round is a fair race, so a run hits the bug with
the chance of a streak of DEPTH heads in ROUNDS coin flips, about 0.4% for
12 in 40. A probe marks each streak length reached, so a coverage-guided
search keeps the run that got furthest and forks it after its streak, where
the next round is again a coin flip: each level costs about two runs rather
than doubling the runs a flat sweep needs.
"""

import socket
import sys
import time
from pathlib import Path

pkg_dir = Path("/tmp/rewind_pkg/rewind")
pkg_dir.mkdir(parents=True, exist_ok=True)
for src in sorted(Path("/build").glob("rewind__*.py")):
    dst = pkg_dir / src.name.removeprefix("rewind__")
    dst.write_text(src.read_text(encoding="utf-8"), encoding="utf-8")
sys.path.insert(0, "/tmp/rewind_pkg")

from rewind.guest import probe  # noqa: E402

ROUNDS = 40
# The streak that fails the client: 12 unless the command line says.
DEPTH = int(sys.argv[1]) if len(sys.argv) > 1 else 12
REPLICAS = [("10.0.0.1", 9000), ("10.0.0.2", 9000)]


def main() -> int:
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(1.0)
    streak = 0
    for rnd in range(ROUNDS):
        msg = f"round-{rnd}".encode()
        for replica in REPLICAS:
            sock.sendto(msg, replica)
        first = None
        for _ in REPLICAS:
            data, peer = sock.recvfrom(64)
            if data.startswith(msg) and first is None:
                first = peer[0]
        probe("round")
        if first == REPLICAS[1][0]:
            streak += 1
            probe(f"streak-{streak}")
        else:
            streak = 0
        if streak >= DEPTH:
            print(
                f"BUG: replica 2 won {DEPTH} rounds in a row at round {rnd}", flush=True
            )
            return 1
        time.sleep(0.005)
    print("ok", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
