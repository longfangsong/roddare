#!/usr/bin/env python3
"""Scenario: the gateway sends a request to the Service its domain names, and tells
the Service where it comes from."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import gateway
import harness
import localhost


def main() -> None:
    print("=== the gateway routes HTTP by domain ===")
    gateway.boot_with_backends()
    gateway.start_echo()
    gateway.write_config(
        http=[
            gateway.http_route("a.test", "web1"),
            gateway.http_route("b.test", "web2"),
            gateway.http_route("down.test", "web1", port=9),
            gateway.http_route("echo.test", "echo", port=gateway.ECHO_PORT),
        ]
    )
    gateway.start()

    if gateway.wait_status("a.test", 200) == gateway.wait_status("b.test", 200):
        harness.fail("a.test and b.test returned the same body; routing did not hit two Services")
    print("PASS: two domains on one gateway reach two different Services")

    if localhost.ipv6_available():
        gateway.wait_status("a.test", 200, address="::1")
        print("PASS: IPv6 clients reach HTTP routes")
    else:
        print("SKIP: IPv6 loopback is not available on this host")

    gateway.wait_status("unknown.test", 404)
    print("PASS: unknown domains are refused with 404")
    gateway.wait_status("down.test", 502)
    print("PASS: an unreachable backend returns 502")

    forged = {"X-Forwarded-For": "6.6.6.6", "Connection": "X-Hop", "X-Hop": "1"}
    _, _, body = gateway.request("echo.test", headers=forged)
    lines = [line.split(": ", 1) for line in body.decode().split("\n") if line]
    told = {name.lower(): value for name, value in lines}
    want = {"x-forwarded-for": "127.0.0.1", "x-forwarded-proto": "http", "x-forwarded-host": "echo.test"}
    if {name: told.get(name) for name in want} != want or "x-hop" in told:
        harness.fail(f"the backend was sent {told}")
    print("PASS: a backend is told where a request comes from, whatever the client says")

    _, headers, body = gateway.request("a.test")
    _, head, _ = gateway.request("a.test", method="HEAD")
    if head.get("content-length") != str(len(body)):
        harness.fail(f"HEAD has not the length of GET, {len(body)}: {head}")
    status, _, _ = gateway.request("a.test", headers={"If-None-Match": headers["etag"]})
    if status != 304:
        harness.fail(f"a conditional request returned {status}")
    print("PASS: HEAD returns the length of the body, and a conditional request 304")


if __name__ == "__main__":
    main()
