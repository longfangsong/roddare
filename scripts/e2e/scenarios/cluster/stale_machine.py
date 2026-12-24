#!/usr/bin/env python3
"""Scenario: a Machine that is cut off from the LAN is not trusted with new Services,
and a restarted Coordinator does not make its Services' names vanish."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import lan
import services


def main() -> None:
    print("=== a Machine goes silent, then the Coordinator restarts ===")
    lan.boot(images=["nginx:alpine"])
    services.run("caller", on="m1")
    # DNS names have no case; Service names do.
    services.run("Far", on="m2")
    services.wait_running("caller", "Far")
    address = services.instance_ipv4("Far")
    harness.retry(20, "Far resolves", lambda: services.resolve_in("caller", "Far") == address)
    harness.retry(20, "caller reaches Far", lambda: services.reaches("caller", "http://Far/"))
    print("PASS: a Service with a capital in its name resolves")

    far = services.running_instance("Far")
    lan.unplug("m2")
    services.wait_state("Far", "unknown", 30)
    print("PASS: a Service on a silent Machine is not called running")

    # m1 has more Services than m2 by the second one, and still gets both.
    for name in ("new-1", "new-2"):
        services.run(name)
        services.wait_running(name)
        if services.view(name)["machine"] != "m1":
            harness.fail(f"{name} was not placed on m1: {services.line(name)}")
    services.run("pinned", on="m2")
    services.wait_state("pinned", "no heartbeat from m2", 5)
    print("PASS: new Services go to the Machine that is there")

    cluster.stop_init()
    cluster.start_init()
    services.wait_running("caller", timeout_secs=30)
    harness.retry(20, "DNS answers again", lambda: services.resolve_in("caller", "coordinator"))
    if services.resolve_in("caller", "Far") != address:
        harness.fail("Far no longer resolves after the Coordinator restarted")
    print("PASS: the restarted Coordinator did not make a running Service's name vanish")

    lan.plug_back("m2")
    services.wait_running("pinned")
    services.wait_running("Far", timeout_secs=10)
    if services.instance("Far") != far:
        harness.fail("Far was replaced though it never stopped")
    harness.retry(20, "caller reaches Far again", lambda: services.reaches("caller", "http://Far/"))
    print("PASS: the Machine came back and took what waited for it")


if __name__ == "__main__":
    main()
