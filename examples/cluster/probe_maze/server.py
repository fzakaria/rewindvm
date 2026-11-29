#!/usr/bin/env python3
"""A replica of `examples/cluster/probe_maze.py`: answers each request after a
delay it draws from the guest kernel's RNG, which a branch reseeds, so which
of the two replicas answers first is a fresh race in every branch."""

import os
import socket
import time

PORT = 9000


def main() -> None:
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(("0.0.0.0", PORT))
    name = socket.gethostname().encode()
    while True:
        data, peer = sock.recvfrom(64)
        delay_us = int.from_bytes(os.urandom(2), "little") % 2000
        time.sleep(delay_us / 1_000_000)
        sock.sendto(data + b" " + name, peer)


if __name__ == "__main__":
    main()
