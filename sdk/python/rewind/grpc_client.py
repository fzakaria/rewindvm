"""Async pure-Python gRPC transport (``grpclib``) to ``rewind cluster serve``
over a Unix domain socket or TCP."""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import socket as _socket
from pathlib import Path
from typing import Any, Awaitable, Callable, Optional, Tuple, TypeVar
from urllib.parse import urlparse

import grpclib.client
import grpclib.const
import grpclib.exceptions

from ._proto import cluster_grpc, cluster_pb2
from .types import ClusterError

T = TypeVar("T")


def _rewind_home() -> Path:
    env_home = os.environ.get("REWIND_HOME")
    if env_home:
        return Path(env_home)
    xdg = os.environ.get("XDG_DATA_HOME")
    if xdg:
        return Path(xdg) / "rewind"
    return Path.home() / ".local" / "share" / "rewind"


def find_rewind_bin(explicit: Optional[str] = None) -> str:
    """Locates the ``rewind`` CLI binary.

    Search order: explicit argument, ``REWIND_BIN``, ``PATH``, standard macOS
    ``Applications`` locations (``Rewind VM.app`` / ``Rewind.app``), and
    finally bare ``"rewind"``.
    """
    if explicit:
        return explicit
    env_bin = os.environ.get("REWIND_BIN")
    if env_bin:
        return env_bin

    on_path = shutil.which("rewind")
    if on_path:
        return on_path

    for candidate in (
        Path("/Applications/Rewind VM.app/Contents/MacOS/rewind"),
        Path.home() / "Applications" / "Rewind VM.app" / "Contents" / "MacOS" / "rewind",
        Path("/Applications/Rewind.app/Contents/MacOS/rewind"),
        Path.home() / "Applications" / "Rewind.app" / "Contents" / "MacOS" / "rewind",
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)

    return "rewind"


def _lock_held_by_rewind(path: Path) -> bool:
    """Returns True when a Rewind server holds the sibling `<socket>.lock` flock."""
    try:
        import fcntl
    except ImportError:
        return True
    lock_path = path.with_name(path.name + ".lock")
    try:
        flags = os.O_RDWR | getattr(os, "O_NOFOLLOW", 0)
        fd = os.open(str(lock_path), flags)
    except OSError:
        return False
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        fcntl.flock(fd, fcntl.LOCK_UN)
        return False
    except BlockingIOError:
        return True
    except OSError:
        return False
    finally:
        os.close(fd)


def _unix_socket_live(path: Path) -> bool:
    if not path.exists():
        return False
    sock = _socket.socket(_socket.AF_UNIX, _socket.SOCK_STREAM)
    try:
        sock.settimeout(0.25)
        sock.connect(str(path))
        return True
    except OSError:
        return False
    finally:
        sock.close()


async def _rewind_socket_responds_to_ping(path: Path) -> bool:
    """Verifies that `path` is a live Rewind gRPC ClusterService via `Ping`."""
    channel = grpclib.client.Channel(path=str(path))
    try:
        stub = cluster_grpc.ClusterServiceStub(channel)
        resp = await asyncio.wait_for(
            stub.Ping(cluster_pb2.PingRequest()), timeout=0.5
        )
        return bool(resp.ok)
    except Exception:
        return False
    finally:
        channel.close()


def default_app_socket() -> Optional[str]:
    """Returns the live Unix domain socket exposed by a running ``Rewind VM.app``
    (``REWIND_CLUSTER_SOCK``, or ``<REWIND_HOME>/rewind.sock`` owned by a Rewind
    server), or ``None`` if no live Rewind socket is found."""
    env_sock = os.environ.get("REWIND_CLUSTER_SOCK")
    if env_sock:
        return env_sock

    default_sock = _rewind_home() / "rewind.sock"
    if _lock_held_by_rewind(default_sock) and _unix_socket_live(default_sock):
        return str(default_sock)
    return None


