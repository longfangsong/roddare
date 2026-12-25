#!/usr/bin/env python3
"""Scenario: the gateway redirects to HTTPS, terminates TLS and drops a client that
never starts it. No cluster: the backend is a server on this host."""

import socket
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import gateway
import harness


def main() -> None:
    print("=== the gateway terminates TLS ===")
    gateway.start_echo()
    gateway.write_config(
        http=[
            gateway.http_route(host, "echo", gateway.ECHO_PORT, tls=gateway.manual_tls())
            for host in ("secure.test", "*.wild.test")
        ]
    )
    gateway.start()

    for host in ("secure.test", "one.wild.test"):
        gateway.wait_status(host, 301)
        _, headers, _ = gateway.request(host)
        if headers.get("location") != f"https://{host}:{gateway.HTTPS_PORT}/":
            harness.fail(f"{host} redirects elsewhere: {headers}")
        body = gateway.wait_status(host, 200, https=True)
        if b"x-forwarded-proto: https" not in body.lower():
            harness.fail(f"the backend of {host} was not told of HTTPS: {body}")
    print("PASS: HTTP redirects to HTTPS and the gateway terminates TLS, also under a wildcard")

    with socket.create_connection(("127.0.0.1", gateway.HTTPS_PORT), 10) as stalled:
        stalled.settimeout(20)
        if stalled.recv(1) != b"":
            harness.fail("a client that never starts TLS was answered")
    print("PASS: a client that stalls in the TLS handshake is dropped")


if __name__ == "__main__":
    main()
