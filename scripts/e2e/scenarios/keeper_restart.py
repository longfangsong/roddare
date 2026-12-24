#!/usr/bin/env python3
"""Scenario: a Machine that restarts while the Coordinator is down starts its
Instances from the last assignment it received."""

import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== a Machine restarts without its Coordinator ===")
    m2 = lib.boot_two_machines()
    lib.roddare("service", "run", "web", "--image", "nginx:alpine", "--on", "m2")
    lib.wait_service_state("web", "running", 60)
    before = lib.running_instance("web")

    lib.stop_init()
    m2.terminate()
    m2.wait(timeout=10)
    # What a reboot leaves behind: no container and no record of one.
    lib.runc("delete", "--force", "web")
    # And a route that something else took away, while the bridge kept its address.
    subnet = ["10.2.0.0/24", "dev", "roddare0"]
    subprocess.run(["ip", "route", "del", *subnet], check=True)

    m2 = lib.join_machine("m2")
    lib.retry(30, "web started again", lambda: lib.instance("web") not in (None, before))
    if m2.poll() is not None:
        lib.fail("the Keeper gave up on the unreachable Coordinator")
    print("PASS: the Instance came back while the Coordinator was down")
    if not subprocess.run(["ip", "route", "show", *subnet], capture_output=True).stdout:
        lib.fail("the Instance's subnet has no route")
    print("PASS: so did the route to it")

    after = lib.running_instance("web")
    lib.start_init()
    lib.wait_service_state("web", "running", 30)
    if lib.instance("web") != after:
        lib.fail("the Instance was replaced when the Coordinator returned")
    print("PASS: the returning Coordinator took the Instance over as it was")


if __name__ == "__main__":
    main()
