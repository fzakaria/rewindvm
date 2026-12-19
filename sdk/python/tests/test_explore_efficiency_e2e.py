import asyncio
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from tests.test_cluster_paths import _import_cluster


def _e2e_prereqs():
    if not os.path.exists("/dev/kvm"):
        return None
    rewind_bin = os.environ.get("REWIND_BIN")
    kernel = os.environ.get("REWIND_KERNEL")
    initrd = os.environ.get("REWIND_INITRD")
    if not (rewind_bin and kernel and initrd):
        return None
    if not (os.path.isfile(rewind_bin) and os.path.isfile(kernel) and os.path.isfile(initrd)):
        return None
    return rewind_bin


class ExploreEfficiencyUnitTests(unittest.TestCase):
    def setUp(self) -> None:
        self.cluster_mod, self._saved = _import_cluster()
        if self._saved is not None:
            self.addCleanup(self._restore_modules)

    def _restore_modules(self) -> None:
        assert self._saved is not None
        for name, prev in self._saved.items():
            if prev is None:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = prev

    def test_explore_forwards_signal_and_circuit_breaker_params(self) -> None:
        captured: dict[str, object] = {}

        class _FakeStub:
            async def Explore(self, req):
                captured["params"] = json.loads(req.params_json)
                return SimpleNamespace(
                    json=json.dumps(
                        {
                            "ok": True,
                            "warm_until_signal": "ready",
                            "aborted_reason": "systematic failure",
                        }
                    )
                )

        class _FakeGrpc:
            is_local_target = True

            async def invoke(self, fn):
                return await fn(_FakeStub())

        c = self.cluster_mod.Cluster.__new__(self.cluster_mod.Cluster)
        c._grpc = _FakeGrpc()
        c._seed = 0
        c._epoch = None
        report = asyncio.run(
            c.explore(
                spec_path="cluster.json",
                warm_until_signal="ready",
                max_failure_groups=2,
                abort_on_systematic_failure=False,
            )
        )
        self.assertEqual(report["warm_until_signal"], "ready")
        params = captured["params"]
        assert isinstance(params, dict)
        self.assertEqual(params["warm_until_signal"], "ready")
        self.assertEqual(params["max_failure_groups"], 2)
        self.assertFalse(params["abort_on_systematic_failure"])


class ExploreEfficiencyE2ETest(unittest.TestCase):
    def test_warm_until_signal_and_systematic_failure_abort(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest("requires /dev/kvm, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD")

        from rewind import Cluster

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="rewind-sdk-eff-") as tmp:
                prev_home = os.environ.get("REWIND_HOME")
                os.environ["REWIND_HOME"] = tmp
                try:
                    # 1. Passing cluster warmed via warm_until_signal="ready"
                    c = Cluster(
                        "sig-warm-pass",
                        mem_mib=128,
                        cores=1,
                        max_virtual_ms=2_000,
                        stop_when="driver",
                        seed=7,
                        epoch=1_700_000_000,
                        rewind_bin=rewind_bin,
                    )
                    c.add_node(
                        "driver",
                        ip="10.0.0.1",
                        role="driver",
                        command=[
                            "/bin/sh",
                            "-c",
                            "sleep 0.1 && wget -qO- http://rewind/signal/ready >/dev/null && sleep 0.1",
                        ],
                    )
                    async with c:
                        report = await c.explore(
                            mode="flat",
                            branches=4,
                            jobs=2,
                            warm_until_signal="ready",
                            quiesce_ms=200,
                            warm_cache=True,
                        )
                    self.assertEqual(report["warm_until_signal"], "ready")
                    self.assertGreater(report["warm_ms"], 0)
                    self.assertEqual(report["passed"], 4)
                    self.assertEqual(report["failed"], 0)
                    self.assertIsNone(report.get("aborted_reason"))

                    # 2. Systematic failing harness aborts early (< 24 branches),
                    #    skips minimization, and records a bit-for-bit replayable failure.
                    c2 = Cluster(
                        "sig-warm-sysfail",
                        mem_mib=128,
                        cores=1,
                        max_virtual_ms=2_000,
                        stop_when="driver",
                        seed=7,
                        epoch=1_700_000_000,
                        rewind_bin=rewind_bin,
                    )
                    c2.add_node(
                        "driver",
                        ip="10.0.0.1",
                        role="driver",
                        command=[
                            "/bin/sh",
                            "-c",
                            "sleep 0.1 && wget -qO- http://rewind/signal/ready >/dev/null && sleep 0.1 && exit 2",
                        ],
                    )
                    async with c2:
                        fail_report = await c2.explore(
                            mode="flat",
                            branches=24,
                            jobs=2,
                            warm_until_signal="ready",
                            all=True,
                            record_failure=True,
                            minimize=True,
                            abort_on_systematic_failure=True,
                        )
                    self.assertLess(fail_report["total_branches"], 24)
                    self.assertGreaterEqual(fail_report["total_branches"], 10)
                    self.assertIn("systematic failure", fail_report.get("aborted_reason", ""))
                    self.assertIsNone(fail_report.get("minimized_failure"))
                    rec_id = fail_report.get("recorded_run_id")
                    self.assertTrue(rec_id, f"expected recorded_run_id in {fail_report}")
                    replay = subprocess.run(
                        [rewind_bin, "cluster", "replay", rec_id, "--machine", "every"],
                        env={**os.environ, "REWIND_HOME": tmp},
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(
                        replay.returncode,
                        0,
                        f"replay of signal-warmed failure failed:\nstdout={replay.stdout}\nstderr={replay.stderr}",
                    )
                finally:
                    if prev_home is None:
                        os.environ.pop("REWIND_HOME", None)
                    else:
                        os.environ["REWIND_HOME"] = prev_home

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
