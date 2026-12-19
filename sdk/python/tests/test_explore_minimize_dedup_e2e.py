"""End-to-end Linux KVM test for nemesis fault materialization, ddmin
minimization, failure signature deduplication, and full-machine replay of
recorded explore failures with keyframes.

Skips cleanly unless `/dev/kvm`, `REWIND_BIN`, `REWIND_KERNEL`, and
`REWIND_INITRD` are available.
"""

import asyncio
import os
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
    if not (rewind_bin and kernel and initrd):
        return None
    if not (os.path.isfile(rewind_bin) and os.path.isfile(kernel) and os.path.isfile(initrd)):
        return None
    return rewind_bin


class ExploreMinimizeAndDedupE2ETest(unittest.TestCase):
    def test_nemesis_minimize_materializes_faults_and_records_keyframes(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest("requires /dev/kvm, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD")

        from rewind import Cluster, Nemesis

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="rewind-sdk-mindup-") as tmp:
                prev_home = os.environ.get("REWIND_HOME")
                os.environ["REWIND_HOME"] = tmp
                try:
                    # Heavy nemesis that crashes/partitions n0/n1 while drv
                    # requires both to stay reachable after 1.0s. Without
                    # nemesis, drv passes; with nemesis, a crash or partition
                    # breaks ping and minimization materializes & shrinks the
                    # concrete fault trace to a minimal fault with nemesis=False.
                    nem = Nemesis(
                        tick_ms=100,
                        partition_prob_ppm=500_000,
                        heal_prob_ppm=0,
                        crash_prob_ppm=500_000,
                        restart_prob_ppm=0,
                        max_crashed=1,
                        protect_nodes=["drv"],
                    )
                    c = Cluster(
                        "sdk-mindup-e2e",
                        mem_mib=128,
                        cores=1,
                        stop_when="driver",
                        max_virtual_ms=2_500,
                        nemesis=nem,
                        seed=11,
                        epoch=1_700_000_000,
                        rewind_bin=rewind_bin,
                    )
                    c.add_node("n0", ip="10.0.0.1", role="service", command=["/bin/sh", "-c", "sleep 10"])
                    c.add_node("n1", ip="10.0.0.2", role="service", command=["/bin/sh", "-c", "sleep 10"])
                    c.add_node(
                        "drv",
                        ip="10.0.0.3",
                        role="driver",
                        command=[
                            "/bin/sh",
                            "-c",
                            "sleep 1.2 && ping -c 1 -W 1 10.0.0.1 && ping -c 1 -W 1 10.0.0.2",
                        ],
                    )
                    async with c:
                        report = await c.explore(
                            mode="flat",
                            branches=4,
                            warm_ms=200,
                            warm_cache=False,
                            sample_ms=100,
                            nemesis=True,
                            seed=11,
                            jobs=2,
                            minimize=True,
                            record_failure=True,
                        )
                        self.assertGreaterEqual(report["failed"], 1, f"expected failure: {report}")
                        self.assertGreater(report["avg_branch_ms"], 0.0)

                        # Failure groups populated with recorded_run_id parity.
                        groups = report.get("failure_groups", [])
                        self.assertGreaterEqual(len(groups), 1)
                        rec_id = report.get("recorded_run_id")
                        self.assertIsNotNone(rec_id, f"expected recorded_run_id: {report}")
                        self.assertEqual(groups[0].get("recorded_run_id"), rec_id)

                        # Minimization materialized concrete nemesis faults and
                        # shrunk them down to a minimal fault set with nemesis=False.
                        mf = report.get("minimized_failure")
                        self.assertIsNotNone(mf, f"expected minimized_failure: {report}")
                        self.assertGreater(
                            mf.get("nemesis_materialized_faults", 0),
                            0,
                            f"expected nemesis materialization: {mf}",
                        )
                        min_lineage = mf["outcome"]["lineage"]
                        self.assertEqual(len(min_lineage), 1)
                        self.assertFalse(
                            min_lineage[0]["nemesis"],
                            f"expected nemesis=False after materialization: {min_lineage}",
                        )
                        concrete_count = len(min_lineage[0]["faults"]) + len(
                            min_lineage[0]["delayed_faults"]
                        )
                        self.assertGreaterEqual(concrete_count, 1)
                        self.assertLessEqual(
                            concrete_count,
                            2,
                            f"expected minimal concrete fault(s): {min_lineage}",
                        )

                        # Recorded failure has keyframes and passes full-machine replay.
                        rep = await c.replay(rec_id, machine="every")
                        self.assertTrue(rep["identical"], f"replay mismatch: {rep}")
                        self.assertGreaterEqual(
                            rep["keyframes_compared"],
                            1,
                            f"recorded explore failure must include keyframes: {rep}",
                        )
                finally:
                    if prev_home is None:
                        os.environ.pop("REWIND_HOME", None)
                    else:
                        os.environ["REWIND_HOME"] = prev_home

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
