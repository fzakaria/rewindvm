"""Async interactive controller for a deterministic multi-node Rewind VM cluster."""

from __future__ import annotations

import asyncio
from datetime import timedelta
import json
import os
import re
from typing import (
    Any,
    Awaitable,
    Callable,
    Dict,
    Iterable,
    List,
    Optional,
    Sequence,
    Tuple,
    TypeVar,
    Union,
)

from . import hid
from ._proto import cluster_pb2
from .grpc_client import (
    AsyncGrpcClient,
    TunnelReader,
    TunnelWriter,
)
from .node import NodeHandle
from .types import (
    BranchConfig,
    ClusterError,
    DeadlockError,
    DiskFaults,
    Nemesis,
    ProbeEvent,
    SignalEvent,
)

T = TypeVar("T")
R = TypeVar("R")

_DURATION_PART_RE = re.compile(r"(\d+)([smhdwSMHDW])")
_DURATION_UNITS = {
    "s": 1,
    "m": 60,
    "h": 3600,
    "d": 86_400,
    "w": 7 * 86_400,
}


def _parse_duration_secs(value: Union[str, int, float, timedelta]) -> int:
    if isinstance(value, timedelta):
        secs = int(value.total_seconds())
        if secs <= 0:
            raise ValueError("older_than must be greater than zero")
        return secs
    if isinstance(value, bool):
        raise ValueError("older_than must be a duration string, number of seconds, or timedelta")
    if isinstance(value, (int, float)):
        secs = int(value)
        if secs <= 0:
            raise ValueError("older_than must be greater than zero")
        return secs
    s = str(value).strip()
    if not s:
        raise ValueError("older_than duration cannot be empty")
    pos = 0
    total = 0
    for match in _DURATION_PART_RE.finditer(s):
        if match.start() != pos:
            raise ValueError(f"invalid duration {value!r} (examples: '30m', '24h', '7d', '2w')")
        total += int(match.group(1)) * _DURATION_UNITS[match.group(2).lower()]
        pos = match.end()
    if pos != len(s) or total <= 0:
        raise ValueError(f"invalid duration {value!r} (examples: '30m', '24h', '7d', '2w')")
    return total


def _normalize_forward_spec(
    item: Union[Tuple[str, int], Tuple[str, int, int], Dict[str, Any]],
) -> cluster_pb2.ForwardSpecMsg:
    if isinstance(item, dict):
        return cluster_pb2.ForwardSpecMsg(
            node=str(item["node"]),
            guest_port=int(item["guest_port"]),
            host_port=int(item.get("host_port", 0)),
        )
    if len(item) == 2:
        node, guest_port = item
        return cluster_pb2.ForwardSpecMsg(
            node=str(node), guest_port=int(guest_port), host_port=0
        )
    if len(item) == 3:
        node, guest_port, host_port = item
        return cluster_pb2.ForwardSpecMsg(
            node=str(node), guest_port=int(guest_port), host_port=int(host_port)
        )
    raise ValueError(f"invalid forward spec: {item!r}")


def _bound_forward_to_dict(f: cluster_pb2.BoundForwardMsg) -> Dict[str, Any]:
    return {
        "node": f.node,
        "guest_ip": f.guest_ip,
        "guest_port": int(f.guest_port),
        "host": f.host,
        "host_port": int(f.host_port),
        "url": f.url,
    }


async def _pipe_tcp_to_tunnel(
    tcp_reader: asyncio.StreamReader, tunnel_writer: TunnelWriter
) -> None:
    try:
        while True:
            data = await tcp_reader.read(32768)
            if not data:
                break
            tunnel_writer.write(data)
            await tunnel_writer.drain()
    except Exception:
        pass
    finally:
        await tunnel_writer._flush_eof()


async def _pipe_tunnel_to_tcp(
    tunnel_reader: TunnelReader, tcp_writer: asyncio.StreamWriter
) -> None:
    try:
        while True:
            data = await tunnel_reader.read(32768)
            if not data:
                break
            tcp_writer.write(data)
            await tcp_writer.drain()
    except Exception:
        pass
    finally:
        try:
            if tcp_writer.can_write_eof():
                tcp_writer.write_eof()
        except Exception:
            pass
        try:
            tcp_writer.close()
        except Exception:
            pass


class LocalTcpProxy:
    """Ephemeral local TCP listener backed by :meth:`ClusterInspection.open_connection`.

    Useful when handing an endpoint URL or ``(host, port)`` to external tools
    that require a TCP address (such as Playwright ``connect_over_cdp``,
    ``ssh -p``, ``psql``, or ``curl``) while still transporting every byte
    over the gRPC ``Tunnel`` bidi stream.
    """

    def __init__(
        self,
        inspection: "ClusterInspection",
        node: str,
        guest_port: int,
        *,
        host: str = "127.0.0.1",
        port: int = 0,
        scheme: str = "http",
    ) -> None:
        self._inspection = inspection
        self._node = node
        self._guest_port = int(guest_port)
        self._bind_host = host
        self._bind_port = int(port)
        self._scheme = scheme
        self._server: Optional[asyncio.AbstractServer] = None
        self._tasks: List[asyncio.Task[Any]] = []
        self.host: str = host
        self.port: int = int(port)
        self.url: str = ""

    async def _handle_client(
        self, tcp_reader: asyncio.StreamReader, tcp_writer: asyncio.StreamWriter
    ) -> None:
        try:
            t_reader, t_writer = await self._inspection.open_connection(
                self._node, self._guest_port
            )
        except Exception:
            tcp_writer.close()
            return
        try:
            await asyncio.gather(
                _pipe_tcp_to_tunnel(tcp_reader, t_writer),
                _pipe_tunnel_to_tcp(t_reader, tcp_writer),
                return_exceptions=True,
            )
        finally:
            t_writer.close()
            await t_writer.wait_closed()
            try:
                tcp_writer.close()
                await tcp_writer.wait_closed()
            except Exception:
                pass

    async def __aenter__(self) -> "LocalTcpProxy":
        def _on_conn(
            r: asyncio.StreamReader, w: asyncio.StreamWriter
        ) -> None:
            task = asyncio.create_task(self._handle_client(r, w))
            self._tasks.append(task)
            task.add_done_callback(
                lambda t: self._tasks.remove(t) if t in self._tasks else None
            )

        self._server = await asyncio.start_server(
            _on_conn, self._bind_host, self._bind_port
        )
        assert self._server.sockets
        sockname = self._server.sockets[0].getsockname()
        self.host = str(sockname[0])
        self.port = int(sockname[1])
        self.url = f"{self._scheme}://{self.host}:{self.port}"
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.close()

    async def close(self) -> None:
        if self._server is not None:
            self._server.close()
            await self._server.wait_closed()
            self._server = None
        for task in list(self._tasks):
            task.cancel()
        if self._tasks:
            await asyncio.gather(*self._tasks, return_exceptions=True)
            self._tasks.clear()


def _prefix_cwd(path: str) -> str:
    """Makes a relative host path absolute relative to caller cwd WITHOUT
    lexically collapsing `..`, preserving OS symlink traversal semantics."""
    if os.path.isabs(path):
        return path
    return os.path.join(os.getcwd(), path)


def _resolve_local_cluster_selector(selector: str, is_local: bool) -> str:
    """Resolves filesystem-path cluster selectors against caller cwd for local
    daemons while preserving symbolic run IDs and names (including names
    containing '/' such as 'nightly/network')."""
    if not is_local or not selector or os.path.isabs(selector):
        return selector
    if os.path.isfile(os.path.join(selector, "cluster.json")):
        return _prefix_cwd(selector)
    return selector


