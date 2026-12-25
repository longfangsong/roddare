#!/usr/bin/env python3
"""Scenario: a Machine port bound to loopback is for the Machine that runs the Service
alone (ADR 0007)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import lan
import localhost
import services


def on_the_machine(host: str) -> bool:
    """Whether a program on m2, where web runs, gets its page."""
    fetch = f"import urllib.request as r; print(r.urlopen('http://{host}/', timeout=2).status)"
    return cluster.run_on("m2", "python3", "-c", fetch, check=False).returncode == 0


def from_the_lan() -> bool:
    """Whether a host that is not a Machine gets it."""
    try:
        return b"nginx" in localhost.fetch(f"http://{lan.IPV4['m2']}/")
    except OSError:
        return False


def from_the_cluster() -> bool:
    return services.reaches("caller", f"http://{lan.IPV4['m2']}/")


def main() -> None:
    print("=== a Machine port on loopback answers the Machine alone ===")
    lan.boot(images=["nginx:alpine"])
    services.run("caller", on="m1")
    services.run("web", "--port", "127.0.0.1:80", on="m2")
    services.wait_running("caller", "web")

    def check_closed() -> None:
        for who, reaches in (
            ("a host on the LAN", from_the_lan),
            ("a Service on the other Machine", from_the_cluster),
            ("the Machine by its LAN address", lambda: on_the_machine(lan.IPV4["m2"])),
        ):
            if reaches():
                harness.fail(f"{who} reaches a port that is bound to loopback")

    harness.retry(20, "the port answers on 127.0.0.1", lambda: on_the_machine("127.0.0.1"))
    check_closed()
    print("PASS: it answers on 127.0.0.1, and nobody at the LAN address")

    # The same requests do get through to a port that is open to all.
    services.run("web", "--port", "80", on="m2")
    harness.retry(30, "the port answers the LAN", from_the_lan)
    harness.retry(20, "the port answers the cluster", from_the_cluster)
    print("PASS: bound to every address, it answers them")

    services.run("web", "--port", "127.0.0.1:80", on="m2")
    harness.retry(30, "the port is closed to the LAN again", lambda: not from_the_lan())
    harness.retry(20, "the port answers on 127.0.0.1", lambda: on_the_machine("127.0.0.1"))
    check_closed()
    print("PASS: bound to loopback again, it no longer does")

    # Linux has no way to forward ::1. A client must not be left waiting there.
    refused = services.run("web", "--port", "[::1]:80", on="m2", check=False)
    if refused.returncode == 0 or "127.0.0.1" not in refused.stderr:
        harness.fail(f"a port on ::1 was accepted: {refused.stderr}")
    for port in ("127.0.0.1:80", "80"):
        services.run("web", "--port", port, on="m2")
        harness.retry(30, f"port {port} answers", lambda: on_the_machine("127.0.0.1"))
        connect = "import socket; socket.create_connection(('::1', 80), 2)"
        error = cluster.run_on("m2", "python3", "-c", connect, check=False).stderr
        if "ConnectionRefusedError" not in error:
            harness.fail(f"port {port} does not refuse a client on ::1 at once: {error or 'it answers'}")
    print("PASS: ::1 refuses at once")


if __name__ == "__main__":
    main()
