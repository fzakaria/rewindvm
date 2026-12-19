"""End-to-end Linux KVM test for the pure-Go `-cover` / `/dev/rewind-cov` bridge
(`sdk/go` + `sdk/go/autocov`), `NetEvent::DiskPowerLoss` crash forensics, and
`rewind cluster logs` CLI parity.

Skips cleanly unless `/dev/kvm`, `go`, `REWIND_BIN`, `REWIND_KERNEL`, and
`REWIND_INITRD` are available.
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

REPO_ROOT = Path(__file__).resolve().parents[3]
GO_SDK_DIR = REPO_ROOT / "sdk" / "go"


def _e2e_prereqs():
    if not os.path.exists("/dev/kvm"):
        return None
    if shutil.which("go") is None:
        return None
    rewind_bin = os.environ.get("REWIND_BIN")
    kernel = os.environ.get("REWIND_KERNEL")
    initrd = os.environ.get("REWIND_INITRD")
    if not (rewind_bin and kernel and initrd):
        return None
    if not (os.path.isfile(rewind_bin) and os.path.isfile(kernel) and os.path.isfile(initrd)):
        return None
    return rewind_bin


class GoCovAndCrashForensicsE2ETest(unittest.TestCase):
    def test_go_cover_guides_explore_and_crash_logs_disk_power_loss(self) -> None:
        rewind_bin = _e2e_prereqs()
        if rewind_bin is None:
            self.skipTest("requires /dev/kvm, go, REWIND_BIN, REWIND_KERNEL, REWIND_INITRD")

        from rewind import Cluster, DiskFaults

        async def _run() -> None:
            with tempfile.TemporaryDirectory(prefix="rewind-sdk-gocov-") as tmp:
                rootfs = Path(tmp) / "rootfs"
                go_bin = rootfs / "usr" / "local" / "bin" / "covguest"
                go_bin.parent.mkdir(parents=True, exist_ok=True)
                build_env = os.environ.copy()
                build_env["CGO_ENABLED"] = "0"
                build_env["GOOS"] = "linux"
                subprocess.run(
                    ["go", "build", "-cover", "-covermode=atomic", "-o", str(go_bin), "./testdata/covguest"],
                    cwd=str(GO_SDK_DIR),
                    env=build_env,
                    check=True,
                )

                prev_home = os.environ.get("REWIND_HOME")
                os.environ["REWIND_HOME"] = tmp
                try:
                    # 1. Verify Go -cover + autocov + Probe + ProbeMax flow into
                    # /dev/rewind-cov during `explore`.
                    c = Cluster(
                        "sdk-gocov-explore",
                        mem_mib=128,
                        cores=1,
                        stop_when="driver",
                        max_virtual_ms=1_500,
                        seed=5,
                        epoch=1_700_000_000,
                        rewind_bin=rewind_bin,
                    )
                    c.add_node(
                        "svc",
                        ip="10.0.0.1",
                        role="service",
                        disk_mib=4,
                        root=str(rootfs),
                        command=["/usr/local/bin/covguest"],
                    )
                    c.add_node(
                        "drv",
                        ip="10.0.0.2",
                        role="driver",
                        command=["/bin/sh", "-c", "sleep 0.4; echo drv-ok"],
                    )
                    async with c:
                        report = await c.explore(
                            mode="guided",
                            branches=2,
                            warm_ms=100,
                            warm_cache=False,
                            sample_ms=100,
                            seed=5,
                            jobs=1,
                        )
                        self.assertEqual(report["failed"], 0, f"explore failed: {report}")
                        self.assertGreaterEqual(
                            report.get("sancov", {}).get("sancov_modules", 0),
                            1,
                            f"expected Go -cover module registered in /dev/rewind-cov: {report}",
                        )
                        self.assertIn(
                            "go-cov-start",
                            report.get("probes", []),
                            f"expected Go rewind.Probe in report: {report}",
                        )
                        self.assertGreater(
                            report.get("max_probes", {}).get("go-cov-work", 0),
                            0,
                            f"expected Go rewind.ProbeMax in report: {report}",
                        )

                    # 2. Interactive crash after dirty /dev/rwd0 write -> verify
                    # NetEvent::DiskPowerLoss in net_events & CLI `cluster net --faults`,
                    # and verify `rewind cluster logs` CLI parity.
                    c2 = Cluster(
                        "sdk-gocov-crash",
                        mem_mib=128,
                        cores=1,
                        stop_when="driver",
                        max_virtual_ms=2_000,
                        seed=5,
                        epoch=1_700_000_000,
                        rewind_bin=rewind_bin,
                    )
                    c2.add_node(
                        "svc",
                        ip="10.0.0.1",
                        role="service",
                        disk_mib=4,
                        root=str(rootfs),
                        command=["/usr/local/bin/covguest"],
                    )
                    c2.add_node(
                        "drv",
                        ip="10.0.0.2",
                        role="driver",
                        command=["/bin/sh", "-c", "sleep 0.8; echo drv-finished"],
                    )
                    async with c2:
                        await c2.start()
                        await c2.set_disk_faults(
                            "svc",
                            DiskFaults(
                                partial_flush_on_crash_ppm=300_000,
                                torn_write_on_crash_ppm=300_000,
                            ),
                        )
                        await c2.advance(ms=400)
                        await c2.crash("svc")
                        await c2.advance(ms=600)
                        summary = await c2.finish()
                        cluster_id = summary["id"]
                        net_ev = await c2.net_events()
                        events_list = net_ev.get("events", [])
                        disk_loss = [
                            e for e in events_list if e.get("type") == "disk_power_loss"
                        ]
                        self.assertGreaterEqual(
                            len(disk_loss),
                            1,
                            f"expected disk_power_loss NetEvent on dirty crash: {events_list}",
                        )
                        ev0 = disk_loss[0]
                        self.assertGreater(
                            ev0["dirty_dropped"]
                            + ev0["partial_flushed"]
                            + ev0["torn_sectors"],
                            0,
                            f"expected non-zero power loss counters: {ev0}",
                        )

                    cli_env = os.environ.copy()
                    cli_env["REWIND_HOME"] = tmp

                    # Check `rewind cluster net <id> --faults` shows DISKLOSS.
                    net_out = subprocess.check_output(
                        [rewind_bin, "cluster", "net", cluster_id, "--faults"],
                        env=cli_env,
                        text=True,
                    )
                    self.assertIn("DISKLOSS", net_out)

                    # Check `rewind cluster logs <id> --node svc` shows Go output.
                    logs_out = subprocess.check_output(
                        [rewind_bin, "cluster", "logs", cluster_id, "--node", "svc"],
                        env=cli_env,
                        text=True,
                    )
                    self.assertIn("go-cov-ready", logs_out)

                    # Check JSON mode of `rewind cluster logs`.
                    logs_json = json.loads(
                        subprocess.check_output(
                            [
                                rewind_bin,
                                "cluster",
                                "logs",
                                cluster_id,
                                "--node",
                                "drv",
                                "--json",
                            ],
                            env=cli_env,
                            text=True,
                        )
                    )
                    self.assertEqual(logs_json["node"], "drv")
                    self.assertTrue(
                        any("drv-finished" in line for line in logs_json["lines"]),
                        f"expected drv-finished in logs json: {logs_json}",
                    )
                finally:
                    if prev_home is None:
                        os.environ.pop("REWIND_HOME", None)
                    else:
                        os.environ["REWIND_HOME"] = prev_home

        asyncio.run(_run())


if __name__ == "__main__":
    unittest.main()
