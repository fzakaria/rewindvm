"""Probes and BUGGIFY inside a cluster VM: plain stores into ``/dev/rewind-cov``.

The coverage region is RAM every process of a node maps shared. A probe
counts a hit in it and BUGGIFY reads its settings from it, so neither makes
an exit: neither moves a step, a schedule's perturbations, or costs more
than a few dictionary lookups and stores, and both can go in hot loops::

    from rewind.guest import buggify, probe

    probe("recovery-complete")
    if buggify("slow-commit"):
        time.sleep(0.1)

The layout is in ``crates/rewind-vmm/src/coverage.rs``, which the monitor
reads it with; the numbers here must agree with it. Outside Rewind there is
no ``/dev/rewind-cov``, ``probe`` does nothing and ``buggify`` is false.

Counting is a read and a write of the region with nothing between them that
makes an exit, which is where a guest switches tasks, so another process's
count does not come between them. Claiming a site's table entry, once per
site and process, takes an exclusive POSIX record lock (lockf) on the device
as well, which a forked child does not share, since the interpreter can make
a system call (to allocate) in the middle of it; a lock keeps this process's
threads apart. The C and Rust SDKs claim entries with compare-and-swap
instead and take no lock, so a Python process and one of theirs claiming the
same empty entry in the same instant could clash; a guest switches tasks only
at exits, so that takes an exit inside the claim.

Pure Python standard library, for guests with nothing else installed.
"""

from __future__ import annotations

import fcntl
import mmap
import os
import struct
import threading
from typing import Dict, Optional

DEVICE = "/dev/rewind-cov"
# The header, the tables and the heap, which probes and BUGGIFY use; the
# sanitizer's counter space after them is no concern of Python's.
CONTROL_LEN = 0x28000
MAGIC = int.from_bytes(b"RCOV", "little")
VERSION = 3
BUGGIFY_ENABLED = 8
BUGGIFY_ACTIVATE_PPM = 12
BUGGIFY_FIRE_PPM = 16
BUGGIFY_SEED = 24
NAMES_USED = 32
SITES_FULL = 36
NAMES_FULL = 40
NOW_NS = 72
EVENTS_USED = 80
EVENTS_OFFSET = 0x10000
EVENT_SIZE = 24
EVENTS = 4096
EV_HASH = 0
EV_TIME = 8
EV_BUCKET = 16
SITES_OFFSET = 0x1000
SITE_SIZE = 32
SITES = 1024
NAMES_OFFSET = 0x9000
NAMES_LEN = 0x7000
SITE_NAME_OFF = 8
SITE_NAME_LEN = 12
SITE_KIND = 14
SITE_STATE = 15
SITE_CALLS = 16
SITE_HITS = 24
KIND_PROBE = 1
KIND_BUGGIFY = 2
KIND_MAX = 4
MAX_HASH_SALT = 0x4D41585F50524F42
STATE_UNDRAWN = 0
STATE_INACTIVE = 1
STATE_ACTIVE = 2
NO_NAME = 0xFFFFFFFF
_MASK = (1 << 64) - 1

_U32 = struct.Struct("<I")
_U64 = struct.Struct("<Q")


def name_hash(name: str) -> int:
    """A site's name hash: 64-bit FNV-1a of its UTF-8, with 0 moved to 1."""
    h = 0xCBF29CE484222325
    for b in name.encode("utf-8"):
        h ^= b
        h = (h * 0x100000001B3) & _MASK
    return h or 1


def max_hash(name: str) -> int:
    """Domain-separated hash for a KIND_MAX site, matching the monitor."""
    return (name_hash(name) ^ MAX_HASH_SALT) or 1


def bucket(count: int) -> int:
    """AFL's bucket of a hit count, one bit each: 1, 2, 3, 4-7, 8-15, 16-31,
    32-127 and 128 or more; 0 for none."""
    if count <= 0:
        return 0
    if count <= 3:
        return 1 << (count - 1)
    for bit, top in ((3, 7), (4, 15), (5, 31), (6, 127)):
        if count <= top:
            return 1 << bit
    return 1 << 7


def _draw(seed: int, h: int, call: int) -> int:
    z = (seed ^ h ^ (call * 0x9E3779B97F4A7C15)) & _MASK
    z = (z + 0x9E3779B97F4A7C15) & _MASK
    z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & _MASK
    z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & _MASK
    return z ^ (z >> 31)


