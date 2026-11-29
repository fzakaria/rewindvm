"""Async Python SDK for Rewind VM multi-node deterministic cluster simulation.

Speaks gRPC (``rewind.cluster.v1.ClusterService``) to ``rewind cluster serve``
over a Unix domain socket (default) or TCP using pure-Python ``grpclib``.

Example::

    import asyncio
    from rewind import Cluster

    async def main() -> None:
        async with Cluster("raft-test", latency_ms=2, jitter_us=200) as c:
            n1 = c.add_node("node1", ["/bin/sh", "-c", "..."], ip="10.0.0.1")
            await c.start()
            sig = await c.wait_signal("ready")
            await c.release("dispatch", "go")
            await n1.wait_exit()

    asyncio.run(main())

Code inside a cluster VM imports ``rewind.guest`` alone, which needs nothing
but the standard library: the host classes, which need ``grpclib`` and
``protobuf``, load only when first named.
"""

import importlib
from typing import Any

from . import guest
from .hid import (
    ABS_X,
    ABS_Y,
    BTN_LEFT,
    BTN_MIDDLE,
    BTN_RIGHT,
    EV_ABS,
    EV_KEY,
    EV_REL,
    EV_SYN,
    KEY_LEFTSHIFT,
    REL_HWHEEL,
    REL_WHEEL,
    SYN_REPORT,
)
from .types import (
    BranchConfig,
    ClusterError,
    DeadlockError,
    DiskFaults,
    Nemesis,
    SignalEvent,
)

# The host side: module of each name, imported on first use (PEP 562).
_HOST = {
    "Cluster": "cluster",
    "ClusterInspection": "cluster",
    "LocalTcpProxy": "cluster",
    "NodeHandle": "node",
    "TunnelReader": "grpc_client",
    "TunnelWriter": "grpc_client",
}


def __getattr__(name: str) -> Any:
    module = _HOST.get(name)
    if module is None:
        raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
    value = getattr(importlib.import_module(f".{module}", __name__), name)
    globals()[name] = value
    return value


__all__ = [
    "BranchConfig",
    "Cluster",
    "ClusterError",
    "ClusterInspection",
    "DeadlockError",
    "DiskFaults",
    "LocalTcpProxy",
    "Nemesis",
    "NodeHandle",
    "SignalEvent",
    "TunnelReader",
    "TunnelWriter",
    "guest",
    "EV_SYN",
    "EV_KEY",
    "EV_REL",
    "EV_ABS",
    "SYN_REPORT",
    "ABS_X",
    "ABS_Y",
    "REL_HWHEEL",
    "REL_WHEEL",
    "BTN_LEFT",
    "BTN_RIGHT",
    "BTN_MIDDLE",
    "KEY_LEFTSHIFT",
]
