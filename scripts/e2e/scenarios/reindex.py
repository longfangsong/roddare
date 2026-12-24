#!/usr/bin/env python3
"""Scenario: a rebuilt Coordinator hands the Machines other subnets; their
Instances move to addresses that work."""

import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lan
import lib


def main() -> None:
    print("=== Machines are handed other subnets while their Keepers run ===")
    m2 = lan.boot(images=["nginx:alpine"])["m2"]
    lib.roddare("service", "run", "on-m1", "--image", "nginx:alpine", "--on", "m1")
    lib.roddare(
        "service", "run", "on-m2", "--image", "nginx:alpine", "--on", "m2", "--port", "80"
    )
    for service in ("on-m1", "on-m2"):
        lib.wait_service_state(service, "running", 60)
    if not lib.instance_ipv4("on-m2").startswith("10.2.0."):
        lib.fail(f"on-m2 started at {lib.instance_ipv4('on-m2')}")

    # What a rebuild with another join order ends in.
    lib.stop_init()
    state = json.loads(lib.STATE.read_text())
    state["machines"]["m1"]["subnet_index"] = 2
    state["machines"]["m2"]["subnet_index"] = 1
    lib.STATE.write_text(json.dumps(state))
    lib.start_init()

    def moved(service: str, subnet: str) -> bool:
        address = lib.instance_ipv4(service)
        return address.startswith(subnet) and lib.instance(service) is not None

    lib.retry(40, "on-m2 has an address on 10.1.0.0/24", lambda: moved("on-m2", "10.1.0."))
    lib.retry(40, "on-m1 has an address on 10.2.0.0/24", lambda: moved("on-m1", "10.2.0."))
    if m2.poll() is not None:
        lib.fail("m2's Keeper stopped")
    print("PASS: both Instances were replaced on their Machine's new subnet")

    def reaches(caller: str, callee: str) -> bool:
        # The callee's Machine has to find its Instance for a packet from outside, and
        # not know it already from what the Instance sent.
        machine = lib.service(callee)["machine"]
        for family in ("-4", "-6"):
            lib.run_on(machine, "ip", family, "neigh", "flush", "dev", "roddare0")
        # By name leads to the IPv6 address.
        urls = (f"http://{callee}/", f"http://{lib.instance_ipv4(callee)}/")
        return all(lib.reaches(caller, url) for url in urls)

    for caller, callee in (("on-m1", "on-m2"), ("on-m2", "on-m1")):
        lib.retry(30, f"{caller} reaches {callee}", lambda: reaches(caller, callee))
    print("PASS: they reach each other by name across the LAN, through the DNS responders' new addresses")

    url = f"http://{lib.lan_ipv4('m2')}/"
    lib.retry(20, "the Machine port follows", lambda: b"nginx" in lib.fetch(url))
    print("PASS: the Machine port leads to the new address")


if __name__ == "__main__":
    main()
