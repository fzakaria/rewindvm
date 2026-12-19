"""Unit and end-to-end Python SDK tests for Cluster.wait_probe and
NodeHandle.wait_probe over `rewind cluster serve`.

The unit tests run anywhere with `grpclib` + `protobuf`; the live KVM test
runs when `/dev/kvm`, `REWIND_BIN`, `REWIND_KERNEL`, `REWIND_INITRD`, and a
C compiler (`cc`) are available.
"""

import asyncio
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))


def _e2e_prereqs():
    if not os.path.exists("/dev/kvm"):
        return None
    rewind_bin = os.environ.get("REWIND_BIN")
    kernel = os.environ.get("REWIND_KERNEL")
    initrd = os.environ.get("REWIND_INITRD")
    cc = os.environ.get("CC") or shutil.which("cc")
    if not (rewind_bin and kernel and initrd and cc):
        return None
    if not (
        os.path.isfile(rewind_bin)
        and os.path.isfile(kernel)
        and os.path.isfile(initrd)
    ):
        return None
    return rewind_bin, cc


class _FakeGrpc:
    def __init__(self, reply_payload: dict) -> None:
        self.reply_payload = reply_payload
        self.requests = []

    async def invoke(self, fn):
        class _Stub:
            def __init__(self, outer):
                self._outer = outer

            async def WaitProbe(self, req):
                self._outer.requests.append(req)
                from rewind._proto import cluster_pb2

                return cluster_pb2.JsonResponse(
                    json=json.dumps(self._outer.reply_payload)
                )

        return await fn(_Stub(self))


class WaitProbeUnitTest(unittest.TestCase):
    def test_wait_probe_request_and_event_parsing(self) -> None:
        from rewind import Cluster, ProbeEvent

        fake = _FakeGrpc(
            {
                "matched": True,
                "probe": {
                    "name": "wal.before_fsync",
                    "node": "leader",
                    "hits": 2,
                    "node_hits": {"leader": 2},
                    "cluster_ns": 125_000_000,
                    "cluster_step": 17,
                },
                "cluster_ns": 125_000_000,
                "cluster_step": 17,
            }
        )
        c = Cluster("unit")
        c._grpc = fake

        ev = asyncio.run(
            c.node("leader").wait_probe(
                "wal.before_fsync",
                min_hits=2,
                timeout_ms=5000,
                from_start=True,
                detect_deadlock=False,
            )
        )
        self.assertIsInstance(ev, ProbeEvent)
        assert ev is not None
        self.assertEqual(ev.name, "wal.before_fsync")
        self.assertEqual(ev.node, "leader")
        self.assertEqual(ev.hits, 2)
        self.assertEqual(ev.node_hits, {"leader": 2})
        self.assertEqual(ev.cluster_ns, 125_000_000)
        self.assertEqual(ev.cluster_step, 17)
        self.assertAlmostEqual(ev.ms, 125.0)

        self.assertEqual(len(fake.requests), 1)
        req = fake.requests[0]
        self.assertEqual(req.name, "wal.before_fsync")
        self.assertEqual(req.node, "leader")
        self.assertEqual(req.min_hits, 2)
        self.assertEqual(req.timeout_ms, 5000)
        self.assertTrue(req.from_start)
        self.assertFalse(req.detect_deadlock)

    def test_wait_probe_timeout_and_deadlock_handling(self) -> None:
        from rewind import Cluster, DeadlockError

        c = Cluster("unit-timeout")
        c._grpc = _FakeGrpc(
            {
                "matched": False,
                "probe": None,
                "cluster_ns": 500_000_000,
                "cluster_step": 9,
            }
        )
        self.assertIsNone(
            asyncio.run(c.wait_probe("never.hit", timeout_ms=500, check=False))
        )
        with self.assertRaises(AssertionError):
            asyncio.run(c.wait_probe("never.hit", timeout_ms=500, check=True))

        c._grpc = _FakeGrpc(
            {
                "matched": False,
                "probe": None,
                "cluster_ns": 500_000_000,
                "cluster_step": 9,
                "deadlock": {
                    "kind": "stalled",
                    "message": "all live nodes idle",
                    "cluster_ns": 500_000_000,
                    "cluster_step": 9,
                },
            }
        )
        with self.assertRaises(DeadlockError):
            asyncio.run(c.wait_probe("never.hit", timeout_ms=500, check=True))


