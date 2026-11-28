#!/usr/bin/env python3
"""Boot an unmodified stock ARM64 Linux kernel inside /dev/kvm on Apple Silicon HVF.

Demonstrates nested KVM determinism in Rewind VM:
  1. Boots an L1 Rewind VM at EL2h with HVF's platform GICv3 (`nested_kvm=True`).
  2. Inside L1, `l2_vmm` opens `/dev/kvm` and loads an unmodified stock ARM64
     Linux `Image` + busybox `initrd` with a completely standard ARM64 DT
     (L1 KVM's stage-2 executable-page rewriter handles `CNTV* -> CNTP*`,
     `MSR DAIF -> HVC`, and timer PPI routing transparently), booting L2 cleanly
     to `L2_DONE_OK` + `poweroff -f`.
  3. Verifies bit-for-bit replay (`c.replay(machine="every")`) and mid-L2 live
     `snapshot()` / `restore()` equivalence.

Usage:
    REWIND_KERNEL=target/arm64-guest/Image-nested \\
    REWIND_INITRD=target/arm64-guest/initrd \\
    uv run --directory sdk/python python ../../examples/cluster/nested_kvm_hvf.py
"""

import asyncio
import json
import os
import sys
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "sdk" / "python"))

from rewind import Cluster

DEFAULT_IMAGE = REPO_ROOT / "target" / "arm64-erofs" / "nested-l2.erofs"
DEFAULT_BIN = REPO_ROOT / "target" / "release" / "rewind"
L2_CMD = ["/usr/local/bin/l2_vmm", "/opt/l2/Image", "/opt/l2/initrd.cpio", "128"]


async def main() -> None:
    image = os.environ.get("REWIND_NESTED_IMAGE", str(DEFAULT_IMAGE))
    rewind_bin = os.environ.get("REWIND_BIN") or (
        str(DEFAULT_BIN) if DEFAULT_BIN.exists() else "rewind"
    )

    async with Cluster(
        "nested-kvm-hvf-demo",
        seed=42,
        epoch=1700000000,
        keyframes=True,
        rewind_bin=rewind_bin,
    ) as c:
        n1 = c.add_node(
            "n1",
            L2_CMD,
            role="driver",
            root=image,
            mem_mib=512,
            nested_kvm=True,
        )
        t0 = time.monotonic()
        await c.start()
        await c.advance(ms=600)
        snap = await c.snapshot("mid-l2-boot")

        await n1.wait_exit(timeout_ms=30_000)
        out1 = await n1.logs()
        wall_s = time.monotonic() - t0

        await c.restore(snap)
        await n1.wait_exit(timeout_ms=30_000)
        out2 = await n1.logs()

        assert any("L2_DONE_OK" in line for line in out1), out1[-10:]
        assert out1 == out2, "mid-L2 snapshot/restore output mismatch"

        run = await c.finish(verdict="passed")
        replay = await c.replay(machine="every")
        assert replay["identical"] is True, replay

        print(
            json.dumps(
                {
                    "id": run["id"],
                    "trace_hash": run["trace_hash"],
                    "wall_s": round(wall_s, 2),
                    "snapshot_restore_identical": out1 == out2,
                    "replay_identical": replay["identical"],
                    "keyframes_compared": replay["keyframes_compared"],
                    "l2_tail": out1[-6:],
                },
                indent=2,
            )
        )


if __name__ == "__main__":
    asyncio.run(main())
