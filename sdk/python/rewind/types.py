"""Data types and errors for the async Rewind cluster SDK."""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional


class ClusterError(RuntimeError):
    """Raised when the Rewind cluster RPC server returns an error."""


class DeadlockError(ClusterError):
    """Raised when a cluster wait detects a deterministic deadlock."""

    def __init__(self, info: Dict[str, Any]) -> None:
        super().__init__(str(info.get("message") or "cluster deadlock detected"))
        self.info = info
        self.kind: str = str(info.get("kind", "deadlock"))
        self.cluster_ns: int = int(info.get("cluster_ns", 0))
        self.cluster_step: int = int(info.get("cluster_step", 0))
        self.waiting_barriers = list(info.get("waiting_barriers", []))
        self.unconsumed_signals = [
            SignalEvent.from_dict(s) for s in info.get("unconsumed_signals", [])
        ]
        self.node_states = list(info.get("node_states", []))


@dataclass
class Nemesis:
    """Schedule-driven fault injection profile (active when schedule > 0 or nemesis=True)."""

    tick_ms: int = 100
    partition_prob_ppm: int = 150_000
    heal_prob_ppm: int = 250_000
    crash_prob_ppm: int = 100_000
    restart_prob_ppm: int = 300_000
    max_crashed: int = 1
    clog_prob_ppm: int = 0
    pause_prob_ppm: int = 0
    asymmetric_partition_prob_ppm: int = 0
    clock_step_prob_ppm: int = 0
    max_clock_step_ms: int = 0
    clock_drift_prob_ppm: int = 0
    max_clock_drift_ppm: int = 0
    protect_nodes: List[str] = field(default_factory=list)

    def to_dict(self) -> Dict[str, Any]:
        d: Dict[str, Any] = {
            "tick_ms": self.tick_ms,
            "partition_prob_ppm": self.partition_prob_ppm,
            "heal_prob_ppm": self.heal_prob_ppm,
            "crash_prob_ppm": self.crash_prob_ppm,
            "restart_prob_ppm": self.restart_prob_ppm,
            "max_crashed": self.max_crashed,
            "clog_prob_ppm": self.clog_prob_ppm,
            "pause_prob_ppm": self.pause_prob_ppm,
            "protect_nodes": list(self.protect_nodes),
        }
        if self.asymmetric_partition_prob_ppm:
            d["asymmetric_partition_prob_ppm"] = int(self.asymmetric_partition_prob_ppm)
        if self.clock_step_prob_ppm:
            d["clock_step_prob_ppm"] = int(self.clock_step_prob_ppm)
        if self.max_clock_step_ms:
            d["max_clock_step_ms"] = int(self.max_clock_step_ms)
        if self.clock_drift_prob_ppm:
            d["clock_drift_prob_ppm"] = int(self.clock_drift_prob_ppm)
        if self.max_clock_drift_ppm:
            d["max_clock_drift_ppm"] = int(self.max_clock_drift_ppm)
        return d


@dataclass
class DiskFaults:
    """Deterministic disk fault injection profile for a paravirtual disk (``/dev/rwd0``)."""

    seed: int = 0
    read_latency_us: int = 0
    write_latency_us: int = 0
    flush_latency_us: int = 0
    jitter_us: int = 0
    partial_flush_on_crash_ppm: int = 0
    torn_write_on_crash_ppm: int = 0
    io_error_ppm: int = 0

    def to_dict(self) -> Dict[str, Any]:
        return {
            "seed": int(self.seed),
            "read_latency_us": int(self.read_latency_us),
            "write_latency_us": int(self.write_latency_us),
            "flush_latency_us": int(self.flush_latency_us),
            "jitter_us": int(self.jitter_us),
            "partial_flush_on_crash_ppm": int(self.partial_flush_on_crash_ppm),
            "torn_write_on_crash_ppm": int(self.torn_write_on_crash_ppm),
            "io_error_ppm": int(self.io_error_ppm),
        }


@dataclass
class BranchConfig:
    """Perturbation profile applied when rewinding to an in-RAM checkpoint via :meth:`Cluster.rewind`."""

    seed: int = 0
    schedule: int = 0
    fault_window_from_ms: Optional[int] = None
    fault_window_until_ms: Optional[int] = None
    jitter_ns: Optional[int] = None
    jitter_us: Optional[int] = None
    jitter_ms: Optional[int] = None
    buggify_enabled: bool = False
    disk_faults: Optional[DiskFaults] = None

    def to_dict(self) -> Dict[str, Any]:
        d: Dict[str, Any] = {
            "seed": int(self.seed),
            "schedule": int(self.schedule),
            "buggify_enabled": bool(self.buggify_enabled),
        }
        if (
            self.fault_window_from_ms is not None
            or self.fault_window_until_ms is not None
        ):
            start_ns = (
                int(self.fault_window_from_ms) * 1_000_000
                if self.fault_window_from_ms is not None
                else 0
            )
            end_ns = (
                int(self.fault_window_until_ms) * 1_000_000
                if self.fault_window_until_ms is not None
                else (1 << 64) - 1
            )
            d["fault_window"] = {"start": start_ns, "end": end_ns}
        effective_jitter = self.jitter_ns
        if effective_jitter is None and self.jitter_us is not None:
            effective_jitter = int(self.jitter_us) * 1_000
        if effective_jitter is None and self.jitter_ms is not None:
            effective_jitter = int(self.jitter_ms) * 1_000_000
        if effective_jitter is not None:
            d["jitter_ns"] = int(effective_jitter)
        if self.disk_faults is not None:
            d["disk_faults"] = self.disk_faults.to_dict()
        return d


@dataclass
class SignalEvent:
    """One signal or barrier arrival sent by a guest to ``http://rewind``."""

    seq: int
    ns: int
    node: str
    name: str
    payload: str
    barrier: bool
    conn_id: Optional[int] = None

    @property
    def ms(self) -> float:
        return self.ns / 1_000_000.0

    def json(self) -> Any:
        return json.loads(self.payload)

    @classmethod
    def from_dict(cls, d: Dict[str, Any]) -> "SignalEvent":
        return cls(
            seq=int(d["seq"]),
            ns=int(d["ns"]),
            node=str(d["node"]),
            name=str(d["name"]),
            payload=str(d.get("payload", "")),
            barrier=bool(d.get("barrier", False)),
            conn_id=int(d["conn_id"]) if d.get("conn_id") is not None else None,
        )


@dataclass
class ProbeEvent:
    """One probe hit threshold match returned by :meth:`Cluster.wait_probe`."""

    name: str
    hits: int
    cluster_ns: int
    cluster_step: int
    node: Optional[str] = None
    node_hits: Dict[str, int] = field(default_factory=dict)

    @property
    def ms(self) -> float:
        return self.cluster_ns / 1_000_000.0

    @classmethod
    def from_dict(cls, d: Dict[str, Any]) -> "ProbeEvent":
        return cls(
            name=str(d["name"]),
            hits=int(d["hits"]),
            cluster_ns=int(d["cluster_ns"]),
            cluster_step=int(d["cluster_step"]),
            node=str(d["node"]) if d.get("node") is not None else None,
            node_hits={
                str(k): int(v) for k, v in (d.get("node_hits") or {}).items()
            },
        )