class WaitProbeE2ETest(unittest.TestCase):
    def test_wait_probe_aims_crash_and_replays_over_grpc(self) -> None:
        prereqs = _e2e_prereqs()
        if prereqs is None:
            self.skipTest(
                "requires /dev/kvm, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD, and cc"
            )
        rewind_bin, cc = prereqs
        repo_root = Path(__file__).resolve().parents[3]
        guest_src = repo_root / "crates/rewind-core/tests/guest/cov_probes.c"
        sdk_c = repo_root / "sdk/c"

        from rewind import Cluster, ClusterError

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="rewind-sdk-wait-probe-") as tmp:
                tmp_path = Path(tmp)
                root_dir = tmp_path / "root"
                root_dir.mkdir()
                subprocess.run(
                    [
                        cc,
                        "-static",
                        "-O2",
                        "-o",
                        str(root_dir / "cov_probes"),
                        "-I",
                        str(sdk_c),
                        str(guest_src),
                    ],
                    check=True,
                )

                prev_home = os.environ.get("REWIND_HOME")
                os.environ["REWIND_HOME"] = str(tmp_path / "home")
                try:
                    c = Cluster(
                        "sdk-wait-probe",
                        mem_mib=128,
                        cores=1,
                        stop_when="driver",
                        max_virtual_ms=10_000,
                        seed=11,
                        epoch=1_700_000_000,
                        keyframes=True,
                        rewind_bin=rewind_bin,
                    )
                    c.add_node(
                        "n1",
                        ip="10.0.0.1",
                        role="driver",
                        root=str(root_dir),
                        command=["/cov_probes", "phases"],
                    )

                    async with c:
                        await c.start()

                        # Invalid request fails cleanly and preserves live session.
                        with self.assertRaises(ClusterError):
                            await c.wait_probe("", timeout_ms=500)
                        with self.assertRaises(ClusterError):
                            await c.wait_probe("phase-a", min_hits=0, timeout_ms=500)

                        hit1 = await c.node("n1").wait_probe(
                            "phase-a", timeout_ms=5000
                        )
                        assert hit1 is not None
                        self.assertEqual(hit1.name, "phase-a")
                        self.assertEqual(hit1.node, "n1")
                        self.assertEqual(hit1.hits, 1)
                        probes_now = await c.probes()
                        self.assertEqual(probes_now.get("phase-a"), 1)
                        self.assertNotIn("phase-b", probes_now)

                        # Aim a crash + restart right at phase-a and wait for the next hit.
                        await c.node("n1").crash()
                        await c.node("n1").restart()
                        hit2 = await c.node("n1").wait_probe(
                            "phase-a", timeout_ms=5000
                        )
                        assert hit2 is not None
                        self.assertEqual(hit2.hits, 2)

                        hit3 = await c.wait_probe(
                            "phase-c", min_hits=1, timeout_ms=5000
                        )
                        assert hit3 is not None
                        self.assertEqual(hit3.name, "phase-c")
                        self.assertEqual(hit3.hits, 1)

                        summary = await c.finish()
                        replayed = await c.replay(summary["id"], machine="every")
                        self.assertTrue(
                            replayed["identical"],
                            f"replay diverged: {replayed!r}",
                        )
                finally:
                    if prev_home is None:
                        os.environ.pop("REWIND_HOME", None)
                    else:
                        os.environ["REWIND_HOME"] = prev_home

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
