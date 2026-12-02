#!/usr/bin/env python3
"""Apple Silicon HVF end-to-end VirtIO v2 and Nested L2 KVM test suite.

Run via `./tools/test-hvf-virtio.sh` (one command, not wired into CI).
Exercises:
  1. L1 HVF VirtIO v2 cluster (nested_kvm=False): virtio-blk volatile vs
     durable writes across crash/restart, virtio-console RX + raw TX,
     virtio-rng determinism & seed divergence, virtio-net, virtio-fs DAX,
     v10 snapshot save/reopen, and replay(machine="every").
  2. L1 HVF standalone (virtio_devices=True): rewind run, replay --machine every,
     cat, files, and interactive shell over virtio-console.
  3. L1 HVF with nested_kvm=True + L2 Nested Rewind matrix: verifies L1's own
     VirtIO devices alongside nested_kvm, L2 standalone (vGICv3 + virtio-console
     + virtio-rng + replay/cat/files/shell), L2 2-node cluster (virtio-blk,
     virtio-console, virtio-rng, virtio-net, virtio-fs + L2 cluster replay),
     plus outer L0 mid-run snapshot/restore equivalence and L0 replay(machine="every").
"""

import asyncio
import json
import os
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO_ROOT / "sdk" / "python"))

from rewind import Cluster

VIRTIO_V2_SCRIPT = REPO_ROOT / "crates" / "rewind-core" / "tests" / "guest" / "virtio_v2_e2e.sh"
GUEST_DIR = Path(__file__).resolve().parent / "guest"


async def wait_for_log(node, needle: str, cluster: Cluster, max_steps: int = 300) -> list[str]:
    for _ in range(max_steps):
        logs = await node.logs()
        if any(needle in line for line in logs):
            return logs
        await cluster.advance(ms=100)
    logs = await node.logs()
    raise AssertionError(f"timed out waiting for {needle!r}; logs:\n" + "\n".join(logs[-40:]))


async def run_l1_virtio_v2_once(
    rewind_bin: str, tag: str, seed: int, snap_path: Path | None
) -> tuple[str, str]:
    script_text = VIRTIO_V2_SCRIPT.read_text()
    peer_text = (GUEST_DIR / "hvf_l1_net_peer.sh").read_text()

    async with Cluster(
        tag,
        seed=seed,
        epoch=1_700_000_000,
        keyframes=True,
        rewind_bin=rewind_bin,
    ) as c:
        n0 = c.add_node(
            "n0",
            ["/bin/sh", "/tmp/virtio_v2_e2e.sh"],
            role="driver",
            ip="10.0.0.1",
            mem_mib=256,
            disk_mib=16,
            disk_mount="",
            files={"/tmp/virtio_v2_e2e.sh": script_text},
        )
        c.add_node(
            "n1",
            ["/bin/sh", "/tmp/hvf_l1_net_peer.sh"],
            role="service",
            ip="10.0.0.2",
            mem_mib=128,
            files={"/tmp/hvf_l1_net_peer.sh": peer_text},
        )
        await c.start()
        await wait_for_log(n0, "READY_FOR_CONSOLE", c)
        await n0.send_input(b"PING-VIRTIO-CONSOLE\n")
        await wait_for_log(n0, "READY_FOR_CRASH", c)

        pre_stats = await n0.disk_stats()
        assert pre_stats["dirty_sectors"] >= 8, f"expected dirty sectors before crash: {pre_stats}"

        if snap_path is not None:
            await c.save_snapshot(str(snap_path), name="pre-crash")

        await n0.crash()
        await n0.restart()
        await n0.wait_exit(timeout_ms=15_000)

        out = "\n".join(await n0.logs())
        assert "VIRTIO_BLK_SIZE=32768" in out, out
        assert "VIRTIO_BLK_SERIAL=rewind-vda" in out, out
        assert "CONSOLE_RX=PING-VIRTIO-CONSOLE" in out, out
        assert "POST_CRASH_PERSISTED=durable-virtio-blk" in out, out
        assert "POST_CRASH_UNFLUSHED=dropped" in out, out

        stats = await n0.disk_stats()
        assert stats["flushes"] >= 1, stats
        assert stats["power_losses"] == 1, stats

        rng_hex = next(
            line.split("=", 1)[1].strip()
            for line in out.splitlines()
            if line.startswith("VIRTIO_RNG_HEX=")
        )
        assert len(rng_hex) == 64, rng_hex

        await c.finish(verdict="passed")
        replay = await c.replay(machine="every")
        assert replay["identical"] is True, replay
        return rng_hex, out


