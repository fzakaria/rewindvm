#!/usr/bin/env python3
"""General network-protocol inspection on a read-only Rewind cluster fork
using **zero-port direct Python async streams** over gRPC ``Tunnel``.

Demonstrates inspecting arbitrary TCP protocols (interactive TCP / SSH-style
line protocols, HTTP, PostgreSQL, Redis, NATS, Chrome CDP, etc.) inside a
read-only in-memory fork of a recorded cluster at any virtual timestamp —
**without binding any local TCP port**:

  1. Records a tiny 1-node cluster running two TCP services inside the VM:
       - port 8080: an HTTP status endpoint
       - port 2222: an interactive bidirectional line protocol (same L4 TCP
         transport used by ``sshd`` / ``ssh``)
  2. Finishes recording the cluster cleanly to disk.
  3. Opens a **read-only in-memory fork** at a past virtual timestamp via
     ``Cluster.inspect(cluster_id, at_ms=ready_ms)``.
  4. Dials BOTH guest services directly as Python async streams via
     ``reader, writer = await session.open_connection("svc", port)``
     multiplexed over the single gRPC ``Tunnel`` HTTP/2 connection — zero
     local TCP ports opened!

Run with ``uv``:
    uv run --with grpclib --with protobuf python3 examples/cluster/inspect_tcp_ssh.py

For external CLI tools like real OpenSSH (``sshd`` on port 22 inside a VM),
use CLI ``-L`` forwarding or ``async with session.local_proxy("node1", 22)``:
    rewind cluster inspect <cluster> --at-ms 5000 -L 2222:node1:22
    ssh -p 2222 root@127.0.0.1
"""

import asyncio
import json
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "sdk" / "python"))

from rewind import Cluster

GUEST_SERVICES_PATH = Path(__file__).resolve().parent / "inspect_tcp_ssh" / "services.py"


async def main() -> None:
    python_erofs = REPO_ROOT / "target" / "arm64-erofs" / "python3.erofs"
    node_kwargs = (
        {"root": str(python_erofs)}
        if python_erofs.is_file()
        else {"packages": ["nixpkgs#python3"]}
    )

    # 1. Record a cluster with HTTP (:8080) + interactive TCP/SSH-like (:2222).
    async with Cluster(
        "forward-protocol-demo", max_virtual_ms=30_000, keyframes=True
    ) as c:
        svc = c.add_node(
            "svc",
            ["python3", "-u", "/build/services.py"],
            ip="10.0.0.1",
            role="driver",
            files={"/build/services.py": GUEST_SERVICES_PATH.read_text()},
            **node_kwargs,
        )
        await c.start()
        sig = await c.wait_signal("ready", node="svc", timeout_ms=15_000)
        assert sig is not None
        ready_ms = int(sig.ms) + 50
        await c.advance(ms=200)
        await c.release("shutdown", "bye")
        await svc.wait_exit(timeout_ms=5_000)
        run = await c.finish(verdict="passed")
        cluster_id = run["id"]

    # 2. Open a READ-ONLY in-memory fork at `ready_ms` (before shutdown!) with
    #    ZERO local TCP ports — every connection is a native gRPC bidi stream!
    async with Cluster.inspect(cluster_id, at_ms=ready_ms) as session:
        assert session.forwards == []

        # 2a. Multi-segment (>8 KiB) HTTP JSON request directly over gRPC Tunnel stream.
        http_r, http_w = await session.open_connection("svc", 8080)
        http_w.write(
            b"GET /inspect?from=grpc-stream HTTP/1.1\r\n"
            b"Host: svc\r\n"
            b"Connection: close\r\n\r\n"
        )
        await http_w.drain()
        raw_http = await asyncio.wait_for(http_r.read(), timeout=10)
        http_w.close()
        await http_w.wait_closed()
        _, body = raw_http.split(b"\r\n\r\n", 1)
        http_data = json.loads(body.decode("utf-8"))
        assert http_data["service"] == "guest-http", http_data
        assert http_data["path"] == "/inspect?from=grpc-stream", http_data
        assert len(http_data["payload"]) == 8192

        # 2b. Full-duplex interactive TCP / SSH-style session directly over gRPC Tunnel.
        reader, writer = await session.open_connection("svc", 2222)
        banner = (await asyncio.wait_for(reader.readline(), timeout=10)).decode().strip()
        assert banner == "SSH-2.0-RewindMock_1.0", banner

        writer.write(b"uname -a\n")
        await writer.drain()
        reply1 = (await asyncio.wait_for(reader.readline(), timeout=10)).decode().strip()
        assert reply1 == "EXEC_OK:uname -a", reply1

        writer.write(b"quit\n")
        await writer.drain()
        reply2 = (await asyncio.wait_for(reader.readline(), timeout=10)).decode().strip()
        assert reply2 == "BYE", reply2
        writer.close()
        await writer.wait_closed()

    print(
        json.dumps(
            {
                "cluster_id": cluster_id,
                "fork_at_ms": ready_ms,
                "local_tcp_ports_bound": 0,
                "http_bytes": len(http_data["payload"]),
                "ssh_banner": banner,
                "ssh_replies": [reply1, reply2],
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    asyncio.run(main())
