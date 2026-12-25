#!/usr/bin/env python3
"""Scenario: update a Service's image, check the Instance is replaced, and that the old one runs until the new image is here."""

import socket
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import localhost
import services


def main() -> None:
    print("=== update a Service's image, check the Instance is replaced ===")
    cluster.boot_two_machines()
    services.run("web1")
    services.wait_running("web1")

    old = services.running_instance("web1")
    services.run("web1", image="httpd:alpine")
    harness.retry(
        90,
        "web1 running as a new Instance",
        lambda: services.instance("web1") not in (None, old),
    )
    # The program itself changed, not only the declaration.
    if cluster.runc("exec", "web1", "sh", "-c", "command -v httpd", check=False).returncode != 0:
        harness.fail("the new Instance does not run the new image")
    print("PASS: Instance replaced and running httpd")

    # A registry that takes the connection and never says anything.
    silent = socket.create_server(("127.0.0.1", 0))
    current = services.running_instance("web1")
    address = services.instance_ipv4("web1")
    services.run("web1", image=f"127.0.0.1:{silent.getsockname()[1]}/none:1")
    deadline = time.monotonic() + 60
    while "keeps running" not in cluster.roddare("service", "show", "web1").stdout:
        if services.instance("web1") != current:
            harness.fail("the old Instance did not survive a pull that hangs")
        localhost.fetch(f"http://{address}/")
        if time.monotonic() > deadline:
            harness.fail("a pull that hangs is never given up")
        time.sleep(0.5)
    if services.instance("web1") != current or "running" not in services.line("web1"):
        harness.fail("the old Instance did not survive a pull that failed")
    print("PASS: a pull that hangs is given up and reported, and the old Instance keeps serving")

    services.run("web1", image="httpd:alpine")
    harness.retry(
        60,
        "the failure is forgotten once the change is taken back",
        lambda: "keeps running" not in cluster.roddare("service", "show", "web1").stdout,
    )
    if services.instance("web1") != current:
        harness.fail("taking the change back replaced the Instance")
    services.run("web1")
    harness.retry(60, "web1 is replaced again", lambda: services.instance("web1") not in (None, current))
    print("PASS: a change that is taken back leaves the Instance alone, and the next one works")


if __name__ == "__main__":
    main()
