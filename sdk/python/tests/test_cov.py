"""The guest side of the coverage region (rewind/cov.py) against an anonymous
mapping laid out as the monitor boots one, so the numbers here are checked
against the layout crates/rewind-vmm/src/coverage.rs reads.

Run with ``python3 -m unittest discover -s sdk/python/tests``.
"""

import errno
import mmap
import os
import struct
import sys
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from rewind import cov  # noqa: E402


def booted_region(enabled: bool = False, seed: int = 0) -> mmap.mmap:
    m = mmap.mmap(-1, cov.CONTROL_LEN)
    struct.pack_into("<II", m, 0, cov.MAGIC, cov.VERSION)
    struct.pack_into(
        "<IIIIQ", m, cov.BUGGIFY_ENABLED, int(enabled), 250_000, 250_000, 0, seed
    )
    return m


class CovTest(unittest.TestCase):
    def use(self, m: mmap.mmap) -> None:
        cov._region = cov._Region(m)
        cov._tried = True
        self.addCleanup(self.reset)

    @staticmethod
    def reset() -> None:
        cov._region = None
        cov._tried = False

    def site(self, m: mmap.mmap, name: str, is_max: bool = False):
        h = cov.max_hash(name) if is_max else cov.name_hash(name)
        for i in range(cov.SITES):
            e = cov.SITES_OFFSET + ((h % cov.SITES + i) % cov.SITES) * cov.SITE_SIZE
            if struct.unpack_from("<Q", m, e)[0] == h:
                return e
        self.fail(f"no entry for {name}")

    def test_hash_matches_the_monitor(self) -> None:
        self.assertEqual(cov.name_hash(""), 0xCBF29CE484222325)
        self.assertEqual(cov.name_hash("a"), 0xAF63DC4C8601EC8C)
        self.assertEqual(cov.max_hash("a"), 0xAF63DC4C8601EC8C ^ cov.MAX_HASH_SALT)

    def test_probe_max_tracks_peak_and_timestamp(self) -> None:
        m = booted_region()
        self.use(m)
        struct.pack_into("<Q", m, cov.NOW_NS, 100)
        cov.probe("lag")
        cov.probe_max("lag", 0)
        struct.pack_into("<Q", m, cov.NOW_NS, 250)
        cov.probe_max("lag", 14)
        struct.pack_into("<Q", m, cov.NOW_NS, 400)
        cov.probe_max("lag", 9)
        cov.probe_min("headroom", 5)
        cov.probe_min("headroom", 20)

        p = self.site(m, "lag", is_max=False)
        self.assertEqual(struct.unpack_from("<Q", m, p + cov.SITE_HITS)[0], 1)

        mx = self.site(m, "lag", is_max=True)
        self.assertEqual(m[mx + cov.SITE_KIND], cov.KIND_MAX)
        self.assertEqual(m[mx + cov.SITE_STATE], 1)
        self.assertEqual(struct.unpack_from("<Q", m, mx + cov.SITE_HITS)[0], 14)
        self.assertEqual(struct.unpack_from("<Q", m, mx + cov.SITE_CALLS)[0], 250)

        mn = self.site(m, "headroom", is_max=True)
        self.assertEqual(
            struct.unpack_from("<Q", m, mn + cov.SITE_HITS)[0], (1 << 64) - 1 - 5
        )

    def test_probe_counts_its_exact_hits(self) -> None:
        m = booted_region()
        self.use(m)
        for _ in range(300):
            cov.probe("recovery-complete")
        e = self.site(m, "recovery-complete")
        self.assertEqual(struct.unpack_from("<Q", m, e + cov.SITE_HITS)[0], 300)
        self.assertEqual(m[e + cov.SITE_KIND], cov.KIND_PROBE)
        name_off, name_len = struct.unpack_from("<IH", m, e + cov.SITE_NAME_OFF)
        start = cov.NAMES_OFFSET + name_off
        self.assertEqual(bytes(m[start : start + name_len]), b"recovery-complete")

    def test_probe_logs_each_bucket_it_enters(self) -> None:
        m = booted_region()
        self.use(m)
        h = cov.name_hash("recovery-complete")
        for i in range(300):
            # The monitor's clock, as it writes it before each slice.
            struct.pack_into("<Q", m, cov.NOW_NS, 1000 + i)
            cov.probe("recovery-complete")
        used = struct.unpack_from("<I", m, cov.EVENTS_USED)[0]
        events = []
        for i in range(used):
            e = cov.EVENTS_OFFSET + i * cov.EVENT_SIZE
            hash_, time = struct.unpack_from("<QQ", m, e)
            events.append((hash_, m[e + cov.EV_BUCKET], time))
        # Hits 1, 2, 3, 4, 8, 16, 32 and 128 enter new buckets.
        self.assertEqual(
            events,
            [
                (h, 1, 1000),
                (h, 2, 1001),
                (h, 4, 1002),
                (h, 8, 1003),
                (h, 16, 1007),
                (h, 32, 1015),
                (h, 64, 1031),
                (h, 128, 1127),
            ],
        )

    def test_buggify_is_false_while_off(self) -> None:
        m = booted_region(enabled=False, seed=7)
        self.use(m)
        self.assertFalse(any(cov.buggify(f"site-{i}", p=1.0) for i in range(64)))
        self.assertEqual(set(m[cov.SITES_OFFSET : cov.NAMES_OFFSET]), {0})

    def test_buggify_activates_as_the_monitor_draws(self) -> None:
        m = booted_region(enabled=True, seed=7)
        self.use(m)
        fired = {f"site-{i}": cov.buggify(f"site-{i}", p=1.0) for i in range(1000)}
        # The first 1000 of the 4000 sites whose 1006 active ones under seed
        # 7 crates/rewind-vmm/src/coverage.rs pins.
        self.assertEqual(sum(fired.values()), 254)
        for name, f in fired.items():
            e = self.site(m, name)
            state = cov.STATE_ACTIVE if f else cov.STATE_INACTIVE
            self.assertEqual(m[e + cov.SITE_STATE], state, name)

    def test_a_forced_site_follows_the_monitor(self) -> None:
        m = booted_region(enabled=True, seed=7)
        self.use(m)
        cov.buggify("slow-commit", p=1.0)
        e = self.site(m, "slow-commit")
        m[e + cov.SITE_STATE] = cov.STATE_INACTIVE
        self.assertFalse(cov.buggify("slow-commit", p=1.0))
        m[e + cov.SITE_STATE] = cov.STATE_ACTIVE
        self.assertTrue(cov.buggify("slow-commit", p=1.0))

    @unittest.skipUnless(hasattr(os, "fork"), "requires POSIX fork")
    def test_fork_while_other_thread_probes_does_not_deadlock_child(self) -> None:
        m = booted_region(enabled=True, seed=7)
        self.use(m)
        stop = threading.Event()
        started = threading.Event()

        def hammer() -> None:
            started.set()
            while not stop.is_set():
                cov.probe("bg-probe")

        t = threading.Thread(target=hammer, daemon=True)
        t.start()
        started.wait(timeout=2.0)
        try:
            pid = os.fork()
            if pid == 0:
                try:
                    cov.probe("child-probe")
                    cov.buggify("child-buggify", p=1.0)
                    os._exit(0)
                except BaseException:
                    os._exit(2)
            deadline = time.monotonic() + 5.0
            status = None
            while time.monotonic() < deadline:
                wpid, st = os.waitpid(pid, os.WNOHANG)
                if wpid == pid:
                    status = st
                    break
                time.sleep(0.01)
            if status is None:
                os.kill(pid, 9)
                os.waitpid(pid, 0)
                self.fail("child deadlocked on inherited coverage lock after fork")
            self.assertEqual(os.waitstatus_to_exitcode(status), 0)
        finally:
            stop.set()
            t.join(timeout=2.0)

    def test_mmap_failure_closes_fd_and_latches_tried(self) -> None:
        self.reset()
        self.addCleanup(self.reset)
        with (
            mock.patch.object(cov.os, "open", return_value=42) as mock_open,
            mock.patch.object(
                cov.mmap,
                "mmap",
                side_effect=OSError(errno.ENOMEM, "cannot allocate memory"),
            ) as mock_mmap,
            mock.patch.object(cov.os, "close") as mock_close,
        ):
            cov.probe("retry-probe")
            cov.probe("retry-probe")
            self.assertFalse(cov.buggify("retry-buggify", p=1.0))

        self.assertEqual(mock_open.call_count, 1)
        self.assertEqual(mock_mmap.call_count, 1)
        mock_close.assert_called_once_with(42)
        self.assertTrue(cov._tried)
        self.assertIsNone(cov._region)


if __name__ == "__main__":
    unittest.main()