class ClusterInspection:
    """Async context manager holding a read-only historical inspection fork
    with zero-port gRPC bidirectional TCP streams (and optional host TCP forwards)."""

    def __init__(
        self,
        *,
        cluster: Optional[str],
        at_ms: int = 0,
        forward: Sequence[
            Union[Tuple[str, int], Tuple[str, int, int], Dict[str, Any]]
        ] = (),
        bind: str = "127.0.0.1",
        grpc_client: Optional[AsyncGrpcClient] = None,
        rewind_bin: Optional[str] = None,
        target: Optional[str] = None,
        socket_path: Optional[str] = None,
        dedicated: bool = False,
    ) -> None:
        self._cluster_ref = cluster
        self._specs = [_normalize_forward_spec(f) for f in forward]
        self._at_ms_req = int(at_ms)
        self._bind = bind
        self._owns_client = grpc_client is None
        if dedicated:
            resolved_target = None
            resolved_socket = None
        else:
            resolved_target = target or os.environ.get("REWIND_GRPC_TARGET")
            resolved_socket = (
                "auto"
                if socket_path == "auto"
                else (socket_path or os.environ.get("REWIND_CLUSTER_SOCK"))
            )
        self._grpc = grpc_client or AsyncGrpcClient(
            rewind_bin=rewind_bin,
            target=resolved_target,
            socket_path=resolved_socket,
        )
        self._cluster_ref = (
            _resolve_local_cluster_selector(cluster, self._grpc.is_local_target)
            if cluster is not None
            else None
        )
        self.id: Optional[int] = None
        self.cluster: str = cluster or ""
        self.at_ms: int = int(at_ms)
        self.read_only_fork: bool = True
        self.nodes: List[str] = []
        self.forwards: List[Dict[str, Any]] = []

    async def __aenter__(self) -> "ClusterInspection":
        req = cluster_pb2.OpenInspectionRequest(
            at_ms=self._at_ms_req,
            forwards=self._specs,
            bind=self._bind,
        )
        if self._cluster_ref is not None:
            req.cluster = self._cluster_ref
        resp = await self._grpc.invoke(lambda s: s.OpenInspection(req))
        self.id = int(resp.id)
        self.cluster = resp.cluster
        self.at_ms = int(resp.at_ms)
        self.read_only_fork = bool(resp.read_only_fork)
        self.nodes = list(resp.nodes)
        self.forwards = [_bound_forward_to_dict(f) for f in resp.forwards]
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.close()

    async def open_connection(
        self, node: str, guest_port: int
    ) -> Tuple[TunnelReader, TunnelWriter]:
        """Opens a direct full-duplex Python async stream to ``node:guest_port``
        over gRPC ``Tunnel`` with zero local TCP ports required."""
        if self.id is None:
            raise ClusterError("inspection session is not open")
        return await self._grpc.open_tunnel(self.id, node, guest_port)

    def local_proxy(
        self,
        node: str,
        guest_port: int,
        *,
        host: str = "127.0.0.1",
        port: int = 0,
        scheme: str = "http",
    ) -> LocalTcpProxy:
        """Returns an async context manager binding an ephemeral loopback TCP
        proxy backed by :meth:`open_connection` (for Playwright CDP, ``ssh``, etc.)."""
        return LocalTcpProxy(
            self, node, guest_port, host=host, port=port, scheme=scheme
        )

    async def close(self) -> None:
        try:
            if self.id is not None:
                inspect_id = self.id
                self.id = None
                try:
                    await self._grpc.invoke(
                        lambda s: s.CloseInspection(
                            cluster_pb2.CloseInspectionRequest(id=inspect_id)
                        )
                    )
                except Exception:
                    pass
        finally:
            if self._owns_client:
                await self._grpc.close()

    def _find(self, node: str, guest_port: int) -> Dict[str, Any]:
        for f in self.forwards:
            if f["node"] == node and int(f["guest_port"]) == int(guest_port):
                return f
        raise KeyError(f"no forward registered for {node}:{guest_port}")

    def port(self, node: str, guest_port: int) -> int:
        return int(self._find(node, guest_port)["host_port"])

    def addr(self, node: str, guest_port: int) -> Tuple[str, int]:
        f = self._find(node, guest_port)
        return (str(f["host"]), int(f["host_port"]))

    def url(self, node: str, guest_port: int, scheme: str = "http") -> str:
        host, port = self.addr(node, guest_port)
        return f"{scheme}://{host}:{port}"


