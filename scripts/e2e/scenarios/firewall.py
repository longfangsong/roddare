#!/usr/bin/env python3
"""Scenario: a Machine port cannot take over roddare's own ports, and roddare's
firewall rules come back after something else flushed them."""

import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== Machine ports leave DNS and the API alone; flushed rules return ===")
    lib.boot_two_machines()
    run = ["service", "run"]
    refused = lib.roddare(
        *run, "thief", "--image", "nginx:alpine", "--on", "m1", "--port", str(lib.PORT), check=False
    )
    if refused.returncode == 0 or "reserved for roddare" not in refused.stderr:
        lib.fail(f"a Service was given the Coordinator's port: {refused.stderr}")
    print("PASS: the port the Coordinator listens on is refused")

    # On m1, whose bridge gateway answers DNS and the internal API.
    ports = ["--port", "53/udp", "--port", "53", "--port", "7777", "--port", "80"]
    lib.roddare(*run, "greedy", "--image", "nginx:alpine", "--on", "m1", *ports)
    lib.roddare(*run, "web", "--image", "nginx:alpine", "--on", "m1")
    for service in ("greedy", "web"):
        lib.wait_service_state(service, "running", 60)
    lib.retry(
        20,
        "the Machine port answers",
        lambda: b"nginx" in lib.fetch(f"http://{lib.lan_ipv4('m1')}/"),
    )
    lib.retry(
        20,
        "DNS still answers next to a Service with port 53",
        lambda: lib.resolve_in("web", "greedy") == lib.instance_ipv4("greedy"),
    )
    lib.retry(
        20,
        "the API still answers next to a Service with port 7777",
        lambda: "greedy"
        in lib.runc(
            "exec", "web", "wget", "-qO-", "-T", "2", "http://coordinator:7777/api/v1/services"
        ).stdout,
    )
    print("PASS: ports 53 and 7777 of a Service leave the bridge gateway alone")

    subprocess.run(["nft", "flush", "ruleset"], check=True)
    lib.retry(
        20,
        "the Machine port answers again",
        lambda: b"nginx" in lib.fetch(f"http://{lib.lan_ipv4('m1')}/"),
    )

    def rules() -> str:
        listing = ["nft", "list", "table", "inet", "roddare"]
        return subprocess.run(listing, capture_output=True, text=True).stdout

    lib.retry(20, "NAT is back", lambda: "masquerade" in rules() and "dport 53 accept" in rules())
    print("PASS: the rules returned after nft flush ruleset")


if __name__ == "__main__":
    main()
