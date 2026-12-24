#!/usr/bin/env python3
"""Scenario: the gateway forwards TCP by listening port, routes TLS by the name in the
handshake (SNI) on a port that Services share, and gets its ports back."""

import socket
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import gateway
import harness
import localhost

RAW_PORT = 15432
SNI_PORT = 18444


def accepts(port: int) -> bool:
    try:
        socket.create_connection(("127.0.0.1", port), timeout=2).close()
        return True
    except OSError:
        return False


def get(sock: socket.socket) -> bytes:
    """The start of the answer to an HTTP request, up to the end of the headers."""
    sock.sendall(b"GET / HTTP/1.1\r\nHost: web\r\n\r\n")
    answer = b""
    while b"\r\n\r\n" not in answer:
        data = sock.recv(4096)
        if not data:
            break
        answer += data
    return answer


def get_raw(address: str) -> bytes:
    with socket.create_connection((address, RAW_PORT), timeout=5) as sock:
        return get(sock)


def get_by_sni(name: str) -> bytes:
    with gateway.connect_tls(name, SNI_PORT) as tls:
        return get(tls)


def main() -> None:
    print("=== the gateway forwards TCP and routes TLS by SNI ===")
    gateway.boot_with_backends()

    def sni_route(name: str, service: str) -> dict:
        tls = gateway.manual_tls()
        return {"listen": SNI_PORT, "sni": name, "service": service, "port": 80, "tls": tls}

    routes = [
        {"listen": RAW_PORT, "service": "web1", "port": 80},
        sni_route("sni.test", "web1"),
        sni_route("sni2.test", "web2"),
    ]
    gateway.write_config(tcp=routes)
    process = gateway.start()

    harness.retry(30, "the raw TCP route answers", lambda: b"HTTP/1.1 200" in get_raw("127.0.0.1"))
    print("PASS: raw TCP traffic is forwarded by listening port")
    if localhost.ipv6_available():
        harness.retry(30, "it answers over IPv6", lambda: b"HTTP/1.1 200" in get_raw("::1"))
        print("PASS: IPv6 clients reach raw TCP routes")
    else:
        print("SKIP: IPv6 loopback is not available on this host")

    for name, server in (("sni.test", b"Server: nginx"), ("sni2.test", b"Server: Apache")):
        answer = get_by_sni(name)
        if b"HTTP/1.1 200" not in answer or server not in answer:
            harness.fail(f"{name} did not lead to {server}: {answer}")
    print("PASS: two TLS Services share one port, told apart by SNI")

    connected = socket.create_connection(("127.0.0.1", RAW_PORT), timeout=5)
    get(connected)
    gateway.write_config(tcp=[])
    harness.retry(10, "the TCP route is gone", lambda: not accepts(RAW_PORT))
    gateway.write_config(tcp=routes)
    harness.retry(10, "the TCP route is back", lambda: accepts(RAW_PORT))
    print("PASS: a removed route can be added again while an old connection is open")

    process.kill()
    process.wait()
    gateway.start()
    harness.retry(5, "the gateway is back", lambda: accepts(RAW_PORT))
    connected.close()
    print("PASS: the gateway restarts while clients of the old one are connected")


if __name__ == "__main__":
    main()