class Cluster:
    """Async interactive controller for a deterministic multi-node Rewind VM cluster."""

    def __init__(
        self,
        name: str = "cluster",
        *,
        subnet: str = "10.0.0.0/24",
        latency_ms: Optional[int] = 1,
        latency_us: Optional[int] = None,
        jitter_ms: Optional[int] = None,
        jitter_us: Optional[int] = None,
        drop_ppm: int = 0,
        duplicate_ppm: int = 0,
        mem_mib: int = 128,
        cores: int = 1,
        stop_when: str = "driver",
        max_virtual_ms: int = 60_000,
        slice_us: Optional[int] = None,
        packages: Optional[Sequence[str]] = None,
        seed: Optional[int] = None,
        schedule: Optional[int] = None,
        epoch: Optional[int] = None,
        faults: Optional[Sequence[Dict[str, Any]]] = None,
        fault_window_from_ms: Optional[int] = None,
        fault_window_until_ms: Optional[int] = None,
        nemesis: Optional[Union[Nemesis, Dict[str, Any]]] = None,
        nemesis_enabled: Optional[bool] = None,
        buggify: Optional[bool] = None,
        keyframes: Optional[bool] = None,
        echo: bool = False,
        wall_timeout_ms: Optional[int] = None,
        clock: Optional[str] = None,
        cpu: Optional[str] = None,
        rewind_bin: Optional[str] = None,
        target: Optional[str] = None,
        socket_path: Optional[str] = None,
        dedicated: bool = False,
    ) -> None:
        self.name = name
        self._network: Dict[str, Any] = {
            "subnet": subnet,
            "drop_ppm": drop_ppm,
            "duplicate_ppm": duplicate_ppm,
        }
        if latency_us is not None:
            self._network["latency_us"] = latency_us
        elif latency_ms is not None:
            self._network["latency_ms"] = latency_ms
        if jitter_us is not None:
            self._network["jitter_us"] = jitter_us
        elif jitter_ms is not None:
            self._network["jitter_ms"] = jitter_ms

        self._mem_mib = mem_mib
        self._cores = cores
        self._stop_when = stop_when
        self._max_virtual_ms = max_virtual_ms
        self._slice_us = slice_us
        self._packages = list(packages) if packages is not None else []
        self._seed = seed
        self._schedule = schedule
        self._epoch = epoch
        self._faults = list(faults) if faults is not None else []
        self._fault_window_from_ms = fault_window_from_ms
        self._fault_window_until_ms = fault_window_until_ms
        self._nemesis = nemesis.to_dict() if isinstance(nemesis, Nemesis) else nemesis
        self._nemesis_enabled = nemesis_enabled
        self._buggify = buggify
        self._keyframes = keyframes
        self._echo = echo
        self._wall_timeout_ms = wall_timeout_ms
        if dedicated:
            resolved_target = None
            resolved_socket = None
        else:
            resolved_target = target or os.environ.get("REWIND_GRPC_TARGET")
            resolved_socket = (
                "auto"
                if socket_path == "auto"
                else (socket_path or os.environ.get("REWIND_CLUSTER_SOCK"))
            )
        explicit_server_opts = clock is not None or cpu is not None
        self._grpc = AsyncGrpcClient(
            rewind_bin=rewind_bin,
            target=resolved_target,
            socket_path=resolved_socket,
            clock=clock or os.environ.get("REWIND_CLOCK"),
            cpu=cpu,
            strict_server_options=explicit_server_opts,
        )

        self._nodes: List[Dict[str, Any]] = []
        self._links: List[Dict[str, Any]] = []
        self._started = False
        self._finished = False
        self.result: Optional[Dict[str, Any]] = None

    def _host_path(self, path: Union[str, os.PathLike[str]]) -> str:
        raw = os.fspath(path)
        if self._grpc.is_local_target:
            return _prefix_cwd(raw)
        return raw

    def _resolve_cluster(self, cluster: Optional[str]) -> Optional[str]:
        if cluster is not None:
            return _resolve_local_cluster_selector(cluster, self._grpc.is_local_target)
        if self._finished and isinstance(self.result, dict):
            run_id = self.result.get("id")
            if isinstance(run_id, str) and run_id:
                return run_id
        return None

    def add_node(
        self,
        name: str,
        command: Union[str, Sequence[str]],
        *,
        ip: Optional[str] = None,
        role: str = "service",
        zone: Optional[str] = None,
        rack: Optional[str] = None,
        dc: Optional[str] = None,
        root: Optional[str] = None,
        packages: Optional[Sequence[str]] = None,
        env: Optional[Union[Dict[str, str], Sequence[str]]] = None,
        cwd: Optional[str] = None,
        uid: Optional[int] = None,
        gid: Optional[int] = None,
        mem_mib: Optional[int] = None,
        cores: Optional[int] = None,
        clock_skew_ms: int = 0,
        clock_drift_ppm: int = 0,
        display: bool = False,
        display_width: Optional[int] = None,
        display_height: Optional[int] = None,
        disk_mib: Optional[int] = None,
        disk_image: Optional[Union[str, os.PathLike[str]]] = None,
        disk_mount: Optional[str] = None,
        nested_kvm: bool = False,
        files: Optional[Dict[str, str]] = None,
    ) -> NodeHandle:
        """Registers a node before calling :meth:`start`."""
        if self._started:
            raise ClusterError("cannot add nodes after cluster.start()")
        cmd = ["/bin/sh", "-c", command] if isinstance(command, str) else list(command)
        env_list: List[str] = []
        if isinstance(env, dict):
            env_list = [f"{k}={v}" for k, v in env.items()]
        elif env is not None:
            env_list = list(env)
        file_list = (
            [{"path": p, "contents": c} for p, c in files.items()] if files else []
        )
        node: Dict[str, Any] = {
            "name": name,
            "role": role,
            "command": cmd,
            "env": env_list,
            "clock_skew_ms": clock_skew_ms,
            "clock_drift_ppm": clock_drift_ppm,
            "files": file_list,
        }
        if ip is not None:
            node["ip"] = ip
        if zone is not None:
            node["zone"] = zone
        if rack is not None:
            node["rack"] = rack
        if dc is not None:
            node["dc"] = dc
        if root is not None:
            node["root"] = self._host_path(root)
        if packages is not None:
            node["packages"] = list(packages)
        if cwd is not None:
            node["cwd"] = cwd
        if uid is not None:
            node["uid"] = uid
        if gid is not None:
            node["gid"] = gid
        if mem_mib is not None:
            node["mem_mib"] = mem_mib
        if cores is not None:
            node["cores"] = cores
        if display:
            node["display"] = True
        if display_width is not None:
            node["display_width"] = display_width
        if display_height is not None:
            node["display_height"] = display_height
        if disk_mib is not None:
            node["disk_mib"] = disk_mib
        if disk_image is not None:
            node["disk_image"] = os.fspath(disk_image)
        if disk_mount is not None:
            node["disk_mount"] = disk_mount
        if nested_kvm:
            node["nested_kvm"] = True
        self._nodes.append(node)
        return NodeHandle(self, name)

    def add_link(
        self,
        src: str,
        dst: str,
        *,
        latency_ms: Optional[int] = None,
        latency_us: Optional[int] = None,
        jitter_ms: Optional[int] = None,
        jitter_us: Optional[int] = None,
        drop_ppm: Optional[int] = None,
        bidirectional: bool = True,
    ) -> None:
        """Adds an initial link override before :meth:`start`."""
        pairs = [(src, dst), (dst, src)] if bidirectional else [(src, dst)]
        for a, b in pairs:
            entry: Dict[str, Any] = {"from": a, "to": b}
            if latency_ms is not None:
                entry["latency_ms"] = latency_ms
            if latency_us is not None:
                entry["latency_us"] = latency_us
            if jitter_ms is not None:
                entry["jitter_ms"] = jitter_ms
            if jitter_us is not None:
                entry["jitter_us"] = jitter_us
            if drop_ppm is not None:
                entry["drop_ppm"] = drop_ppm
            self._links.append(entry)

    def node(self, name: str) -> NodeHandle:
        """Returns a :class:`NodeHandle` for ``name`` (useful after :meth:`from_snapshot`)."""
        return NodeHandle(self, name)

    async def start(self) -> Dict[str, Any]:
        """Boots all configured VMs and begins deterministic recording."""
        if not self._nodes:
            raise ClusterError("add at least one node before calling start()")
        params: Dict[str, Any] = {
            "name": self.name,
            "mem_mib": self._mem_mib,
            "cores": self._cores,
            "stop_when": self._stop_when,
            "max_virtual_ms": self._max_virtual_ms,
            "echo": self._echo,
            "network": self._network,
            "links": self._links,
            "packages": self._packages,
            "nodes": self._nodes,
        }
        if self._slice_us is not None:
            params["slice_us"] = self._slice_us
        if self._seed is not None:
            params["seed"] = self._seed
        if self._schedule is not None:
            params["schedule"] = self._schedule
        if self._epoch is not None:
            params["epoch"] = self._epoch
        if self._faults:
            params["faults"] = self._faults
        if self._fault_window_from_ms is not None:
            params["fault_window_from_ms"] = self._fault_window_from_ms
        if self._fault_window_until_ms is not None:
            params["fault_window_until_ms"] = self._fault_window_until_ms
        if self._nemesis is not None:
            params["nemesis"] = self._nemesis
        if self._nemesis_enabled is not None:
            params["nemesis_enabled"] = self._nemesis_enabled
        if self._buggify is not None:
            params["buggify"] = self._buggify
        if self._keyframes is not None:
            params["keyframes"] = self._keyframes
        if self._wall_timeout_ms is not None:
            params["wall_timeout_ms"] = self._wall_timeout_ms

        resp = await self._grpc.invoke(
            lambda s: s.Start(cluster_pb2.StartRequest(params_json=json.dumps(params)))
        )
        self._started = True
        self._finished = False
        self.result = None
        return json.loads(resp.json)

    async def status(self) -> Dict[str, Any]:
        resp = await self._grpc.invoke(lambda s: s.Status(cluster_pb2.Empty()))
        return json.loads(resp.json)

    async def advance(
        self,
        *,
        ms: Optional[int] = None,
        us: Optional[int] = None,
        ns: Optional[int] = None,
        until_ms: Optional[int] = None,
        wall_timeout_ms: Optional[int] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.AdvanceRequest()
        if ms is not None:
            req.ms = int(ms)
        if us is not None:
            req.us = int(us)
        if ns is not None:
            req.ns = int(ns)
        if until_ms is not None:
            req.until_ms = int(until_ms)
        if wall_timeout_ms is not None:
            req.wall_timeout_ms = int(wall_timeout_ms)
        resp = await self._grpc.invoke(lambda s: s.Advance(req))
        return json.loads(resp.json)

    async def wait_signal(
        self,
        name: Optional[str] = None,
        *,
        names: Optional[Sequence[str]] = None,
        node: Optional[str] = None,
        nodes: Optional[Sequence[str]] = None,
        barrier: Optional[bool] = None,
        timeout_ms: Optional[int] = 10_000,
        from_start: bool = False,
        wall_timeout_ms: Optional[int] = None,
        detect_deadlock: bool = True,
        check: bool = True,
    ) -> Optional[SignalEvent]:
        """Waits for a guest to hit ``http://rewind/signal/<name>`` or ``/barrier/<name>``."""
        req = cluster_pb2.WaitSignalRequest(
            from_start=bool(from_start),
            detect_deadlock=bool(detect_deadlock),
        )
        if name is not None:
            req.name = name
        if names is not None:
            req.names.extend(names)
        if node is not None:
            req.node = node
        if nodes is not None:
            req.nodes.extend(nodes)
        if barrier is not None:
            req.barrier = bool(barrier)
        if timeout_ms is not None:
            req.timeout_ms = int(timeout_ms)
        if wall_timeout_ms is not None:
            req.wall_timeout_ms = int(wall_timeout_ms)
        resp = await self._grpc.invoke(lambda s: s.WaitSignal(req))
        res = json.loads(resp.json)
        if res.get("matched") and res.get("signal") is not None:
            return SignalEvent.from_dict(res["signal"])
        if check:
            if res.get("deadlock") is not None:
                raise DeadlockError(res["deadlock"])
            wanted = list(names) if names is not None else ([name] if name else ["*"])
            at_ms = int(res["cluster_ns"]) / 1_000_000.0
            extras: List[str] = []
            bars = res.get("waiting_barriers") or []
            if bars:
                extras.append(
                    "parked barriers: "
                    + ", ".join(f"{b['node']}:{b['name']}" for b in bars)
                )
            unconsumed = res.get("unconsumed_signals") or []
            if unconsumed:
                extras.append(
                    "unconsumed signals: "
                    + ", ".join(
                        f"{s['node']}:{'barrier' if s.get('barrier') else 'signal'}:{s['name']}"
                        for s in unconsumed
                    )
                )
            suffix = f" ({'; '.join(extras)})" if extras else ""
            raise AssertionError(
                f"timed out waiting for signal {wanted!r} at {at_ms:.1f}ms{suffix}"
            )
        return None

    async def wait_probe(
        self,
        name: Optional[str] = None,
        *,
        names: Optional[Sequence[str]] = None,
        node: Optional[str] = None,
        nodes: Optional[Sequence[str]] = None,
        min_hits: Optional[int] = None,
        timeout_ms: Optional[int] = 10_000,
        from_start: bool = False,
        wall_timeout_ms: Optional[int] = None,
        detect_deadlock: bool = True,
        check: bool = True,
    ) -> Optional[ProbeEvent]:
        """Waits for a zero-exit ``/dev/rewind-cov`` (or legacy HTTP ``/probe/``)
        probe to reach its hit threshold and pauses on that exact slice boundary.

        When ``min_hits`` is ``None`` and ``from_start`` is ``False``, waits for
        the next hit (``current_hits + 1``); when ``from_start`` is ``True``,
        returns immediately if the probe was already hit (``>= 1``). When
        ``min_hits`` is given, waits until total hits across the watched nodes
        reach at least ``min_hits``.
        """
        req = cluster_pb2.WaitProbeRequest(
            from_start=bool(from_start),
            detect_deadlock=bool(detect_deadlock),
        )
        if name is not None:
            req.name = name
        if names is not None:
            req.names.extend(names)
        if node is not None:
            req.node = node
        if nodes is not None:
            req.nodes.extend(nodes)
        if min_hits is not None:
            req.min_hits = int(min_hits)
        if timeout_ms is not None:
            req.timeout_ms = int(timeout_ms)
        if wall_timeout_ms is not None:
            req.wall_timeout_ms = int(wall_timeout_ms)
        resp = await self._grpc.invoke(lambda s: s.WaitProbe(req))
        res = json.loads(resp.json)
        if res.get("matched") and res.get("probe") is not None:
            return ProbeEvent.from_dict(res["probe"])
        if check:
            if res.get("deadlock") is not None:
                raise DeadlockError(res["deadlock"])
            wanted = list(names) if names is not None else ([name] if name else [])
            at_ms = int(res["cluster_ns"]) / 1_000_000.0
            extras: List[str] = []
            bars = res.get("waiting_barriers") or []
            if bars:
                extras.append(
                    "parked barriers: "
                    + ", ".join(f"{b['node']}:{b['name']}" for b in bars)
                )
            suffix = f" ({'; '.join(extras)})" if extras else ""
            raise AssertionError(
                f"timed out waiting for probe {wanted!r} at {at_ms:.1f}ms{suffix}"
            )
        return None

    async def release(
        self,
        name: str,
        body: Any = None,
        *,
        node: Optional[str] = None,
        status: int = 200,
    ) -> Dict[str, Any]:
        """Releases guests blocked on ``http://rewind/barrier/<name>`` with ``body``."""
        if body is None:
            raw_body = b""
            content_type = "application/x-rewind-empty"
        elif isinstance(body, bytes):
            raw_body = body
            content_type = "application/octet-stream"
        elif isinstance(body, str):
            raw_body = body.encode("utf-8")
            content_type = "text/plain; charset=utf-8"
        else:
            raw_body = json.dumps(body).encode("utf-8")
            content_type = "application/json"

        req = cluster_pb2.ReleaseRequest(
            name=name,
            status=int(status),
            content_type=content_type,
            body=raw_body,
        )
        if node is not None:
            req.node = node
        resp = await self._grpc.invoke(lambda s: s.Release(req))
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
            "released": int(resp.released),
        }

    async def signals(self, *, since: int = 0) -> List[SignalEvent]:
        """Returns all recorded ``http://rewind`` signals with ``seq > since``."""
        resp = await self._grpc.invoke(
            lambda s: s.Signals(cluster_pb2.SignalsRequest(since=int(since)))
        )
        res = json.loads(resp.json)
        return [SignalEvent.from_dict(d) for d in res.get("signals", [])]

    async def wait_exit(
        self,
        node: Optional[str] = None,
        *,
        timeout_ms: Optional[int] = 30_000,
        wall_timeout_ms: Optional[int] = None,
        detect_deadlock: bool = True,
        check: bool = True,
    ) -> Dict[str, Any]:
        req = cluster_pb2.WaitExitRequest(detect_deadlock=bool(detect_deadlock))
        if node is not None:
            req.node = node
        if timeout_ms is not None:
            req.timeout_ms = int(timeout_ms)
        if wall_timeout_ms is not None:
            req.wall_timeout_ms = int(wall_timeout_ms)
        resp = await self._grpc.invoke(lambda s: s.WaitExit(req))
        res = json.loads(resp.json)
        if check and not res.get("exited") and res.get("deadlock") is not None:
            raise DeadlockError(res["deadlock"])
        return res

    async def partition(
        self,
        a: Iterable[str],
        b: Optional[Iterable[str]] = None,
        *,
        symmetric: bool = True,
    ) -> Dict[str, Any]:
        req = cluster_pb2.PartitionRequest(
            a=list(a),
            has_b=b is not None,
            symmetric=bool(symmetric),
        )
        if b is not None:
            req.b.extend(b)
        resp = await self._grpc.invoke(lambda s: s.Partition(req))
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
            "blocked_links": int(resp.blocked_links),
        }

    async def heal(
        self,
        a: Optional[Iterable[str]] = None,
        b: Optional[Iterable[str]] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.HealRequest(has_a=a is not None, has_b=b is not None)
        if a is not None:
            req.a.extend(a)
        if b is not None:
            req.b.extend(b)
        resp = await self._grpc.invoke(lambda s: s.Heal(req))
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def set_link(
        self,
        src: str,
        dst: str,
        *,
        latency_ms: Optional[int] = None,
        latency_us: Optional[int] = None,
        jitter_ms: Optional[int] = None,
        jitter_us: Optional[int] = None,
        drop_ppm: Optional[int] = None,
        duplicate_ppm: Optional[int] = None,
        bidirectional: bool = True,
    ) -> Dict[str, Any]:
        req = cluster_pb2.SetLinkRequest(
            **{"from": src, "to": dst, "bidirectional": bool(bidirectional)}
        )
        if latency_ms is not None:
            req.latency_ms = int(latency_ms)
        if latency_us is not None:
            req.latency_us = int(latency_us)
        if jitter_ms is not None:
            req.jitter_ms = int(jitter_ms)
        if jitter_us is not None:
            req.jitter_us = int(jitter_us)
        if drop_ppm is not None:
            req.drop_ppm = int(drop_ppm)
        if duplicate_ppm is not None:
            req.duplicate_ppm = int(duplicate_ppm)
        resp = await self._grpc.invoke(lambda s: s.SetLink(req))
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def crash(self, node: str) -> Dict[str, Any]:
        resp = await self._grpc.invoke(
            lambda s: s.Crash(cluster_pb2.NodeRequest(node=node))
        )
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
            "boot_count": int(resp.boot_count),
        }

    async def restart(self, node: str) -> Dict[str, Any]:
        resp = await self._grpc.invoke(
            lambda s: s.Restart(cluster_pb2.NodeRequest(node=node))
        )
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
            "boot_count": int(resp.boot_count),
        }

    async def disk_stats(self, node: str) -> Optional[Dict[str, Any]]:
        """Returns I/O and power-loss cache statistics for ``node``'s paravirtual
        disk (``/dev/rwd0``), or ``None`` if no disk was attached."""
        resp = await self._grpc.invoke(
            lambda s: s.DiskStats(cluster_pb2.NodeRequest(node=node))
        )
        return json.loads(resp.json).get("disk")

    async def set_disk_faults(
        self,
        node: str,
        faults: Optional[DiskFaults] = None,
        *,
        seed: int = 0,
        read_latency_us: int = 0,
        write_latency_us: int = 0,
        flush_latency_us: int = 0,
        jitter_us: int = 0,
        partial_flush_on_crash_ppm: int = 0,
        torn_write_on_crash_ppm: int = 0,
        io_error_ppm: int = 0,
    ) -> Dict[str, Any]:
        """Configures deterministic disk fault injection on ``node``'s virtual disk."""
        cfg = faults if faults is not None else DiskFaults(
            seed=seed,
            read_latency_us=read_latency_us,
            write_latency_us=write_latency_us,
            flush_latency_us=flush_latency_us,
            jitter_us=jitter_us,
            partial_flush_on_crash_ppm=partial_flush_on_crash_ppm,
            torn_write_on_crash_ppm=torn_write_on_crash_ppm,
            io_error_ppm=io_error_ppm,
        )
        req = cluster_pb2.SetDiskFaultsRequest(
            node=node,
            seed=int(cfg.seed),
            read_latency_us=int(cfg.read_latency_us),
            write_latency_us=int(cfg.write_latency_us),
            flush_latency_us=int(cfg.flush_latency_us),
            jitter_us=int(cfg.jitter_us),
            partial_flush_on_crash_ppm=int(cfg.partial_flush_on_crash_ppm),
            torn_write_on_crash_ppm=int(cfg.torn_write_on_crash_ppm),
            io_error_ppm=int(cfg.io_error_ppm),
        )
        resp = await self._grpc.invoke(lambda s: s.SetDiskFaults(req))
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def clog_link(
        self,
        src: str,
        dst: str,
        *,
        duration_ms: Optional[int] = None,
        duration_us: Optional[int] = None,
        duration_ns: Optional[int] = None,
        bidirectional: bool = True,
    ) -> Dict[str, Any]:
        req = cluster_pb2.ClogLinkRequest(
            **{"from": src, "to": dst, "bidirectional": bool(bidirectional)}
        )
        if duration_ms is not None:
            req.duration_ms = int(duration_ms)
        if duration_us is not None:
            req.duration_us = int(duration_us)
        if duration_ns is not None:
            req.duration_ns = int(duration_ns)
        resp = await self._grpc.invoke(lambda s: s.ClogLink(req))
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
            "until_ns": int(resp.until_ns),
        }

    async def unclog_link(
        self, src: str, dst: str, *, bidirectional: bool = True
    ) -> Dict[str, Any]:
        req = cluster_pb2.UnclogLinkRequest(
            **{"from": src, "to": dst, "bidirectional": bool(bidirectional)}
        )
        resp = await self._grpc.invoke(lambda s: s.UnclogLink(req))
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def clog_node(
        self,
        node: str,
        *,
        duration_ms: Optional[int] = None,
        duration_us: Optional[int] = None,
        duration_ns: Optional[int] = None,
        mode: str = "all",
    ) -> Dict[str, Any]:
        req = cluster_pb2.ClogNodeRequest(node=node, mode=mode)
        if duration_ms is not None:
            req.duration_ms = int(duration_ms)
        if duration_us is not None:
            req.duration_us = int(duration_us)
        if duration_ns is not None:
            req.duration_ns = int(duration_ns)
        resp = await self._grpc.invoke(lambda s: s.ClogNode(req))
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
            "until_ns": int(resp.until_ns),
        }

    async def unclog(self, node: Optional[str] = None) -> Dict[str, Any]:
        req = cluster_pb2.OptionalNodeRequest()
        if node is not None:
            req.node = node
        resp = await self._grpc.invoke(lambda s: s.Unclog(req))
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def pause(self, node: str) -> Dict[str, Any]:
        resp = await self._grpc.invoke(
            lambda s: s.Pause(cluster_pb2.NodeRequest(node=node))
        )
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def resume(self, node: str) -> Dict[str, Any]:
        resp = await self._grpc.invoke(
            lambda s: s.Resume(cluster_pb2.NodeRequest(node=node))
        )
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def step_clock(
        self,
        node: str,
        *,
        delta_ms: Optional[int] = None,
        delta_us: Optional[int] = None,
        delta_ns: Optional[int] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.StepClockRequest(node=node)
        if delta_ms is not None:
            req.delta_ms = int(delta_ms)
        if delta_us is not None:
            req.delta_us = int(delta_us)
        if delta_ns is not None:
            req.delta_ns = int(delta_ns)
        resp = await self._grpc.invoke(lambda s: s.StepClock(req))
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def set_clock_drift(self, node: str, drift_ppm: int) -> Dict[str, Any]:
        resp = await self._grpc.invoke(
            lambda s: s.SetClockDrift(
                cluster_pb2.SetClockDriftRequest(
                    node=node, drift_ppm=int(drift_ppm)
                )
            )
        )
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def set_nemesis(self, enabled: bool) -> Dict[str, Any]:
        resp = await self._grpc.invoke(
            lambda s: s.SetNemesis(
                cluster_pb2.ToggleRequest(enabled=bool(enabled))
            )
        )
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
            "nemesis_enabled": bool(resp.enabled),
        }

    async def set_buggify(self, enabled: bool) -> Dict[str, Any]:
        resp = await self._grpc.invoke(
            lambda s: s.SetBuggify(
                cluster_pb2.ToggleRequest(enabled=bool(enabled))
            )
        )
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
            "buggify_enabled": bool(resp.enabled),
        }

    async def probes(self, cluster: Optional[str] = None) -> Dict[str, int]:
        req = cluster_pb2.OptionalClusterRequest()
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.Probes(req))
        return {str(k): int(v) for k, v in resp.probes.items()}

    async def buggify_sites(self, cluster: Optional[str] = None) -> Dict[str, bool]:
        req = cluster_pb2.OptionalClusterRequest()
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.BuggifySites(req))
        return {str(k): bool(v) for k, v in resp.sites.items()}

    async def coverage(self, node: Optional[str] = None) -> Dict[str, Any]:
        """Every node's coverage so far (or ``node``'s), read straight from its
        coverage region with no exit: ``{name: {"probes", "buggify_sites",
        "buggify", "features", "edges_taken", "modules", "stats"}}``, where
        ``probes`` maps each probe hit to its exact count and ``modules`` lists
        each instrumented module's ``{"key", "edges", "taken"}``."""
        req = cluster_pb2.OptionalNodeRequest()
        if node is not None:
            req.node = node
        resp = await self._grpc.invoke(lambda s: s.Coverage(req))
        return json.loads(resp.json)["nodes"]

    async def nodes_in(
        self,
        *,
        zone: Optional[str] = None,
        rack: Optional[str] = None,
        dc: Optional[str] = None,
    ) -> List[str]:
        if self._started:
            nodes_info = (await self.status()).get("nodes", [])
        else:
            nodes_info = self._nodes
        out: List[str] = []
        for n in nodes_info:
            if zone is not None and n.get("zone") != zone:
                continue
            if rack is not None and n.get("rack") != rack:
                continue
            if dc is not None and n.get("dc") != dc:
                continue
            out.append(str(n["name"]))
        return out

    async def partition_zone(
        self, zone: str, *, symmetric: bool = True
    ) -> Dict[str, Any]:
        members = await self.nodes_in(zone=zone)
        if not members:
            raise ClusterError(f"no nodes in zone {zone!r}")
        return await self.partition(members, None, symmetric=symmetric)

    async def crash_zone(self, zone: str) -> List[Dict[str, Any]]:
        members = await self.nodes_in(zone=zone)
        if not members:
            raise ClusterError(f"no nodes in zone {zone!r}")
        return [await self.crash(name) for name in members]

    async def restart_zone(self, zone: str) -> List[Dict[str, Any]]:
        members = await self.nodes_in(zone=zone)
        if not members:
            raise ClusterError(f"no nodes in zone {zone!r}")
        return [await self.restart(name) for name in members]

    async def pause_zone(self, zone: str) -> List[Dict[str, Any]]:
        members = await self.nodes_in(zone=zone)
        if not members:
            raise ClusterError(f"no nodes in zone {zone!r}")
        return [await self.pause(name) for name in members]

    async def resume_zone(self, zone: str) -> List[Dict[str, Any]]:
        members = await self.nodes_in(zone=zone)
        if not members:
            raise ClusterError(f"no nodes in zone {zone!r}")
        return [await self.resume(name) for name in members]

    async def send_input(self, node: str, data: Union[str, bytes]) -> Dict[str, Any]:
        raw = data if isinstance(data, bytes) else data.encode("utf-8")
        resp = await self._grpc.invoke(
            lambda s: s.SendInput(
                cluster_pb2.SendInputRequest(node=node, data=raw)
            )
        )
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def send_hid(
        self, node: str, events: Sequence[Tuple[int, int, int]]
    ) -> Dict[str, Any]:
        msgs = [
            cluster_pb2.HidEventMsg(
                event_type=int(t), code=int(c), value=int(v)
            )
            for t, c, v in events
        ]
        resp = await self._grpc.invoke(
            lambda s: s.SendHid(
                cluster_pb2.SendHidRequest(node=node, events=msgs)
            )
        )
        return {
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def mouse_move(
        self, node: str, x: int, y: int, *, width: int = 1280, height: int = 720
    ) -> Dict[str, Any]:
        return await self.send_hid(
            node, hid.abs_move_events(x, y, width=width, height=height)
        )

    async def click(
        self,
        node: str,
        x: int,
        y: int,
        *,
        button: str = "left",
        width: int = 1280,
        height: int = 720,
        move_ms: int = 20,
        hold_ms: int = 30,
    ) -> Dict[str, Any]:
        btn = hid.button_code(button)
        await self.mouse_move(node, x, y, width=width, height=height)
        if move_ms > 0:
            await self.advance(ms=move_ms)
        await self.send_hid(
            node, [(hid.EV_KEY, btn, 1), (hid.EV_SYN, hid.SYN_REPORT, 0)]
        )
        if hold_ms > 0:
            await self.advance(ms=hold_ms)
        return await self.send_hid(
            node, [(hid.EV_KEY, btn, 0), (hid.EV_SYN, hid.SYN_REPORT, 0)]
        )

    async def key(
        self, node: str, key_name: str, *, hold_ms: int = 20
    ) -> Dict[str, Any]:
        code = hid.key_code(key_name)
        await self.send_hid(
            node, [(hid.EV_KEY, code, 1), (hid.EV_SYN, hid.SYN_REPORT, 0)]
        )
        if hold_ms > 0:
            await self.advance(ms=hold_ms)
        return await self.send_hid(
            node, [(hid.EV_KEY, code, 0), (hid.EV_SYN, hid.SYN_REPORT, 0)]
        )

    async def type_text(self, node: str, text: str, *, delay_ms: int = 15) -> None:
        for ch in text:
            press, release = hid.char_press_release(ch)
            await self.send_hid(node, press)
            if delay_ms > 0:
                await self.advance(ms=delay_ms)
            await self.send_hid(node, release)
            if delay_ms > 0:
                await self.advance(ms=delay_ms)

    async def logs(
        self,
        node: str,
        *,
        stream: str = "output",
        since: int = 0,
        step: Optional[int] = None,
        cluster: Optional[str] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.LogsRequest(
            node=node, stream=stream, since=int(since)
        )
        if step is not None:
            req.step = int(step)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.Logs(req))
        return {"lines": list(resp.lines), "next_offset": int(resp.next_offset)}

    async def net_events(
        self,
        *,
        since: int = 0,
        node: Optional[str] = None,
        faults: bool = False,
        drops: bool = False,
        from_ms: Optional[int] = None,
        to_ms: Optional[int] = None,
        cluster: Optional[str] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.NetEventsRequest(
            since=int(since), faults=bool(faults), drops=bool(drops)
        )
        if node is not None:
            req.node = node
        if from_ms is not None:
            req.from_ms = int(from_ms)
        if to_ms is not None:
            req.to_ms = int(to_ms)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.NetEvents(req))
        return json.loads(resp.json)

    async def ps(
        self,
        node: str,
        *,
        step: Optional[int] = None,
        all: bool = False,
        cluster: Optional[str] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.PsRequest(node=node, all=bool(all))
        if step is not None:
            req.step = int(step)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.Ps(req))
        return json.loads(resp.json)

    async def events(
        self,
        node: str,
        *,
        from_step: Optional[int] = None,
        to_step: Optional[int] = None,
        cluster: Optional[str] = None,
    ) -> List[Dict[str, Any]]:
        req = cluster_pb2.EventsRequest(node=node)
        if from_step is not None:
            req.from_step = int(from_step)
        if to_step is not None:
            req.to_step = int(to_step)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.Events(req))
        return list(json.loads(resp.json).get("events", []))

    async def cat_bytes(
        self,
        node: str,
        path: str,
        *,
        pid: Optional[int] = None,
        step: Optional[int] = None,
        cluster: Optional[str] = None,
    ) -> bytes:
        req = cluster_pb2.CatRequest(node=node, path=path)
        if pid is not None:
            req.pid = int(pid)
        if step is not None:
            req.step = int(step)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.Cat(req))
        if not resp.found:
            raise FileNotFoundError(resp.error or f"{node}:{path} not found")
        return bytes(resp.content)

    async def cat(
        self,
        node: str,
        path: str,
        *,
        pid: Optional[int] = None,
        step: Optional[int] = None,
        cluster: Optional[str] = None,
    ) -> str:
        return (
            await self.cat_bytes(node, path, pid=pid, step=step, cluster=cluster)
        ).decode("utf-8", errors="replace")

    async def cat_to_file(
        self,
        node: str,
        path: str,
        out_path: Union[str, os.PathLike[str]],
        *,
        pid: Optional[int] = None,
        step: Optional[int] = None,
        cluster: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Writes guest file ``path`` directly to ``out_path`` on disk."""
        req = cluster_pb2.CatRequest(
            node=node, path=path, out_path=self._host_path(out_path)
        )
        if pid is not None:
            req.pid = int(pid)
        if step is not None:
            req.step = int(step)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.Cat(req))
        if not resp.found:
            raise FileNotFoundError(resp.error or f"{node}:{path} not found")
        return {
            "found": True,
            "path": resp.path,
            "bytes": int(resp.bytes_written),
        }

    async def files(
        self,
        node: str,
        path: str,
        *,
        pid: Optional[int] = None,
        step: Optional[int] = None,
        cluster: Optional[str] = None,
    ) -> List[Dict[str, Any]]:
        req = cluster_pb2.FilesRequest(node=node, path=path)
        if pid is not None:
            req.pid = int(pid)
        if step is not None:
            req.step = int(step)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.Files(req))
        res = json.loads(resp.json)
        if not res.get("found"):
            raise FileNotFoundError(res.get("error") or f"{node}:{path} not found")
        return res["entries"]

    async def screenshot(
        self,
        node: str,
        path: Union[str, os.PathLike[str]],
        *,
        timestamp: bool = False,
        show_input: bool = False,
    ) -> Dict[str, Any]:
        """Captures ``node``'s live framebuffer directly to ``path`` on disk."""
        req = cluster_pb2.ScreenshotRequest(
            node=node,
            path=self._host_path(path),
            timestamp=bool(timestamp),
            show_input=bool(show_input),
        )
        resp = await self._grpc.invoke(lambda s: s.Screenshot(req))
        return json.loads(resp.json)

    async def export_video(
        self,
        node: str,
        path: Union[str, os.PathLike[str]],
        *,
        fps: int = 30,
        from_ms: Optional[int] = None,
        to_ms: Optional[int] = None,
        timestamp: bool = False,
        show_input: bool = False,
        cluster: Optional[str] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.ExportVideoRequest(
            node=node,
            path=self._host_path(path),
            fps=int(fps),
            timestamp=bool(timestamp),
            show_input=bool(show_input),
        )
        if from_ms is not None:
            req.from_ms = int(from_ms)
        if to_ms is not None:
            req.to_ms = int(to_ms)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.ExportVideo(req))
        return json.loads(resp.json)

    async def export_frames(
        self,
        node: str,
        *,
        fps: int = 10,
        max_width: int = 480,
        show_input: bool = True,
        cluster: Optional[str] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.ExportFramesRequest(
            node=node,
            fps=int(fps),
            max_width=int(max_width),
            show_input=bool(show_input),
        )
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.ExportFrames(req))
        return json.loads(resp.json)

    async def inspect_start(
        self,
        forward: Sequence[
            Union[Tuple[str, int], Tuple[str, int, int], Dict[str, Any]]
        ] = (),
        *,
        at_ms: int = 0,
        cluster: Optional[str] = None,
        bind: str = "127.0.0.1",
    ) -> Dict[str, Any]:
        """Opens a read-only in-memory fork of a recorded cluster at ``at_ms``."""
        req = cluster_pb2.OpenInspectionRequest(
            at_ms=int(at_ms),
            forwards=[_normalize_forward_spec(f) for f in forward],
            bind=bind,
        )
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.OpenInspection(req))
        return {
            "id": int(resp.id),
            "cluster": resp.cluster,
            "at_ms": int(resp.at_ms),
            "read_only_fork": bool(resp.read_only_fork),
            "nodes": list(resp.nodes),
            "forwards": [_bound_forward_to_dict(f) for f in resp.forwards],
        }

    async def inspect_stop(self, inspect_id: int) -> Dict[str, Any]:
        """Stops an active read-only inspection fork started by :meth:`inspect_start`."""
        resp = await self._grpc.invoke(
            lambda s: s.CloseInspection(
                cluster_pb2.CloseInspectionRequest(id=int(inspect_id))
            )
        )
        return {"id": int(resp.id), "stopped": bool(resp.stopped)}

    def inspect_session(
        self,
        cluster: Optional[str] = None,
        *,
        at_ms: int = 0,
        forward: Sequence[
            Union[Tuple[str, int], Tuple[str, int, int], Dict[str, Any]]
        ] = (),
        bind: str = "127.0.0.1",
    ) -> ClusterInspection:
        """Opens a read-only inspection fork reusing this controller's gRPC connection."""
        return ClusterInspection(
            cluster=self._resolve_cluster(cluster),
            at_ms=at_ms,
            forward=forward,
            bind=bind,
            grpc_client=self._grpc,
        )

    @classmethod
    def inspect(
        cls,
        cluster: str,
        *,
        at_ms: int = 0,
        forward: Sequence[
            Union[Tuple[str, int], Tuple[str, int, int], Dict[str, Any]]
        ] = (),
        bind: str = "127.0.0.1",
        rewind_bin: Optional[str] = None,
        target: Optional[str] = None,
        socket_path: Optional[str] = None,
    ) -> ClusterInspection:
        """Standalone async context manager that opens a read-only in-memory
        fork of a recorded cluster at ``at_ms`` for network inspection.

        Zero-port Python stream example (no local TCP port needed)::

            async with Cluster.inspect(cluster_id, at_ms=5500) as session:
                reader, writer = await session.open_connection("svc", 2222)
                banner = await reader.readline()

        Playwright CDP example (ephemeral local proxy over the gRPC tunnel)::

            async with Cluster.inspect(cluster_id, at_ms=5500) as session:
                async with session.local_proxy("desktop", 9222) as cdp:
                    browser = await playwright.chromium.connect_over_cdp(cdp.url)
        """
        return ClusterInspection(
            cluster=cluster,
            at_ms=at_ms,
            forward=forward,
            bind=bind,
            rewind_bin=rewind_bin,
            target=target,
            socket_path=socket_path,
        )

    async def export_pcap(
        self,
        path: Union[str, os.PathLike[str]],
        *,
        node: Optional[str] = None,
        from_ms: Optional[int] = None,
        to_ms: Optional[int] = None,
        cluster: Optional[str] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.ExportPcapRequest(path=self._host_path(path))
        if node is not None:
            req.node = node
        if from_ms is not None:
            req.from_ms = int(from_ms)
        if to_ms is not None:
            req.to_ms = int(to_ms)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.ExportPcap(req))
        return json.loads(resp.json)

    async def run_spec(
        self,
        path: Union[str, os.PathLike[str]],
        *,
        seed: Optional[int] = None,
        schedule: Optional[int] = None,
        epoch: Optional[int] = None,
        mem_mib: Optional[int] = None,
        cores: Optional[int] = None,
        max_virtual_ms: Optional[int] = None,
        nemesis_enabled: Optional[bool] = None,
        buggify: Optional[bool] = None,
        keyframes: Optional[bool] = None,
        echo: bool = False,
        wall_timeout_ms: Optional[int] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.RunSpecRequest(path=self._host_path(path), echo=bool(echo))
        if seed is not None:
            req.seed = int(seed)
        if schedule is not None:
            req.schedule = int(schedule)
        if epoch is not None:
            req.epoch = int(epoch)
        if mem_mib is not None:
            req.mem_mib = int(mem_mib)
        if cores is not None:
            req.cores = int(cores)
        if max_virtual_ms is not None:
            req.max_virtual_ms = int(max_virtual_ms)
        if nemesis_enabled is not None:
            req.nemesis_enabled = bool(nemesis_enabled)
        if buggify is not None:
            req.buggify = bool(buggify)
        if keyframes is not None:
            req.keyframes = bool(keyframes)
        if wall_timeout_ms is not None:
            req.wall_timeout_ms = int(wall_timeout_ms)
        resp = await self._grpc.invoke(lambda s: s.RunSpec(req))
        res = json.loads(resp.json)
        self._finished = True
        self.result = res
        return res

    async def ls(self) -> List[Dict[str, Any]]:
        resp = await self._grpc.invoke(
            lambda s: s.ListClusters(cluster_pb2.Empty())
        )
        return list(json.loads(resp.json).get("clusters", []))

    async def show(self, cluster: Optional[str] = None) -> Dict[str, Any]:
        req = cluster_pb2.OptionalClusterRequest()
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.ShowCluster(req))
        return json.loads(resp.json)

    async def remove(self, *clusters: str) -> List[str]:
        resolved = [
            _resolve_local_cluster_selector(c, self._grpc.is_local_target)
            for c in clusters
        ]
        resp = await self._grpc.invoke(
            lambda s: s.RemoveClusters(
                cluster_pb2.RemoveClustersRequest(clusters=resolved)
            )
        )
        return list(resp.removed)

    async def prune(
        self,
        *,
        older_than: Optional[Union[str, int, float, timedelta]] = None,
        keep: Optional[int] = None,
        name: Optional[str] = None,
        verdict: Optional[str] = None,
        invalid: bool = False,
        dry_run: bool = False,
    ) -> Dict[str, Any]:
        """Prune recorded cluster runs by age, count, name, verdict, or validation status."""
        req = cluster_pb2.PruneClustersRequest(
            invalid=bool(invalid),
            dry_run=bool(dry_run),
        )
        if older_than is not None:
            req.older_than_secs = _parse_duration_secs(older_than)
        if keep is not None:
            if keep < 0:
                raise ValueError("keep must be non-negative")
            req.keep = int(keep)
        if name is not None:
            req.name = str(name)
        if verdict is not None:
            req.verdict = str(verdict)
        resp = await self._grpc.invoke(lambda s: s.PruneClusters(req))
        return json.loads(resp.json)

    async def replay(
        self,
        cluster: Optional[str] = None,
        *,
        machine: str = "every",
    ) -> Dict[str, Any]:
        req = cluster_pb2.ReplayRequest(machine=machine)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.Replay(req))
        return json.loads(resp.json)

    async def fork(
        self,
        at_ms: int,
        *,
        schedule: int = 1,
        seed: Optional[int] = None,
        keyframes: bool = True,
        echo: bool = False,
        cluster: Optional[str] = None,
    ) -> Dict[str, Any]:
        req = cluster_pb2.ForkRequest(
            at_ms=int(at_ms),
            schedule=int(schedule),
            keyframes=bool(keyframes),
            echo=bool(echo),
        )
        if seed is not None:
            req.seed = int(seed)
        resolved_cluster = self._resolve_cluster(cluster)
        if resolved_cluster is not None:
            req.cluster = resolved_cluster
        resp = await self._grpc.invoke(lambda s: s.Fork(req))
        return json.loads(resp.json)

    async def snapshot(self, name: Optional[str] = None) -> str:
        req = cluster_pb2.SnapshotRequest()
        if name is not None:
            req.name = name
        resp = await self._grpc.invoke(lambda s: s.Snapshot(req))
        return str(resp.snapshot)

    async def save_snapshot(
        self, path: Union[str, os.PathLike[str]], name: Optional[str] = None
    ) -> str:
        req = cluster_pb2.SaveSnapshotRequest(path=self._host_path(path))
        if name is not None:
            req.name = name
        resp = await self._grpc.invoke(lambda s: s.SaveSnapshot(req))
        return str(resp.path)

    @classmethod
    async def from_snapshot(
        cls,
        path: Union[str, os.PathLike[str]],
        *,
        name: Optional[str] = None,
        keyframes: Optional[bool] = None,
        echo: bool = False,
        clock: Optional[str] = None,
        cpu: Optional[str] = None,
        rewind_bin: Optional[str] = None,
        target: Optional[str] = None,
        socket_path: Optional[str] = None,
        dedicated: bool = False,
    ) -> "Cluster":
        c = cls(
            name=name or "snapshot-branch",
            keyframes=keyframes,
            echo=echo,
            clock=clock,
            cpu=cpu,
            rewind_bin=rewind_bin,
            target=target,
            socket_path=socket_path,
            dedicated=dedicated,
        )
        req = cluster_pb2.StartFromSnapshotRequest(
            path=c._host_path(path), echo=bool(echo)
        )
        if name is not None:
            req.name = name
        if keyframes is not None:
            req.keyframes = bool(keyframes)
        try:
            await c._grpc.invoke(lambda s: s.StartFromSnapshot(req))
        except BaseException:
            await c._grpc.close()
            raise
        c._started = True
        c._finished = False
        c.result = None
        return c

    @classmethod
    async def fan_out(
        cls,
        snapshot_path: Union[str, os.PathLike[str]],
        items: Sequence[T],
        worker_fn: Callable[["Cluster", T], Awaitable[R]],
        *,
        max_workers: Optional[int] = None,
        name_prefix: str = "branch",
        keyframes: Optional[bool] = None,
        echo: bool = False,
        clock: Optional[str] = None,
        cpu: Optional[str] = None,
        rewind_bin: Optional[str] = None,
        target: Optional[str] = None,
    ) -> List[Tuple[T, R]]:
        workers = max_workers or min(len(items), os.cpu_count() or 1) or 1
        effective_target = target or os.environ.get("REWIND_GRPC_TARGET")
        if effective_target:
            if workers > 1 and len(items) > 1:
                raise ValueError(
                    "Cluster.fan_out with max_workers > 1 cannot share a single "
                    "remote gRPC server (REWIND_GRPC_TARGET); set max_workers=1 "
                    "or unset REWIND_GRPC_TARGET to spawn parallel local servers"
                )
            use_dedicated = False
        else:
            use_dedicated = True
        sem = asyncio.Semaphore(workers)

        async def _run_one(item: T) -> Tuple[T, R]:
            async with sem:
                c = await cls.from_snapshot(
                    snapshot_path,
                    name=f"{name_prefix}-{item}",
                    keyframes=keyframes,
                    echo=echo,
                    clock=clock,
                    cpu=cpu,
                    rewind_bin=rewind_bin,
                    target=effective_target,
                    dedicated=use_dedicated,
                )
                async with c:
                    return item, await worker_fn(c, item)

        return list(await asyncio.gather(*(_run_one(item) for item in items)))

    async def restore(self, snapshot: str) -> Dict[str, Any]:
        resp = await self._grpc.invoke(
            lambda s: s.Restore(cluster_pb2.RestoreRequest(snapshot=snapshot))
        )
        return {
            "snapshot": resp.snapshot,
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def checkpoint(self, name: Optional[str] = None) -> Dict[str, Any]:
        """Captures a fast, zero-disk in-RAM checkpoint for sub-millisecond :meth:`rewind`."""
        req = cluster_pb2.CheckpointRequest()
        if name is not None:
            req.name = name
        resp = await self._grpc.invoke(lambda s: s.Checkpoint(req))
        return {
            "checkpoint": str(resp.checkpoint),
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
        }

    async def rewind(
        self,
        checkpoint: str,
        *,
        branch: Optional[Union[BranchConfig, Dict[str, Any]]] = None,
    ) -> Dict[str, Any]:
        """Rewinds the live cluster in place to an in-RAM checkpoint created by
        :meth:`checkpoint`, optionally applying fresh :class:`BranchConfig` perturbations."""
        req = cluster_pb2.RewindRequest(checkpoint=checkpoint)
        if branch is not None:
            payload = branch.to_dict() if isinstance(branch, BranchConfig) else dict(branch)
            req.branch_json = json.dumps(payload)
        resp = await self._grpc.invoke(lambda s: s.Rewind(req))
        return {
            "checkpoint": str(resp.checkpoint),
            "cluster_ns": int(resp.cluster_ns),
            "cluster_step": int(resp.cluster_step),
            "pages_rewritten": int(resp.pages_rewritten),
        }

    async def explore(
        self,
        spec_path: Optional[Union[str, os.PathLike[str]]] = None,
        *,
        mode: str = "guided",
        branches: int = 32,
        time_budget_ms: Optional[int] = None,
        sample_ms: int = 20,
        edge_buckets: str = "presence",
        sancov: str = "all",
        sancov_nodes: Optional[Sequence[str]] = None,
        warm_ms: int = 50,
        warm_until_signal: Optional[str] = None,
        quiesce_ms: int = 0,
        warm_cache: bool = True,
        seed: Optional[int] = None,
        jobs: Optional[int] = None,
        epoch: Optional[int] = None,
        mem_mib: Optional[int] = None,
        cores: Optional[int] = None,
        max_virtual_ms: Optional[int] = None,
        nemesis: bool = False,
        buggify: bool = False,
        jitter_ms: Optional[int] = None,
        jitter_us: Optional[int] = None,
        disk_faults: Optional[Union[DiskFaults, Dict[str, Any]]] = None,
        all: bool = False,
        max_failure_groups: Optional[int] = None,
        abort_on_systematic_failure: bool = True,
        record_failure: bool = False,
        minimize: bool = False,
        minimize_out: Optional[Union[str, os.PathLike[str]]] = None,
        wall_timeout_ms: Optional[int] = None,
        sites_from: Optional[Sequence[Union[str, os.PathLike[str]]]] = None,
    ) -> Dict[str, Any]:
        """Explores the cluster from a warm root over worker processes, as
        ``rewind cluster explore`` does.

        ``mode="guided"`` keeps the runs that reach coverage no run reached
        (probes, BUGGIFY sites and sanitizer edges, read from each node's
        coverage region) and forks them at virtual times along their runs;
        ``mode="flat"`` is a seed sweep of the root. ``branches`` caps the
        runs and ``time_budget_ms`` the wall time; ``sample_ms`` is how often
        a guided run's coverage is read. ``sites_from`` names guest binaries
        (host paths) built with the C or Rust SDK, whose probes no run reached
        the report lists as ``unreached_probes``.

        Either pass ``spec_path`` pointing to a JSON cluster spec file, or call on a
        configured ``Cluster`` instance with nodes registered via :meth:`add_node`.
        """
        if mode not in ("guided", "flat"):
            raise ClusterError(f"unknown explore mode {mode!r} (expected 'guided' or 'flat')")
        if edge_buckets not in ("presence", "afl"):
            raise ClusterError(
                f"unknown edge_buckets mode {edge_buckets!r} (expected 'presence' or 'afl')"
            )
        if sancov not in ("all", "services", "service", "none"):
            raise ClusterError(
                f"unknown sancov filter {sancov!r} (expected 'all', 'services', or 'none')"
            )
        if sancov_nodes is not None:
            if isinstance(sancov_nodes, str):
                raise ClusterError(
                    "sancov_nodes must be a sequence of node names, not a single string"
                )
            nodes_list = [str(n) for n in sancov_nodes]
            if sancov != "all":
                raise ClusterError(
                    f"cannot combine sancov={sancov!r} with explicit sancov_nodes"
                )
            if not nodes_list:
                raise ClusterError(
                    "sancov_nodes must not be empty (use sancov='none' to disable SanCov edges)"
                )
        else:
            nodes_list = None
        params: Dict[str, Any] = {
            "mode": mode,
            "branches": int(branches),
            "sample_ms": int(sample_ms),
            "edge_buckets": edge_buckets,
            "sancov": sancov,
            "warm_ms": int(warm_ms),
            "quiesce_ms": int(quiesce_ms),
            "warm_cache": bool(warm_cache),
            "seed": int(seed if seed is not None else (self._seed or 0)),
            "nemesis_enabled": bool(nemesis),
            "buggify": bool(buggify),
            "all": bool(all),
            "abort_on_systematic_failure": bool(abort_on_systematic_failure),
            "record_failure": bool(record_failure),
            "minimize": bool(minimize),
        }
        if warm_until_signal is not None:
            params["warm_until_signal"] = str(warm_until_signal)
        if max_failure_groups is not None:
            params["max_failure_groups"] = int(max_failure_groups)
        if spec_path is not None:
            params["spec_path"] = self._host_path(spec_path)
        else:
            if not self._nodes:
                raise ClusterError(
                    "explore() requires either spec_path or nodes registered via add_node()"
                )
            params["name"] = self.name
            params["mem_mib"] = mem_mib if mem_mib is not None else self._mem_mib
            params["cores"] = cores if cores is not None else self._cores
            params["stop_when"] = self._stop_when
            params["max_virtual_ms"] = (
                max_virtual_ms if max_virtual_ms is not None else self._max_virtual_ms
            )
            if self._slice_us is not None:
                params["slice_us"] = self._slice_us
            params["network"] = self._network
            params["links"] = self._links
            params["packages"] = self._packages
            params["nodes"] = self._nodes
            if self._faults:
                params["faults"] = self._faults
            if self._nemesis is not None:
                params["nemesis"] = self._nemesis
        if time_budget_ms is not None:
            params["time_budget_ms"] = int(time_budget_ms)
        if jobs is not None:
            params["jobs"] = int(jobs)
        if epoch is not None:
            params["epoch"] = int(epoch)
        elif self._epoch is not None:
            params["epoch"] = int(self._epoch)
        if spec_path is not None:
            if mem_mib is not None:
                params["mem_mib"] = int(mem_mib)
            if cores is not None:
                params["cores"] = int(cores)
            if max_virtual_ms is not None:
                params["max_virtual_ms"] = int(max_virtual_ms)
        if jitter_ms is not None:
            params["jitter_ms"] = int(jitter_ms)
        if jitter_us is not None:
            params["jitter_us"] = int(jitter_us)
        if disk_faults is not None:
            params["disk_faults"] = (
                disk_faults.to_dict()
                if isinstance(disk_faults, DiskFaults)
                else dict(disk_faults)
            )
        if minimize_out is not None:
            params["minimize_out"] = self._host_path(minimize_out)
        if wall_timeout_ms is not None:
            params["wall_timeout_ms"] = int(wall_timeout_ms)
        if sites_from:
            params["sites_from"] = [self._host_path(p) for p in sites_from]
        if nodes_list is not None:
            params["sancov_nodes"] = nodes_list
        resp = await self._grpc.invoke(
            lambda s: s.Explore(
                cluster_pb2.ExploreRequest(params_json=json.dumps(params))
            )
        )
        return json.loads(resp.json)

    async def finish(
        self,
        *,
        verdict: Optional[str] = None,
        reason: Optional[str] = None,
    ) -> Dict[str, Any]:
        if self._finished:
            assert self.result is not None
            return self.result
        req = cluster_pb2.FinishRequest()
        if verdict is not None:
            req.verdict = verdict
        if reason is not None:
            req.reason = reason
        resp = await self._grpc.invoke(lambda s: s.Finish(req))
        res = json.loads(resp.json)
        self._finished = True
        self.result = res
        return res

    async def close(self) -> None:
        self._started = False
        await self._grpc.close()

    async def __aenter__(self) -> "Cluster":
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        try:
            if self._started and not self._finished:
                if exc is not None:
                    try:
                        await self.finish(
                            verdict="failed",
                            reason=f"{exc_type.__name__}: {exc}",
                        )
                    except Exception:
                        pass
                else:
                    await self.finish()
        finally:
            await self.close()
