#!/usr/bin/env python3
"""Scenario: Instances keep their network when a port joins or leaves the bridge
they share."""

import atexit
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def ip(*args: str) -> None:
    subprocess.run(["ip", *args], check=True)


def main() -> None:
    print("=== a port joins and leaves the bridge; an Instance keeps its gateway ===")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web", "--image", "nginx:alpine", "--on", "m1")
    lib.wait_service_state("web", "running", 60)

    def reaches_gateway() -> bool:
        ping = ["ping", "-c", "1", "-W", "2", "10.1.0.1"]
        return lib.runc("exec", "web", *ping, check=False).returncode == 0

    lib.retry(10, "web reaches its gateway", reaches_gateway)

    # The lowest address there can be, which a bridge would take for its own.
    atexit.register(subprocess.run, ["ip", "link", "del", "low0"], capture_output=True)
    ip("link", "add", "low0", "address", "02:00:00:00:00:01", "type", "veth", "peer", "low1")
    ip("link", "set", "low0", "master", "roddare0", "up")
    if not reaches_gateway():
        lib.fail("web lost its gateway when a port joined the bridge")
    ip("link", "del", "low0")
    if not reaches_gateway():
        lib.fail("web lost its gateway when a port left the bridge")
    print("PASS: ports come and go without cutting off an Instance")


if __name__ == "__main__":
    main()