class _Region:
    def __init__(self, m: mmap.mmap, fd: int = -1) -> None:
        self.m = m
        # The device, held open for lockf while claiming sites; -1 when the
        # region is not the device's (tests).
        self.fd = fd
        self.lock = threading.Lock()
        # Site name -> (hash, table entry offset, or -1 where the table
        # had no room).
        self.sites: Dict[str, tuple] = {}

    def u32(self, off: int) -> int:
        return _U32.unpack_from(self.m, off)[0]

    def u64(self, off: int) -> int:
        return _U64.unpack_from(self.m, off)[0]

    def set_u32(self, off: int, v: int) -> None:
        _U32.pack_into(self.m, off, v & 0xFFFFFFFF)

    def set_u64(self, off: int, v: int) -> None:
        _U64.pack_into(self.m, off, v & _MASK)

    def site(self, name: str, kind: int) -> tuple:
        """The site's hash and entry offset, made if new and marked as of `kind`."""
        is_max = kind == KIND_MAX
        cache_key = (name, is_max)
        cached = self.sites.get(cache_key)
        if cached is not None and cached[1] >= 0:
            e = cached[1]
            if not self.m[e + SITE_KIND] & kind:
                self.m[e + SITE_KIND] |= kind
            return cached
        if cached is not None:
            return cached
        h = max_hash(name) if is_max else name_hash(name)
        start = h % SITES
        if self.fd >= 0:
            fcntl.lockf(self.fd, fcntl.LOCK_EX)
        try:
            found = self._claim(h, start, name, kind)
        finally:
            if self.fd >= 0:
                fcntl.lockf(self.fd, fcntl.LOCK_UN)
        if found < 0:
            self.set_u32(SITES_FULL, self.u32(SITES_FULL) + 1)
        self.sites[cache_key] = (h, found)
        return h, found

    def _claim(self, h: int, start: int, name: str, kind: int) -> int:
        """The entry for hash `h`, claimed if none is; -1 when the table is full."""
        for i in range(SITES):
            e = SITES_OFFSET + ((start + i) % SITES) * SITE_SIZE
            have = self.u64(e)
            if have == 0:
                self.set_u64(e, h)
                self._store_name(e, name)
                have = h
            if have == h:
                self.m[e + SITE_KIND] |= kind
                return e
        return -1

    def log_event(self, h: int, b: int) -> None:
        """Logs probe `h` entering bucket `b` at the time the monitor last
        wrote, the hash last, which marks the slot filled. A full log takes
        nothing; its count says so."""
        i = self.u32(EVENTS_USED)
        self.set_u32(EVENTS_USED, i + 1)
        if i >= EVENTS:
            return
        e = EVENTS_OFFSET + i * EVENT_SIZE
        self.set_u64(e + EV_TIME, self.u64(NOW_NS))
        self.m[e + EV_BUCKET] = b
        self.set_u64(e + EV_HASH, h)

    def _store_name(self, e: int, name: str) -> None:
        raw = name.encode("utf-8")[:0xFFFF]
        at = self.u32(NAMES_USED)
        self.set_u32(NAMES_USED, at + len(raw))
        if at <= NAMES_LEN and len(raw) <= NAMES_LEN - at:
            self.m[NAMES_OFFSET + at : NAMES_OFFSET + at + len(raw)] = raw
            off = at
        else:
            self.set_u32(NAMES_FULL, self.u32(NAMES_FULL) + 1)
            off = NO_NAME
        struct.pack_into("<H", self.m, e + SITE_NAME_LEN, len(raw))
        self.set_u32(e + SITE_NAME_OFF, off)


_region: Optional[_Region] = None
_tried = False
_init_lock = threading.Lock()
_at_fork_region: Optional[_Region] = None


def _before_fork() -> None:
    global _at_fork_region
    _init_lock.acquire()
    r = _region
    _at_fork_region = r
    if r is not None:
        r.lock.acquire()


def _after_fork_parent() -> None:
    global _at_fork_region
    r = _at_fork_region
    _at_fork_region = None
    if r is not None:
        r.lock.release()
    _init_lock.release()


