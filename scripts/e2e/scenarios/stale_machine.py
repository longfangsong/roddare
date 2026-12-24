#!/usr/bin/env python3
"""Scenario: a Machine that is cut off from the LAN is not trusted with new Services,
and a restarted Coordinator does not make its Services' names vanish."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lan
import lib


def main() -> None:
    print("=== a Machine goes silent, then the Coordinator restarts ===")
    lan.boot(images=["nginx:alpine"])
    nginx = ["--image", "nginx:alpine"]
    lib.roddare("service", "run", "caller", *nginx, "--on", "m1")
    # DNS names have no case; Service names do.
    lib.roddare("service", "run", "Far", *nginx, "--on", "m2")
    for service in ("caller", "Far"):
        lib.wait_service_state(service, "running", 60)
    address = lib.instance_ipv4("Far")
    lib.retry(20, "Far resolves", lambda: lib.resolve_in("caller", "Far") == address)
    lib.retry(20, "caller reaches Far", lambda: lib.reaches("caller", "http://Far/"))
    print("PASS: a Service with a capital in its name resolves")

    far = lib.running_instance("Far")
    lan.unplug("m2")
    lib.wait_service_state("Far", "unknown", 30)
    print("PASS: a Service on a silent Machine is not called running")

    # m1 has more Services than m2 by the second one, and still gets both.
    for name in ("new-1", "new-2"):
        lib.roddare("service", "run", name, *nginx)
        lib.wait_service_state(name, "running", 60)
        if lib.service(name)["machine"] != "m1":
            lib.fail(f"{name} was not placed on m1: {lib.service_line(name)}")
    lib.roddare("service", "run", "pinned", *nginx, "--on", "m2")
    lib.wait_service_state("pinned", "no heartbeat from m2", 5)
    print("PASS: new Services go to the Machine that is there")

    lib.stop_init()
    lib.start_init()
    lib.wait_service_state("caller", "running", 30)
    lib.retry(20, "DNS answers again", lambda: lib.resolve_in("caller", "coordinator"))
    if lib.resolve_in("caller", "Far") != address:
        lib.fail("Far no longer resolves after the Coordinator restarted")
    print("PASS: the restarted Coordinator did not make a running Service's name vanish")

    lan.plug_back("m2")
    lib.wait_service_state("pinned", "running", 60)
    lib.wait_service_state("Far", "running", 10)
    if lib.instance("Far") != far:
        lib.fail("Far was replaced though it never stopped")
    lib.retry(20, "caller reaches Far again", lambda: lib.reaches("caller", "http://Far/"))
    print("PASS: the Machine came back and took what waited for it")


if __name__ == "__main__":
    main()