async def discover_app_socket() -> Optional[str]:
    """Async equivalent of :func:`default_app_socket` that verifies the default
    Unix socket responds to gRPC ``Ping`` without blocking the event loop."""
    env_sock = os.environ.get("REWIND_CLUSTER_SOCK")
    if env_sock:
        return env_sock

    default_sock = _rewind_home() / "rewind.sock"
    if await _rewind_socket_responds_to_ping(default_sock):
        return str(default_sock)
    return None


def _open_channel(endpoint: str) -> grpclib.client.Channel:
    """Creates a ``grpclib.client.Channel`` from ``unix:///path`` or ``host:port``."""
    if endpoint.startswith("unix://"):
        return grpclib.client.Channel(path=endpoint[len("unix://") :])
    if endpoint.startswith("unix:"):
        return grpclib.client.Channel(path=endpoint[len("unix:") :])
    if endpoint.startswith(("http://", "https://")):
        parsed = urlparse(endpoint)
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or (443 if parsed.scheme == "https" else 80)
        return grpclib.client.Channel(
            host=host, port=port, ssl=(parsed.scheme == "https")
        )
    if endpoint.startswith("["):
        # IPv6 literal `[::1]:50051`
        host_part, _, port_part = endpoint[1:].partition("]:")
        return grpclib.client.Channel(host=host_part, port=int(port_part))
    host, port_str = endpoint.rsplit(":", 1)
    return grpclib.client.Channel(host=host, port=int(port_str))


class TunnelReader:
    """Async byte stream reading guest -> host bytes from a gRPC ``Tunnel`` bidi call.

    Implements the same core interface as :class:`asyncio.StreamReader`
    (``read``, ``readexactly``, ``readline``, ``readuntil``, ``at_eof``) with
    zero local TCP sockets required.
    """

    def __init__(
        self,
        stream: grpclib.client.Stream[
            cluster_pb2.TunnelChunk, cluster_pb2.TunnelChunk
        ],
    ) -> None:
        self._stream = stream
        self._buf = bytearray()
        self._eof = False

    def at_eof(self) -> bool:
        return self._eof and not self._buf

    async def _fill(self) -> bool:
        if self._eof:
            return False
        while True:
            try:
                chunk = await self._stream.recv_message()
            except grpclib.exceptions.GRPCError as err:
                self._eof = True
                if err.status in (
                    grpclib.const.Status.CANCELLED,
                    grpclib.const.Status.OK,
                ):
                    return False
                raise ClusterError(err.message or str(err)) from err
            except grpclib.exceptions.StreamTerminatedError:
                self._eof = True
                return False
            if chunk is None:
                self._eof = True
                return False
            if chunk.data:
                self._buf.extend(chunk.data)
                if chunk.eof:
                    self._eof = True
                return True
            if chunk.eof:
                self._eof = True
                return False

    async def read(self, n: int = -1) -> bytes:
        if n == 0:
            return b""
        if n < 0:
            while await self._fill():
                pass
            data = bytes(self._buf)
            self._buf.clear()
            return data
        if not self._buf and not self._eof:
            await self._fill()
        take = min(n, len(self._buf))
        data = bytes(self._buf[:take])
        del self._buf[:take]
        return data

    async def readexactly(self, n: int) -> bytes:
        if n < 0:
            raise ValueError("readexactly size cannot be negative")
        while len(self._buf) < n:
            if not await self._fill():
                partial = bytes(self._buf)
                self._buf.clear()
                raise asyncio.IncompleteReadError(partial, n)
        data = bytes(self._buf[:n])
        del self._buf[:n]
        return data

    async def readuntil(self, separator: bytes = b"\n") -> bytes:
        if not separator:
            raise ValueError("separator must be non-empty")
        while True:
            idx = self._buf.find(separator)
            if idx != -1:
                end = idx + len(separator)
                data = bytes(self._buf[:end])
                del self._buf[:end]
                return data
            if not await self._fill():
                partial = bytes(self._buf)
                self._buf.clear()
                raise asyncio.IncompleteReadError(partial, None)

    async def readline(self) -> bytes:
        while True:
            idx = self._buf.find(b"\n")
            if idx != -1:
                end = idx + 1
                data = bytes(self._buf[:end])
                del self._buf[:end]
                return data
            if not await self._fill():
                data = bytes(self._buf)
                self._buf.clear()
                return data


