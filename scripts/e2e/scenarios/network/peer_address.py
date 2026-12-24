#!/usr/bin/env python3
"""Scenario: a Machine whose LAN address changes is reached through the new one,
even when the old address begins with it."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import lan
import services


def main() -> None:
    print("=== a peer's new LAN address replaces the old route ===")
    m2 = lan.boot(images=["nginx:alpine"])["m2"]
    services.run("caller", on="m1")
    services.run("web", on="m2")
    services.wait_running("caller", "web")
    web = services.running_instance("web")
    # Not by name, which may lead to the IPv6 address: m2 keeps that one.
    url = f"http://{services.instance_ipv4('web')}/"
    harness.retry(20, "caller reaches web", lambda: services.reaches("caller", url))

    def next_hop() -> str:
        fields = cluster.run_on("m1", "ip", "route", "show", "10.2.0.0/24").stdout.split()
        return fields[fields.index("via") + 1]

    # The longer address begins with the shorter one: there and back again.
    short = lan.IPV4["m2"]
    for address in (f"{short}1", short):
        m2.terminate()
        m2.wait(timeout=10)
        lan.move("m2", address)
        if services.reaches("caller", url):
            harness.fail("web answers at an address that m2 no longer has")
        m2 = cluster.join_machine("m2")
        harness.retry(20, f"m2's subnet is routed through {address}", lambda: next_hop() == address)
        harness.retry(10, f"caller reaches web through {address}", lambda: services.reaches("caller", url))
        print(f"PASS: the route followed m2 to {address}, and Services with it")
    if services.instance("web") != web:
        harness.fail("web was replaced, though only its Machine's address changed")


if __name__ == "__main__":
    main()
