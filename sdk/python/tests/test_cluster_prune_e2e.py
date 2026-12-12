"""Unit and end-to-end Python SDK tests for Cluster.prune() and unreadable
Cluster.remove() over `rewind cluster serve`.
"""

import asyncio
from datetime import timedelta
import json
import os
from pathlib import Path
import struct
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))


def _find_rewind_bin() -> str | None:
    env = os.environ.get("REWIND_BIN")
    if env and os.path.isfile(env):
        return env
    repo_root = Path(__file__).resolve().parents[3]
    for rel in ("target/debug/rewind", "target/release/rewind"):
        candidate = repo_root / rel
        if candidate.is_file():
            return str(candidate)
    return None


def _minimal_cluster_manifest(
    cluster_id: str,
    name: str,
    created: int,
    verdict: object = None,
    version: int = 1,
) -> dict:
    if verdict is None:
        verdict = {"state": "passed"}
    return {
        "version": version,
        "id": cluster_id,
        "name": name,
        "created": created,
        "spec_source": "{}",
        "seed": 0,
        "schedule": 0,
        "fault_window_from_ns": 0,
        "fault_window_until_ns": 18446744073709551615,
        "epoch": 1_700_000_000,
        "cpu": "v3",
        "clock": "exits",
        "stop_when": "all",
        "max_virtual_ns": 1_000_000_000,
        "stop_at_step": None,
        "slice_ns": 1_000_000,
        "network_json": {
            "buggify_enabled": False,
            "control_ip": [10, 0, 0, 254],
            "control_nodes": [{"ip": "10.0.0.2", "name": "n0"}],
            "drop_ppm": 0,
            "duplicate_ppm": 0,
            "fault_window": {"end": 18446744073709551615, "start": 0},
            "faults": [],
            "jitter_ns": 0,
            "latency_ns": 1_000_000,
            "links": [],
            "nemesis": None,
            "node_count": 1,
            "seed": 0,
        },
        "nodes": [
            {
                "name": "n0",
                "ip": "10.0.0.2",
                "mac": [2, 0, 0, 0, 0, 1],
                "role": "service",
                "zone": None,
                "rack": None,
                "dc": None,
                "clock_skew_ns": 0,
                "clock_drift_ppm": 0,
                "display": False,
                "display_width": None,
                "display_height": None,
                "disk_mib": None,
                "disk_image": None,
                "disk_image_hash": None,
                "disk_mount": None,
                "nested_kvm": False,
                "x86_nested_kvm": False,
                "coverage": False,
                "virtio_devices": False,
                "virtio_devices_v2": False,
                "fast_cluster_exits": False,
                "spec": {
                    "kernel": "/dev/null",
                    "initrd": "/dev/null",
                    "kernel_debug": None,
                    "image": None,
                    "image_hash": None,
                    "mem_mib": 64,
                    "cores": 1,
                    "seed": 0,
                    "epoch": 1_700_000_000,
                    "quantum": 5000,
                    "schedule": 0,
                    "schedule_from": 0,
                    "schedule_until": 18446744073709551615,
                    "inherited_schedules": [],
                    "reseeds": [],
                    "cpu": "v3",
                    "clock": "exits",
                    "preemption": "at_exits",
                    "extras": "reserved",
                    "cmdline": "panic=-1 rdinit=/init",
                    "job": {
                        "program": None,
                        "argv": ["/bin/true"],
                        "env": [],
                        "cwd": "/",
                        "uid": 0,
                        "gid": 0,
                        "hostname": "n0",
                        "root": "initramfs",
                        "files": [],
                        "outputs": [],
                        "output": "plain",
                        "net": None,
                    },
                },
            }
        ],
        "parent": None,
        "outcome": None,
        "verdict": verdict,
        "trace_hash": None,
        "recorded_by": "0.18.0 (test)",
    }