class TunnelWriter:
    """Async byte stream writing host -> guest bytes onto a gRPC ``Tunnel`` bidi call.

    Implements the same core interface as :class:`asyncio.StreamWriter`
    (``write``, ``writelines``, ``drain``, ``write_eof``, ``close``,
    ``wait_closed``) with zero local TCP sockets required.
    """

    def __init__(
        self,
        stream: grpclib.client.Stream[
            cluster_pb2.TunnelChunk, cluster_pb2.TunnelChunk
        ],
    ) -> None:
        self._stream = stream
        self._pending = bytearray()
        self._eof_sent = False
        self._closing = False
        self._exited = False

    def is_closing(self) -> bool:
        return self._closing

    def can_write_eof(self) -> bool:
        return True

    def write(self, data: bytes) -> None:
        if self._closing or self._eof_sent:
            raise RuntimeError("cannot write to closing TunnelWriter")
        if data:
            self._pending.extend(data)

    def writelines(self, lines: Any) -> None:
        for line in lines:
            self.write(line)

    async def drain(self) -> None:
        if self._pending:
            payload = bytes(self._pending)
            self._pending.clear()
            try:
                await self._stream.send_message(
                    cluster_pb2.TunnelChunk(data=payload)
                )
            except (
                grpclib.exceptions.GRPCError,
                grpclib.exceptions.StreamTerminatedError,
            ) as err:
                raise ClusterError(str(err)) from err

    def write_eof(self) -> None:
        self._eof_sent = True

    async def _flush_eof(self) -> None:
        try:
            await self.drain()
        except Exception:
            pass
        if not self._eof_sent:
            self._eof_sent = True
        try:
            await self._stream.send_message(
                cluster_pb2.TunnelChunk(eof=True), end=True
            )
        except Exception:
            try:
                await self._stream.end()
            except Exception:
                pass

    def close(self) -> None:
        self._closing = True
        self._eof_sent = True

    async def wait_closed(self) -> None:
        self._closing = True
        if not self._exited:
            self._exited = True
            try:
                if self._pending:
                    payload = bytes(self._pending)
                    self._pending.clear()
                    await self._stream.send_message(
                        cluster_pb2.TunnelChunk(data=payload)
                    )
                await self._stream.send_message(
                    cluster_pb2.TunnelChunk(eof=True), end=True
                )
            except Exception:
                pass
            try:
                await self._stream.cancel()
            except Exception:
                pass
            try:
                await self._stream.__aexit__(None, None, None)
            except Exception:
                pass


