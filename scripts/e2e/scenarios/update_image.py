#!/usr/bin/env python3
"""Scenario: update a Service's image, check the Instance is replaced
(step 4 of the original), and that the old one runs until the new image is here."""

import socket
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== update a Service's image, check the Instance is replaced ===")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.wait_service_state("web1", "running", 60)

    old = lib.running_instance("web1")
    lib.roddare("service", "run", "web1", "--image", "httpd:alpine")
    lib.retry(
        90,
        "web1 running as a new Instance",
        lambda: lib.instance("web1") not in (None, old),
    )
    # The program itself changed, not only the declaration.
    if lib.runc("exec", "web1", "sh", "-c", "command -v httpd", check=False).returncode != 0:
        lib.fail("the new Instance does not run the new image")
    print("PASS: Instance replaced and running httpd")

    # A registry that takes the connection and never says anything.
    silent = socket.create_server(("127.0.0.1", 0))
    current = lib.running_instance("web1")
    address = lib.instance_ipv4("web1")
    lib.roddare("service", "run", "web1", "--image", f"127.0.0.1:{silent.getsockname()[1]}/none:1")
    deadline = time.monotonic() + 60
    while "keeps running" not in lib.roddare("service", "show", "web1").stdout:
        if lib.instance("web1") != current:
            lib.fail("the old Instance did not survive a pull that hangs")
        lib.fetch(f"http://{address}/")
        if time.monotonic() > deadline:
            lib.fail("a pull that hangs is never given up")
        time.sleep(0.5)
    if lib.instance("web1") != current or "running" not in lib.service_line("web1"):
        lib.fail("the old Instance did not survive a pull that failed")
    print("PASS: a pull that hangs is given up and reported, and the old Instance keeps serving")

    lib.roddare("service", "run", "web1", "--image", "httpd:alpine")
    lib.retry(
        60,
        "the failure is forgotten once the change is taken back",
        lambda: "keeps running" not in lib.roddare("service", "show", "web1").stdout,
    )
    if lib.instance("web1") != current:
        lib.fail("taking the change back replaced the Instance")
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.retry(60, "web1 is replaced again", lambda: lib.instance("web1") not in (None, current))
    print("PASS: a change that is taken back leaves the Instance alone, and the next one works")


if __name__ == "__main__":
    main()