async def test_l1_hvf_virtio_v2(rewind_bin: str) -> None:
    print("=== [Suite 1] L1 HVF VirtIO v2 (blk/console/rng/net/fs + crash + replay) ===")
    with tempfile.TemporaryDirectory(prefix="rewind-hvf-s1-") as td:
        snap_path = Path(td) / "pre-crash.rwcsnap"
        rng1, out1 = await run_l1_virtio_v2_once(rewind_bin, "hvf-v2-s42-a", 42, snap_path)
        rng2, out2 = await run_l1_virtio_v2_once(rewind_bin, "hvf-v2-s42-b", 42, None)
        rng3, _ = await run_l1_virtio_v2_once(rewind_bin, "hvf-v2-s99", 99, None)
        assert rng1 == rng2 and out1 == out2, "L1 HVF virtio-rng/output must be deterministic"
        assert rng1 != rng3, "L1 HVF virtio-rng must differ across seeds"

        # Verify v10 persistent snapshot reopen restores VirtIO v2 state cleanly.
        async with await Cluster.from_snapshot(
            str(snap_path), name="hvf-v2-reopen", keyframes=True, rewind_bin=rewind_bin
        ) as c2:
            n0_reopen = c2.node("n0")
            await n0_reopen.crash()
            await n0_reopen.restart()
            await n0_reopen.wait_exit(timeout_ms=15_000)
            reopen_out = "\n".join(await n0_reopen.logs())
            assert "POST_CRASH_PERSISTED=durable-virtio-blk" in reopen_out, reopen_out
            assert "POST_CRASH_UNFLUSHED=dropped" in reopen_out, reopen_out
            await c2.finish(verdict="passed")
            reopen_replay = await c2.replay(machine="every")
            assert reopen_replay["identical"] is True, reopen_replay
        # Verify blank disk_mib + disk_mount="/data" auto-formats ext4 via
        # bundled /rewind/tools/mke2fs and persists across crash/restart.
        ext4_script = (GUEST_DIR / "hvf_l1_ext4_autoformat.sh").read_text()
        async with Cluster(
            "hvf-mke2fs-autoformat",
            seed=42,
            epoch=1_700_000_000,
            keyframes=True,
            rewind_bin=rewind_bin,
        ) as c_ext4:
            n_ext4 = c_ext4.add_node(
                "n0",
                ["/bin/sh", "/tmp/hvf_l1_ext4_autoformat.sh"],
                role="driver",
                mem_mib=192,
                disk_mib=32,
                disk_mount="/data",
                files={"/tmp/hvf_l1_ext4_autoformat.sh": ext4_script},
            )
            await c_ext4.start()
            await wait_for_log(n_ext4, "READY_FOR_DISK_EIO", c_ext4)
            await n_ext4.set_disk_faults(seed=177, io_error_ppm=1_000_000)
            await n_ext4.send_input(b"GO_EIO\n")
            await wait_for_log(n_ext4, "DISK_EIO_OBSERVED", c_ext4)
            await n_ext4.set_disk_faults(seed=177, io_error_ppm=0)
            await n_ext4.send_input(b"GO_CLEAR\n")
            await wait_for_log(n_ext4, "READY_FOR_EXT4_CRASH", c_ext4)
            await n_ext4.crash()
            await n_ext4.restart()
            await n_ext4.wait_exit(timeout_ms=15_000)
            ext4_out = "\n".join(await n_ext4.logs())
            assert "POST_CRASH_EXT4=ext4-ok" in ext4_out, ext4_out
            ext4_stats = await n_ext4.disk_stats()
            assert ext4_stats["io_errors_injected"] >= 1, ext4_stats
            await c_ext4.finish(verdict="passed")
            ext4_replay = await c_ext4.replay(machine="every")
            assert ext4_replay["identical"] is True, ext4_replay
    print("Suite 1 PASSED")


def test_l1_hvf_standalone(rewind_bin: str, busybox_erofs: Path) -> None:
    print("=== [Suite 2] L1 HVF Standalone (virtio-console/rng + replay/cat/files/shell) ===")
    with tempfile.TemporaryDirectory(prefix="rewind-hvf-s2-") as td:
        env = dict(os.environ, REWIND_HOME=td)
        subprocess.run(
            [
                rewind_bin,
                "run",
                "--root",
                str(busybox_erofs),
                "--name",
                "hvf-standalone",
                "--",
                "/bin/sh",
                "-c",
                "set -eu; test -c /dev/hvc0; test -c /dev/hwrng; echo hello-hvf > /tmp/probe.txt; echo HVF_S2_OK",
            ],
            env=env,
            check=True,
        )
        run_id = next((Path(td) / "runs").iterdir()).name
        manifest = json.loads((Path(td) / "runs" / run_id / "manifest.json").read_text())
        assert manifest["spec"]["virtio_devices"] is True, manifest["spec"]
        steps = str(manifest["outcome"]["step"])

        subprocess.run([rewind_bin, "replay", run_id, "--machine", "every"], env=env, check=True)
        cat_out = subprocess.check_output(
            [rewind_bin, "cat", run_id, steps, "/tmp/probe.txt"], env=env, text=True
        ).strip()
        assert cat_out == "hello-hvf", cat_out

        files_out = subprocess.check_output(
            [rewind_bin, "files", run_id, steps, "/tmp"], env=env, text=True
        )
        assert "probe.txt" in files_out, files_out

        shell_out = subprocess.check_output(
            [rewind_bin, "shell", run_id, steps],
            input="cat /tmp/probe.txt\necho HVF_S2_SHELL_OK\nexit\n",
            env=env,
            text=True,
        )
        assert "hello-hvf" in shell_out and "HVF_S2_SHELL_OK" in shell_out, shell_out
    print("Suite 2 PASSED")


