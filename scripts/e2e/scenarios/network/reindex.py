#!/usr/bin/env python3
"""Scenario: a rebuilt Coordinator hands the Machines other subnets; their
Instances move to addresses that work."""

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import lan
import localhost
import services


def main() -> None:
    print("=== Machines are handed other subnets while their Keepers run ===")
    m2 = lan.boot(images=["nginx:alpine"])["m2"]
    services.run("on-m1", on="m1")
    services.run("on-m2", "--port", "80", on="m2")
    services.wait_running("on-m1", "on-m2")
    if not services.instance_ipv4("on-m2").startswith("10.2.0."):
        harness.fail(f"on-m2 started at {services.instance_ipv4('on-m2')}")

    # What a rebuild with another join order ends in.
    cluster.stop_init()
    state = json.loads(cluster.STATE.read_text())
    state["machines"]["m1"]["subnet_index"] = 2
    state["machines"]["m2"]["subnet_index"] = 1
    cluster.STATE.write_text(json.dumps(state))
    cluster.start_init()

    def moved(service: str, subnet: str) -> bool:
        address = services.instance_ipv4(service)
        return address.startswith(subnet) and services.instance(service) is not None

    harness.retry(40, "on-m2 has an address on 10.1.0.0/24", lambda: moved("on-m2", "10.1.0."))
    harness.retry(40, "on-m1 has an address on 10.2.0.0/24", lambda: moved("on-m1", "10.2.0."))
    if m2.poll() is not None:
        harness.fail("m2's Keeper stopped")
    print("PASS: both Instances were replaced on their Machine's new subnet")

    def reaches(caller: str, callee: str) -> bool:
        # The callee's Machine has to find its Instance for a packet from outside, and
        # not know it already from what the Instance sent.
        machine = services.view(callee)["machine"]
        for family in ("-4", "-6"):
            cluster.run_on(machine, "ip", family, "neigh", "flush", "dev", "roddare0")
        # By name leads to the IPv6 address.
        urls = (f"http://{callee}/", f"http://{services.instance_ipv4(callee)}/")
        return all(services.reaches(caller, url) for url in urls)

    for caller, callee in (("on-m1", "on-m2"), ("on-m2", "on-m1")):
        harness.retry(30, f"{caller} reaches {callee}", lambda: reaches(caller, callee))
    print("PASS: they reach each other by name across the LAN, through the DNS responders' new addresses")

    url = f"http://{cluster.lan_ipv4('m2')}/"
    harness.retry(20, "the Machine port follows", lambda: b"nginx" in localhost.fetch(url))
    print("PASS: the Machine port leads to the new address")


if __name__ == "__main__":
    main()
