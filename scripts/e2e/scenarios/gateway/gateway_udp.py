#!/usr/bin/env python3
"""Scenario: the gateway forwards UDP by listening port, over both IP versions. No
cluster: the backends are servers on this host."""

import socket
import sys
import threading
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import gateway
import harness
import localhost

PORT, PORT_TO_V6, PORT_TO_DUAL = 15354, 15356, 15357
BACKEND_V4, BACKEND_V6 = 15353, 15355


def start_echo(family: int, host: str, port: int) -> None:
    server = socket.socket(family, socket.SOCK_DGRAM)
    server.bind((host, port))

    def echo() -> None:
        while True:
            data, client = server.recvfrom(65535)
            server.sendto(data, client)

    threading.Thread(target=echo, daemon=True).start()


def answers(port: int, host: str = "127.0.0.1") -> bool:
    """Whether one datagram to the gateway comes back."""
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    with socket.socket(family, socket.SOCK_DGRAM) as client:
        client.settimeout(1)
        client.sendto(b"ping", (host, port))
        try:
            return client.recvfrom(1024)[0] == b"ping"
        except OSError:
            return False


def main() -> None:
    print("=== the gateway forwards UDP ===")
    ipv6 = localhost.ipv6_available()
    start_echo(socket.AF_INET, "127.0.0.1", BACKEND_V4)
    hosts = {"echo4.roddare": "127.0.0.1"}
    routes = [{"listen": PORT, "service": "echo4", "port": BACKEND_V4}]
    if ipv6:
        start_echo(socket.AF_INET6, "::1", BACKEND_V6)
        hosts["echo6.roddare"] = "::1"
        # Listens on IPv4 only, though the name has both, as on a dual-stack Machine.
        hosts["dual.roddare"] = ["::1", "127.0.0.1"]
        routes.append({"listen": PORT_TO_V6, "service": "echo6", "port": BACKEND_V6})
        routes.append({"listen": PORT_TO_DUAL, "service": "dual", "port": BACKEND_V4})
    localhost.add_hosts(hosts)
    gateway.write_config(udp=routes)
    gateway.start()

    harness.retry(10, "the UDP route answers", lambda: answers(PORT))
    print("PASS: UDP traffic is forwarded by listening port")
    if ipv6:
        harness.retry(5, "it answers an IPv6 client", lambda: answers(PORT, "::1"))
        print("PASS: IPv6 clients reach UDP routes")
        harness.retry(5, "a Service on IPv6 answers", lambda: answers(PORT_TO_V6))
        print("PASS: UDP forwards to IPv6 upstreams")
        # The first datagram may be lost to the address nobody listens on.
        harness.retry(5, "a UDP Service on IPv4 only answers", lambda: answers(PORT_TO_DUAL))
        for _ in range(5):
            if not answers(PORT_TO_DUAL):
                harness.fail("the gateway went back to the address that refuses")
        print("PASS: UDP reaches a dual-stack Service that listens on IPv4 only")
    else:
        print("SKIP: IPv6 loopback is not available on this host")

    gateway.write_config(udp=[])
    harness.retry(10, "the UDP route is gone", lambda: not answers(PORT))
    gateway.write_config(udp=routes)
    harness.retry(10, "the UDP route is back", lambda: answers(PORT))
    print("PASS: a removed route can be added again")


if __name__ == "__main__":
    main()