def _after_fork_child() -> None:
    global _init_lock, _at_fork_region
    _init_lock = threading.Lock()
    r = _at_fork_region if _at_fork_region is not None else _region
    _at_fork_region = None
    if r is not None:
        r.lock = threading.Lock()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(
        before=_before_fork,
        after_in_parent=_after_fork_parent,
        after_in_child=_after_fork_child,
    )


def _get() -> Optional[_Region]:
    global _region, _tried
    if _tried:
        return _region
    with _init_lock:
        if not _tried:
            try:
                try:
                    fd = os.open(DEVICE, os.O_RDWR | os.O_CLOEXEC)
                except OSError:
                    fd = -1
                if fd >= 0:
                    m = None
                    try:
                        m = mmap.mmap(
                            fd,
                            CONTROL_LEN,
                            mmap.MAP_SHARED,
                            mmap.PROT_READ | mmap.PROT_WRITE,
                        )
                        if (
                            _U32.unpack_from(m, 0)[0] == MAGIC
                            and _U32.unpack_from(m, 4)[0] == VERSION
                        ):
                            _region = _Region(m, fd)
                            m = None
                            fd = -1
                    except (OSError, ValueError):
                        pass
                    finally:
                        if m is not None:
                            m.close()
                        if fd >= 0:
                            os.close(fd)
            finally:
                _tried = True
    return _region


def probe(name: str) -> None:
    """Counts a hit of the probe named `name` (``CODE_PROBE``) on its site's
    exact count, and logs an event when the count enters a new bucket. No
    exit."""
    r = _get()
    if r is None:
        return
    with r.lock:
        h, e = r.site(name, KIND_PROBE)
        if e < 0:
            return
        was = r.u64(e + SITE_HITS)
        r.set_u64(e + SITE_HITS, was + 1)
        b = bucket(was + 1)
        if b != bucket(was):
            r.log_event(h, b)


def probe_max(name: str, value: int) -> None:
    """Tracks the maximum u64 value reached at this continuous progress probe,
    stamping the virtual time when a new peak is reached. No exit."""
    r = _get()
    if r is None:
        return
    val = max(0, min(int(value), _MASK))
    with r.lock:
        _, e = r.site(name, KIND_MAX)
        if e < 0:
            return
        cur = r.u64(e + SITE_HITS)
        if val > cur or (cur == 0 and r.m[e + SITE_STATE] == 0):
            r.set_u64(e + SITE_HITS, val)
            r.set_u64(e + SITE_CALLS, r.u64(NOW_NS))
            r.m[e + SITE_STATE] = 1


def probe_min(name: str, value: int) -> None:
    """Tracks the minimum u64 value reached at this continuous progress probe.
    No exit."""
    val = max(0, min(int(value), _MASK))
    probe_max(name, _MASK - val)


def buggify(name: str, p: Optional[float] = None) -> bool:
    """Whether the BUGGIFY site named `name` fires on this call. No exit.

    False unless the exploring host turned BUGGIFY on. Then the site is
    active in this branch or not, a draw of the branch's seed and the
    site's name, and an active site fires on `p` (0 to 1) of its calls, or
    on the host's default share (a quarter) when `p` is None or negative,
    as in the C SDK.
    """
    r = _get()
    if r is None:
        return False
    with r.lock:
        if r.u32(BUGGIFY_ENABLED) == 0:
            return False
        h, e = r.site(name, KIND_BUGGIFY)
        if e < 0:
            return False
        seed = r.u64(BUGGIFY_SEED)
        state = r.m[e + SITE_STATE]
        if state == STATE_UNDRAWN:
            activate = r.u32(BUGGIFY_ACTIVATE_PPM)
            state = (
                STATE_ACTIVE
                if _draw(seed, h, 0) % 1_000_000 < activate
                else STATE_INACTIVE
            )
            r.m[e + SITE_STATE] = state
        if state != STATE_ACTIVE:
            return False
        call = r.u64(e + SITE_CALLS) + 1
        r.set_u64(e + SITE_CALLS, call)
        if p is None or p < 0:
            ppm = r.u32(BUGGIFY_FIRE_PPM)
        else:
            ppm = int(min(1.0, p) * 1_000_000 + 0.5)
        return _draw(seed, h, call) % 1_000_000 < ppm
