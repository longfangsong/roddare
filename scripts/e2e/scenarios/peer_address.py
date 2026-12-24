#!/usr/bin/env python3
"""Scenario: a Machine whose LAN address changes is reached through the new one,
even when the old address begins with it."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lan
import lib


def main() -> None:
    print("=== a peer's new LAN address replaces the old route ===")
    m2 = lan.boot(images=["nginx:alpine"])["m2"]
    nginx = ["--image", "nginx:alpine"]
    lib.roddare("service", "run", "caller", *nginx, "--on", "m1")
    lib.roddare("service", "run", "web", *nginx, "--on", "m2")
    for service in ("caller", "web"):
        lib.wait_service_state(service, "running", 60)
    web = lib.running_instance("web")
    # Not by name, which may lead to the IPv6 address: m2 keeps that one.
    url = f"http://{lib.instance_ipv4('web')}/"
    lib.retry(20, "caller reaches web", lambda: lib.reaches("caller", url))

    def next_hop() -> str:
        fields = lib.run_on("m1", "ip", "route", "show", "10.2.0.0/24").stdout.split()
        return fields[fields.index("via") + 1]

    # The longer address begins with the shorter one: there and back again.
    short = lan.IPV4["m2"]
    for address in (f"{short}1", short):
        m2.terminate()
        m2.wait(timeout=10)
        lan.move("m2", address)
        if lib.reaches("caller", url):
            lib.fail("web answers at an address that m2 no longer has")
        m2 = lib.join_machine("m2")
        lib.retry(20, f"m2's subnet is routed through {address}", lambda: next_hop() == address)
        lib.retry(10, f"caller reaches web through {address}", lambda: lib.reaches("caller", url))
        print(f"PASS: the route followed m2 to {address}, and Services with it")
    if lib.instance("web") != web:
        lib.fail("web was replaced, though only its Machine's address changed")


if __name__ == "__main__":
    main()
