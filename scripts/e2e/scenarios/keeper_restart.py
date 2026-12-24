#!/usr/bin/env python3
"""Scenario: a Machine whose Keeper or that itself restarts while the Coordinator is
down starts its Instances from the last assignment it received."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lan
import lib


def main() -> None:
    print("=== a Machine restarts without its Coordinator ===")
    m2 = lan.boot(images=["nginx:alpine"])["m2"]
    nginx = ["--image", "nginx:alpine"]
    lib.roddare("service", "run", "caller", *nginx, "--on", "m1")
    lib.roddare("service", "run", "web", *nginx, "--on", "m2")
    for service in ("caller", "web"):
        lib.wait_service_state(service, "running", 60)
    before = lib.running_instance("web")
    # By address: m1's DNS responder is down together with the Coordinator.
    url = f"http://{lib.instance_ipv4('web')}/"
    lib.retry(20, "caller reaches web", lambda: lib.reaches("caller", url))

    lib.stop_init()
    m2.terminate()
    m2.wait(timeout=10)
    if lib.instance("web") != before or not lib.reaches("caller", url):
        lib.fail("web did not keep serving without a Keeper on either Machine")
    print("PASS: Services reach each other across Machines while no Keeper runs")

    # A route that something else took away, while the bridge kept its address.
    subnet = ["10.2.0.0/24", "dev", "roddare0"]
    lib.run_on("m2", "ip", "route", "del", *subnet)
    m2 = lib.join_machine("m2")
    lib.retry(20, "the route is back", lambda: lib.run_on("m2", "ip", "route", "show", *subnet).stdout)
    lib.retry(10, "caller reaches web again", lambda: lib.reaches("caller", url))
    if lib.instance("web") != before:
        lib.fail("web was replaced though only the Keeper restarted")
    print("PASS: a restarted Keeper restores a route that was lost, and keeps the Instance")

    lan.reboot("m2", m2)
    if lib.instance("web"):
        lib.fail("web survived the restart of its Machine, so the check below proves nothing")
    m2 = lib.join_machine("m2")
    lib.retry(30, "web started again", lambda: lib.instance("web"))
    lib.retry(20, "caller reaches web after the restart", lambda: lib.reaches("caller", url))
    if m2.poll() is not None:
        lib.fail("the Keeper gave up on the unreachable Coordinator")
    print("PASS: a restarted Machine brings its Instance back while the Coordinator is down")

    after = lib.running_instance("web")
    lib.start_init()
    lib.wait_service_state("web", "running", 30)
    lib.retry(20, "caller reaches web by name", lambda: lib.reaches("caller", "http://web/"))
    if lib.instance("web") != after:
        lib.fail("the Instance was replaced when the Coordinator returned")
    print("PASS: the returning Coordinator took the Instance over as it was")


if __name__ == "__main__":
    main()