class ClusterPruneSdkTest(unittest.TestCase):
    def test_parse_duration_secs(self) -> None:
        from rewind.cluster import _parse_duration_secs

        self.assertEqual(_parse_duration_secs("30s"), 30)
        self.assertEqual(_parse_duration_secs("15m"), 900)
        self.assertEqual(_parse_duration_secs("24h"), 86_400)
        self.assertEqual(_parse_duration_secs("7d"), 7 * 86_400)
        self.assertEqual(_parse_duration_secs("2w"), 14 * 86_400)
        self.assertEqual(_parse_duration_secs("1d12h"), 36 * 3600)
        self.assertEqual(_parse_duration_secs(timedelta(hours=2)), 7200)
        self.assertEqual(_parse_duration_secs(120), 120)

        for bad in ("", "0s", "7x", "12", "-5d", 0, -1, True, timedelta(0)):
            with self.assertRaises(ValueError, msg=f"expected ValueError for {bad!r}"):
                _parse_duration_secs(bad)

    def test_prune_and_remove_unreadable_end_to_end(self) -> None:
        rewind_bin = _find_rewind_bin()
        if rewind_bin is None:
            self.skipTest("requires built rewind binary or REWIND_BIN")

        from rewind import Cluster

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="rewind-sdk-prune-") as tmp:
                clusters_dir = Path(tmp) / "clusters"
                clusters_dir.mkdir(parents=True, exist_ok=True)
                now = int(time.time())

                def write_cluster(cid: str, name: str, created: int, verdict=None, version=1) -> Path:
                    cdir = clusters_dir / cid
                    cdir.mkdir(parents=True, exist_ok=True)
                    manifest = _minimal_cluster_manifest(cid, name, created, verdict, version)
                    (cdir / "cluster.json").write_text(json.dumps(manifest))
                    return cdir

                # Valid clusters.
                keep_new = write_cluster("1000000000000001", "app", now - 60)
                old_app = write_cluster("1000000000000002", "app", now - 10 * 86_400)
                fail_run = write_cluster(
                    "1000000000000003",
                    "other",
                    now - 3600,
                    verdict={"state": "failed", "reasons": ["boom"]},
                )

                # Invalid clusters: missing manifest, legacy v2 .ckf.
                no_manifest = clusters_dir / "2000000000000001"
                no_manifest.mkdir(parents=True, exist_ok=True)
                (no_manifest / "network.bin").write_bytes(b"partial")

                no_manifest_for_rm = clusters_dir / "2000000000000009"
                no_manifest_for_rm.mkdir(parents=True, exist_ok=True)

                legacy_v2 = write_cluster("2000000000000002", "legacy", now - 20 * 86_400)
                kf_dir = legacy_v2 / "keyframes"
                kf_dir.mkdir(parents=True, exist_ok=True)
                (kf_dir / "0000000000000001.ckf").write_bytes(
                    b"rwckeyf\x00" + struct.pack("<I", 2) + b"\x00" * 8
                )

                # Newer format v99 cluster (must be protected from --invalid).
                newer_v99 = write_cluster("3000000000000001", "future", now - 30)
                kf99 = newer_v99 / "keyframes"
                kf99.mkdir(parents=True, exist_ok=True)
                (kf99 / "0000000000000001.ckf").write_bytes(
                    b"rwckeyf\x00" + struct.pack("<I", 99) + b"\x00" * 8
                )

                prev_home = os.environ.get("REWIND_HOME")
                prev_kernel = os.environ.get("REWIND_KERNEL")
                prev_initrd = os.environ.get("REWIND_INITRD")
                os.environ["REWIND_HOME"] = tmp
                if not prev_kernel:
                    dummy_kernel = Path(tmp) / "dummy-kernel"
                    dummy_kernel.write_bytes(b"")
                    os.environ["REWIND_KERNEL"] = str(dummy_kernel)
                if not prev_initrd:
                    dummy_initrd = Path(tmp) / "dummy-initrd"
                    dummy_initrd.write_bytes(b"")
                    os.environ["REWIND_INITRD"] = str(dummy_initrd)
                try:
                    c = Cluster("sdk-prune-test", rewind_bin=rewind_bin)
                    async with c:
                        # 1. Remove an unreadable (manifest-less) cluster directly by prefix.
                        removed_ids = await c.remove("2000000000000009")
                        self.assertEqual(removed_ids, ["2000000000000009"])
                        self.assertFalse(no_manifest_for_rm.exists())

                        # 2. Dry-run prune(invalid=True) detects missing manifest + legacy v2
                        #    and skips newer v99.
                        dry = await c.prune(invalid=True, dry_run=True)
                        self.assertTrue(dry["dry_run"])
                        self.assertEqual(
                            [r["id"] for r in dry["removed"]],
                            ["2000000000000001", "2000000000000002"],
                        )
                        self.assertEqual(
                            [s["id"] for s in dry["skipped_newer"]],
                            ["3000000000000001"],
                        )
                        self.assertTrue(no_manifest.exists())
                        self.assertTrue(legacy_v2.exists())
                        self.assertTrue(newer_v99.exists())

                        # 3. Actual prune(invalid=True) deletes invalid clusters, protects v99.
                        actual = await c.prune(invalid=True)
                        self.assertFalse(actual["dry_run"])
                        self.assertEqual(len(actual["removed"]), 2)
                        self.assertFalse(no_manifest.exists())
                        self.assertFalse(legacy_v2.exists())
                        self.assertTrue(newer_v99.exists())

                        # 4. Prune by name + keep + older_than.
                        app_prune = await c.prune(name="app", keep=1, older_than="5d")
                        self.assertEqual(
                            [r["id"] for r in app_prune["removed"]],
                            ["1000000000000002"],
                        )
                        self.assertTrue(keep_new.exists())
                        self.assertFalse(old_app.exists())

                        # 5. Prune by verdict.
                        fail_prune = await c.prune(verdict="failed")
                        self.assertEqual(
                            [r["id"] for r in fail_prune["removed"]],
                            ["1000000000000003"],
                        )
                        self.assertFalse(fail_run.exists())
                        self.assertTrue(keep_new.exists())
                finally:
                    for key, prev in (
                        ("REWIND_HOME", prev_home),
                        ("REWIND_KERNEL", prev_kernel),
                        ("REWIND_INITRD", prev_initrd),
                    ):
                        if prev is None:
                            os.environ.pop(key, None)
                        else:
                            os.environ[key] = prev

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
