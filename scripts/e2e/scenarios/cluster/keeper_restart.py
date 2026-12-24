#!/usr/bin/env python3
"""Scenario: a Machine whose Keeper or that itself restarts while the Coordinator is
down starts its Instances from the last assignment it received."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import lan
import services


def main() -> None:
    print("=== a Machine restarts without its Coordinator ===")
    m2 = lan.boot(images=["nginx:alpine"])["m2"]
    services.run("caller", on="m1")
    services.run("web", on="m2")
    services.wait_running("caller", "web")
    before = services.running_instance("web")
    # By address: m1's DNS responder is down together with the Coordinator.
    url = f"http://{services.instance_ipv4('web')}/"
    harness.retry(20, "caller reaches web", lambda: services.reaches("caller", url))

    cluster.stop_init()
    m2.terminate()
    m2.wait(timeout=10)
    if services.instance("web") != before or not services.reaches("caller", url):
        harness.fail("web did not keep serving without a Keeper on either Machine")
    print("PASS: Services reach each other across Machines while no Keeper runs")

    # A route that something else took away, while the bridge kept its address.
    subnet = ["10.2.0.0/24", "dev", "roddare0"]
    cluster.run_on("m2", "ip", "route", "del", *subnet)
    m2 = cluster.join_machine("m2")
    harness.retry(20, "the route is back", lambda: cluster.run_on("m2", "ip", "route", "show", *subnet).stdout)
    harness.retry(10, "caller reaches web again", lambda: services.reaches("caller", url))
    if services.instance("web") != before:
        harness.fail("web was replaced though only the Keeper restarted")
    print("PASS: a restarted Keeper restores a route that was lost, and keeps the Instance")

    lan.reboot("m2", m2)
    if services.instance("web"):
        harness.fail("web survived the restart of its Machine, so the check below proves nothing")
    m2 = cluster.join_machine("m2")
    harness.retry(30, "web started again", lambda: services.instance("web"))
    harness.retry(20, "caller reaches web after the restart", lambda: services.reaches("caller", url))
    if m2.poll() is not None:
        harness.fail("the Keeper gave up on the unreachable Coordinator")
    print("PASS: a restarted Machine brings its Instance back while the Coordinator is down")

    after = services.running_instance("web")
    cluster.start_init()
    services.wait_running("web", timeout_secs=30)
    harness.retry(20, "caller reaches web by name", lambda: services.reaches("caller", "http://web/"))
    if services.instance("web") != after:
        harness.fail("the Instance was replaced when the Coordinator returned")
    print("PASS: the returning Coordinator took the Instance over as it was")


if __name__ == "__main__":
    main()
