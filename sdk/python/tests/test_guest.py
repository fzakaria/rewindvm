import asyncio
import errno
import socket
import unittest
from unittest import mock

from rewind import guest


class _FakeWriter:
    def __init__(self) -> None:
        self.written = bytearray()
        self.closed = False

    def write(self, data: bytes) -> None:
        self.written.extend(data)

    async def drain(self) -> None:
        pass

    def close(self) -> None:
        self.closed = True

    async def wait_closed(self) -> None:
        pass


class _FakeReader:
    def __init__(self, payload: bytes) -> None:
        self._payload = payload

    async def read(self) -> bytes:
        return self._payload


class GuestVsockTransportTests(unittest.IsolatedAsyncioTestCase):
    async def test_default_url_falls_back_to_tcp_when_af_vsock_socket_raises_eafnosupport(
        self,
    ) -> None:
        tcp_calls = []

        async def fake_open_connection(*args, **kwargs):
            tcp_calls.append((args, kwargs))
            return (
                _FakeReader(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nok"),
                _FakeWriter(),
            )

        def fake_socket(family, sock_type):
            if family == getattr(socket, "AF_VSOCK", 40):
                raise OSError(errno.EAFNOSUPPORT, "Address family not supported")
            raise AssertionError(f"unexpected socket family {family}")

        with (
            mock.patch.object(socket, "AF_VSOCK", 40, create=True),
            mock.patch.object(socket, "socket", side_effect=fake_socket),
            mock.patch.object(asyncio, "open_connection", side_effect=fake_open_connection),
        ):
            status, _, body = await guest._http_request(
                guest.DEFAULT_CONTROL_URL, "GET", "/meta"
            )
        self.assertEqual(status, 200)
        self.assertEqual(body, b"ok")
        self.assertEqual(tcp_calls, [(("rewind", 80), {})])

    async def test_explicit_vsock_scheme_propagates_eafnosupport(self) -> None:
        def fake_socket(family, sock_type):
            raise OSError(errno.EAFNOSUPPORT, "Address family not supported")

        with (
            mock.patch.object(socket, "AF_VSOCK", 40, create=True),
            mock.patch.object(socket, "socket", side_effect=fake_socket),
            mock.patch.object(
                asyncio,
                "open_connection",
                side_effect=AssertionError("TCP fallback must not run for explicit vsock://"),
            ),
        ):
            with self.assertRaises(OSError):
                await guest._http_request("vsock://2:80", "GET", "/meta")

    async def test_cancelled_vsock_connect_closes_socket(self) -> None:
        class _FakeSock:
            def __init__(self) -> None:
                self.closed = False

            def setblocking(self, flag: bool) -> None:
                pass

            def close(self) -> None:
                self.closed = True

        fake_sock = _FakeSock()
        loop = asyncio.get_running_loop()

        async def fake_sock_connect(sock, addr):
            raise asyncio.CancelledError()

        with (
            mock.patch.object(socket, "AF_VSOCK", 40, create=True),
            mock.patch.object(socket, "socket", return_value=fake_sock),
            mock.patch.object(loop, "sock_connect", side_effect=fake_sock_connect),
        ):
            with self.assertRaises(asyncio.CancelledError):
                await guest._http_request(guest.DEFAULT_CONTROL_URL, "GET", "/meta")
        self.assertTrue(
            fake_sock.closed,
            "vsock socket must be closed when sock_connect is cancelled",
        )


if __name__ == "__main__":
    unittest.main()
