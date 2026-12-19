import asyncio
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from rewind.types import Nemesis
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


class NemesisAndQuiesceUnitTests(unittest.TestCase):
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

    def test_nemesis_to_dict_omits_zero_new_fields_for_legacy_hash_compat(self) -> None:
        nem = Nemesis(
            tick_ms=50,
            partition_prob_ppm=100_000,
            heal_prob_ppm=200_000,
            crash_prob_ppm=10_000,
            restart_prob_ppm=150_000,
            max_crashed=1,
            protect_nodes=["driver"],
        )
        d = nem.to_dict()
        self.assertNotIn("asymmetric_partition_prob_ppm", d)
        self.assertNotIn("clock_step_prob_ppm", d)
        self.assertNotIn("max_clock_step_ms", d)
        self.assertNotIn("clock_drift_prob_ppm", d)
        self.assertNotIn("max_clock_drift_ppm", d)

    def test_nemesis_to_dict_emits_nonzero_clock_and_asymmetric_fields(self) -> None:
        nem = Nemesis(
            tick_ms=25,
            asymmetric_partition_prob_ppm=40_000,
            clock_step_prob_ppm=15_000,
            max_clock_step_ms=250,
            clock_drift_prob_ppm=20_000,
            max_clock_drift_ppm=1_500,
            protect_nodes=["driver"],
        )
        d = nem.to_dict()
        self.assertEqual(d["asymmetric_partition_prob_ppm"], 40_000)
        self.assertEqual(d["clock_step_prob_ppm"], 15_000)
        self.assertEqual(d["max_clock_step_ms"], 250)
        self.assertEqual(d["clock_drift_prob_ppm"], 20_000)
        self.assertEqual(d["max_clock_drift_ppm"], 1_500)

    def test_explore_forwards_quiesce_ms_in_params(self) -> None:
        captured: dict[str, object] = {}

        class _FakeStub:
            async def Explore(self, req):
                captured["params"] = json.loads(req.params_json)
                return SimpleNamespace(json=json.dumps({"ok": True, "quiesce_ms": 2_000}))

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
                warm_ms=500,
                quiesce_ms=2_000,
            )
        )
        self.assertEqual(report["quiesce_ms"], 2_000)
        params = captured["params"]
        assert isinstance(params, dict)
        self.assertEqual(params["quiesce_ms"], 2_000)
        self.assertEqual(params["warm_ms"], 500)


class NemesisAndQuiesceE2ETest(unittest.TestCase):
    def test_quiesce_heals_and_restarts_nemesis_faults_end_to_end(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest("requires /dev/kvm, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD")

        from rewind import Cluster

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="rewind-sdk-quiesce-") as tmp:
                prev_home = os.environ.get("REWIND_HOME")
                os.environ["REWIND_HOME"] = tmp
                try:
                    nem = Nemesis(
                        tick_ms=50,
                        partition_prob_ppm=0,
                        asymmetric_partition_prob_ppm=500_000,
                        heal_prob_ppm=0,
                        crash_prob_ppm=500_000,
                        restart_prob_ppm=0,
                        max_crashed=1,
                        clock_step_prob_ppm=500_000,
                        max_clock_step_ms=100,
                        clock_drift_prob_ppm=500_000,
                        max_clock_drift_ppm=1_500,
                        protect_nodes=["drv"],
                    )
                    c = Cluster(
                        "sdk-quiesce-e2e",
                        mem_mib=128,
                        cores=1,
                        stop_when="driver",
                        max_virtual_ms=2_500,
                        nemesis=nem,
                        seed=7,
                        epoch=1_700_000_000,
                        rewind_bin=rewind_bin,
                    )
                    c.add_node("n0", ip="10.0.0.1", role="service", command=["/bin/sh", "-c", "sleep 10"])
                    c.add_node("n1", ip="10.0.0.2", role="service", command=["/bin/sh", "-c", "sleep 10"])
                    # Wait until we are well inside the quiesce tail (starts at
                    # 1500ms for max_virtual_ms=2500, quiesce_ms=1000) and then
                    # verify both service nodes are healed and restarted.
                    c.add_node(
                        "drv",
                        ip="10.0.0.3",
                        role="driver",
                        command=[
                            "/bin/sh",
                            "-c",
                            "sleep 1.8 && ping -c 1 -W 1 10.0.0.1 && ping -c 1 -W 1 10.0.0.2",
                        ],
                    )
                    async with c:
                        report = await c.explore(
                            mode="guided",
                            branches=4,
                            warm_ms=200,
                            quiesce_ms=1_000,
                            warm_cache=False,
                            sample_ms=100,
                            nemesis=True,
                            seed=7,
                            jobs=2,
                        )
                        self.assertEqual(report["quiesce_ms"], 1_000)
                        self.assertEqual(report["failed"], 0, f"quiesce tail failed to recover: {report}")
                        self.assertEqual(report["passed"], 4)
                finally:
                    if prev_home is None:
                        os.environ.pop("REWIND_HOME", None)
                    else:
                        os.environ["REWIND_HOME"] = prev_home

        asyncio.run(_run())

    def test_recorded_quiesce_failure_replays_bit_for_bit(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest("requires /dev/kvm, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD")

        from rewind import Cluster

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="rewind-sdk-quiesce-replay-") as tmp:
                prev_home = os.environ.get("REWIND_HOME")
                os.environ["REWIND_HOME"] = tmp
                try:
                    nem = Nemesis(
                        tick_ms=50,
                        partition_prob_ppm=500_000,
                        heal_prob_ppm=0,
                        crash_prob_ppm=500_000,
                        restart_prob_ppm=0,
                        max_crashed=1,
                        protect_nodes=["drv"],
                    )
                    c = Cluster(
                        "sdk-quiesce-replay-e2e",
                        mem_mib=128,
                        cores=1,
                        stop_when="driver",
                        max_virtual_ms=2_000,
                        nemesis=nem,
                        seed=9,
                        epoch=1_700_000_000,
                        rewind_bin=rewind_bin,
                    )
                    c.add_node("n0", ip="10.0.0.1", role="service", command=["/bin/sh", "-c", "sleep 10"])
                    # Fail deterministically AFTER quiesce_at_ns (1200ms) so the
                    # recorded cluster spans the quiesce fault transition.
                    c.add_node(
                        "drv",
                        ip="10.0.0.2",
                        role="driver",
                        command=["/bin/sh", "-c", "sleep 1.5 && exit 1"],
                    )
                    async with c:
                        report = await c.explore(
                            mode="flat",
                            branches=2,
                            warm_ms=200,
                            quiesce_ms=800,
                            warm_cache=False,
                            sample_ms=100,
                            nemesis=True,
                            record_failure=True,
                            seed=9,
                            jobs=1,
                        )
                        rec_id = report.get("recorded_run_id")
                        self.assertIsNotNone(rec_id, f"expected recorded_run_id: {report}")
                        rep = await c.replay(rec_id, machine="every")
                        self.assertTrue(
                            rep["identical"],
                            f"recorded quiesce failure diverged on replay: {rep}",
                        )
                        self.assertGreaterEqual(rep["keyframes_compared"], 1)
                finally:
                    if prev_home is None:
                        os.environ.pop("REWIND_HOME", None)
                    else:
                        os.environ["REWIND_HOME"] = prev_home

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