class AsyncGrpcClient:
    """Manages an async pure-Python ``grpclib`` connection to ``rewind cluster serve``."""

    def __init__(
        self,
        *,
        rewind_bin: Optional[str] = None,
        target: Optional[str] = None,
        socket_path: Optional[str] = None,
        clock: Optional[str] = None,
        cpu: Optional[str] = None,
        strict_server_options: bool = False,
    ) -> None:
        self._rewind_bin: Optional[str] = rewind_bin
        self._auto_socket = False
        if target:
            self._target: Optional[str] = target
        elif socket_path == "auto":
            self._target = None
            self._auto_socket = True
        elif socket_path:
            self._target = (
                socket_path
                if socket_path.startswith("unix:")
                else f"unix://{os.path.join(os.getcwd(), socket_path) if not os.path.isabs(socket_path) else socket_path}"
            )
        else:
            self._target = None
        if self._target is not None and strict_server_options and (clock or cpu):
            raise ValueError(
                "clock and cpu cannot be configured when connecting to an "
                "existing gRPC server via target or socket_path"
            )
        self._clock = clock
        self._cpu = cpu
        self._proc: Optional[asyncio.subprocess.Process] = None
        self._channel: Optional[grpclib.client.Channel] = None
        self._stub: Optional[cluster_grpc.ClusterServiceStub] = None
        self._connect_lock: Optional[asyncio.Lock] = None
        self.endpoint: Optional[str] = self._target

    @property
    def is_local_target(self) -> bool:
        """True when this client talks to a local server (spawned or Unix socket)."""
        return self._target is None or self._target.startswith("unix:")

    @property
    def connected(self) -> bool:
        return self._stub is not None

    async def connect(self) -> cluster_grpc.ClusterServiceStub:
        if self._stub is not None:
            return self._stub
        if self._connect_lock is None:
            self._connect_lock = asyncio.Lock()
        async with self._connect_lock:
            if self._stub is not None:
                return self._stub
            endpoint = self._target
            if endpoint is None and self._auto_socket and not self._clock and not self._cpu:
                discovered = await discover_app_socket()
                if discovered:
                    endpoint = (
                        discovered
                        if discovered.startswith("unix:")
                        else f"unix://{os.path.join(os.getcwd(), discovered) if not os.path.isabs(discovered) else discovered}"
                    )
            if endpoint is None:
                rewind_bin = self._rewind_bin or await asyncio.to_thread(find_rewind_bin)
                cmd = [
                    rewind_bin,
                    "cluster",
                    "serve",
                    "--exit-on-stdin-eof",
                ]
                if self._clock:
                    cmd.extend(["--clock", self._clock])
                if self._cpu:
                    cmd.extend(["--cpu", self._cpu])
                self._proc = await asyncio.create_subprocess_exec(
                    *cmd,
                    stdin=asyncio.subprocess.PIPE,
                    stdout=asyncio.subprocess.PIPE,
                    stderr=None,
                )
                assert self._proc.stdout is not None
                raw = await self._proc.stdout.readline()
                if not raw:
                    rc = await self._proc.wait()
                    raise ClusterError(
                        f"rewind cluster serve exited before ready (code {rc})"
                    )
                ready = json.loads(raw.decode("utf-8"))
                endpoint = str(ready["endpoint"])
            self.endpoint = endpoint
            self._channel = _open_channel(endpoint)
            self._stub = cluster_grpc.ClusterServiceStub(self._channel)
            return self._stub

    async def invoke(
        self, fn: Callable[[cluster_grpc.ClusterServiceStub], Awaitable[T]]
    ) -> T:
        stub = await self.connect()
        try:
            return await fn(stub)
        except grpclib.exceptions.GRPCError as err:
            raise ClusterError(err.message or str(err)) from err
        except grpclib.exceptions.StreamTerminatedError as err:
            raise ClusterError(str(err)) from err

    async def open_tunnel(
        self, inspection_id: int, node: str, guest_port: int
    ) -> Tuple[TunnelReader, TunnelWriter]:
        """Opens a zero-port bidirectional gRPC ``Tunnel`` stream to ``node:guest_port``."""
        stub = await self.connect()
        stream = stub.Tunnel.open()
        await stream.__aenter__()
        try:
            await stream.send_message(
                cluster_pb2.TunnelChunk(
                    open=cluster_pb2.TunnelOpen(
                        inspection_id=int(inspection_id),
                        node=str(node),
                        guest_port=int(guest_port),
                    )
                )
            )
        except (
            grpclib.exceptions.GRPCError,
            grpclib.exceptions.StreamTerminatedError,
        ) as err:
            try:
                await stream.__aexit__(None, None, None)
            except Exception:
                pass
            raise ClusterError(
                getattr(err, "message", None) or str(err)
            ) from err
        return TunnelReader(stream), TunnelWriter(stream)

    async def close(self) -> None:
        try:
            if self._stub is not None and self._proc is not None:
                try:
                    await asyncio.wait_for(
                        self._stub.Shutdown(cluster_pb2.ShutdownRequest()),
                        timeout=3.0,
                    )
                except Exception:
                    pass
        finally:
            if self._channel is not None:
                try:
                    self._channel.close()
                except Exception:
                    pass
                self._channel = None
            self._stub = None
            if self._proc is not None:
                if self._proc.stdin is not None:
                    try:
                        self._proc.stdin.close()
                    except Exception:
                        pass
                try:
                    await asyncio.wait_for(self._proc.wait(), timeout=10.0)
                except asyncio.TimeoutError:
                    self._proc.kill()
                    await self._proc.wait()
                self._proc = None
