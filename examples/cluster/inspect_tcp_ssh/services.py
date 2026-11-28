"""Guest TCP services (HTTP :8080 + interactive line protocol :2222) used by
examples/cluster/inspect_tcp_ssh.py."""

import http.server
import json
import socketserver
import threading
import urllib.request


class HttpHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        body = json.dumps(
            {
                "service": "guest-http",
                "path": self.path,
                "payload": "X" * 8192,
            }
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args: object) -> None:
        pass


class LineHandler(socketserver.StreamRequestHandler):
    def handle(self) -> None:
        self.wfile.write(b"SSH-2.0-RewindMock_1.0\r\n")
        self.wfile.flush()
        for raw in self.rfile:
            cmd = raw.decode("utf-8", "replace").strip()
            if cmd == "quit":
                self.wfile.write(b"BYE\n")
                self.wfile.flush()
                break
            self.wfile.write(f"EXEC_OK:{cmd}\n".encode())
            self.wfile.flush()


class ReuseTCP(socketserver.ThreadingTCPServer):
    allow_reuse_address = True


def main() -> None:
    http_srv = ReuseTCP(("0.0.0.0", 8080), HttpHandler)
    ssh_srv = ReuseTCP(("0.0.0.0", 2222), LineHandler)
    threading.Thread(target=http_srv.serve_forever, daemon=True).start()
    threading.Thread(target=ssh_srv.serve_forever, daemon=True).start()

    # Signal host that both services are listening, then park on a barrier.
    urllib.request.urlopen("http://rewind/signal/ready").read()
    urllib.request.urlopen("http://rewind/barrier/shutdown").read()


if __name__ == "__main__":
    main()