def build_nested_payload_tar(
    out_path: Path, linux_rewind: Path, kernel: Path, initrd: Path, busybox_erofs: Path
) -> None:
    with tarfile.open(out_path, "w") as tf:
        tf.add(linux_rewind, arcname="rewind")
        tf.add(kernel, arcname="Image")
        tf.add(initrd, arcname="initrd")
        tf.add(busybox_erofs, arcname="busybox.erofs")
    size = out_path.stat().st_size
    pad = (4096 - (size % 4096)) % 4096
    if pad:
        with out_path.open("ab") as f:
            f.write(b"\x00" * pad)


async def test_nested_l2_virtio_matrix(
    rewind_bin: str, linux_rewind: Path, kernel: Path, initrd: Path, busybox_erofs: Path
) -> None:
    print("=== [Suite 3] L1 HVF (nested_kvm=True) + L2 Nested Rewind VirtIO Matrix ===")
    with tempfile.TemporaryDirectory(prefix="rewind-hvf-s3-") as td:
        payload_tar = Path(td) / "nested-payload.tar"
        build_nested_payload_tar(payload_tar, linux_rewind, kernel, initrd, busybox_erofs)

        l2_cluster_spec = json.loads((GUEST_DIR / "l2_cluster.json").read_text())
        node_scripts = {
            "a": ("/tmp/l2_cluster_node_a.sh", (GUEST_DIR / "l2_cluster_node_a.sh").read_text()),
            "b": ("/tmp/l2_cluster_node_b.sh", (GUEST_DIR / "l2_cluster_node_b.sh").read_text()),
        }
        for node_cfg in l2_cluster_spec["nodes"]:
            script_path, script_text = node_scripts[node_cfg["name"]]
            node_cfg["files"] = [{"path": script_path, "contents": script_text}]

        files = {
            "/tmp/nested_l2_virtio_matrix.sh": (GUEST_DIR / "nested_l2_virtio_matrix.sh").read_text(),
            "/tmp/l2_cluster.json": json.dumps(l2_cluster_spec, indent=2),
        }
        peer_text = (GUEST_DIR / "hvf_l1_net_peer.sh").read_text()

        async with Cluster(
            "nested-l2-virtio-matrix",
            seed=42,
            epoch=1_700_000_000,
            keyframes=True,
            rewind_bin=rewind_bin,
        ) as c:
            n0 = c.add_node(
                "n0",
                ["/bin/sh", "/tmp/nested_l2_virtio_matrix.sh"],
                role="driver",
                ip="10.0.0.1",
                mem_mib=1024,
                nested_kvm=True,
                disk_image=str(payload_tar),
                disk_mount="",
                files=files,
            )
            c.add_node(
                "n1",
                ["/bin/sh", "/tmp/hvf_l1_net_peer.sh"],
                role="service",
                ip="10.0.0.2",
                mem_mib=128,
                files={"/tmp/hvf_l1_net_peer.sh": peer_text},
            )
            await c.start()
            await c.advance(ms=800)
            snap = await c.snapshot("mid-nested-l2")

            await n0.wait_exit(timeout_ms=180_000)
            out1 = await n0.logs()
            joined1 = "\n".join(out1)
            for marker in (
                "L1_NESTED_DEVICES_OK",
                "L2_STANDALONE_RUN_OK",
                "L2_STANDALONE_ALL_OK",
                "L2_CLUSTER_NODE_A_OK",
                "L2_CLUSTER_ALL_OK",
                "NESTED_L2_VIRTIO_MATRIX_OK",
            ):
                assert marker in joined1, f"missing {marker} in L1+L2 output:\n{joined1[-4000:]}"

            await c.restore(snap)
            await n0.wait_exit(timeout_ms=180_000)
            out2 = await n0.logs()
            assert out1 == out2, "mid-nested-l2 L0 snapshot/restore output mismatch"

            await c.finish(verdict="passed")
            replay = await c.replay(machine="every")
            assert replay["identical"] is True, replay
    print("Suite 3 PASSED")


async def main() -> None:
    rewind_bin = os.environ["REWIND_BIN"]
    kernel = Path(os.environ["REWIND_KERNEL"])
    initrd = Path(os.environ["REWIND_INITRD"])
    busybox_erofs = Path(os.environ["REWIND_TEST_EROFS"])
    linux_rewind = Path(os.environ["REWIND_LINUX_BIN"])

    await test_l1_hvf_virtio_v2(rewind_bin)
    test_l1_hvf_standalone(rewind_bin, busybox_erofs)
    await test_nested_l2_virtio_matrix(rewind_bin, linux_rewind, kernel, initrd, busybox_erofs)
    print("ALL HVF + NESTED L2 VIRTIO SUITES PASSED")


if __name__ == "__main__":
    asyncio.run(main())
