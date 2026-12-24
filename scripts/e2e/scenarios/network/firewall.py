#!/usr/bin/env python3
"""Scenario: a Machine port cannot take over roddare's own ports, and roddare's
firewall rules come back after something else flushed them."""

import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import localhost
import services


def main() -> None:
    print("=== Machine ports leave DNS and the API alone; flushed rules return ===")
    cluster.boot_two_machines()
    refused = services.run("thief", "--port", str(cluster.PORT), on="m1", check=False)
    if refused.returncode == 0 or "reserved for roddare" not in refused.stderr:
        harness.fail(f"a Service was given the Coordinator's port: {refused.stderr}")
    print("PASS: the port the Coordinator listens on is refused")

    # On m1, whose bridge gateway answers DNS and the internal API.
    ports = ["--port", "53/udp", "--port", "53", "--port", "7777", "--port", "80"]
    services.run("greedy", *ports, on="m1")
    services.run("web", on="m1")
    services.wait_running("greedy", "web")
    harness.retry(
        20,
        "the Machine port answers",
        lambda: b"nginx" in localhost.fetch(f"http://{cluster.lan_ipv4('m1')}/"),
    )
    harness.retry(
        20,
        "DNS still answers next to a Service with port 53",
        lambda: services.resolve_in("web", "greedy") == services.instance_ipv4("greedy"),
    )
    harness.retry(
        20,
        "the API still answers next to a Service with port 7777",
        lambda: "greedy"
        in cluster.runc(
            "exec", "web", "wget", "-qO-", "-T", "2", "http://coordinator:7777/api/v1/services"
        ).stdout,
    )
    print("PASS: ports 53 and 7777 of a Service leave the bridge gateway alone")

    subprocess.run(["nft", "flush", "ruleset"], check=True)
    harness.retry(
        20,
        "the Machine port answers again",
        lambda: b"nginx" in localhost.fetch(f"http://{cluster.lan_ipv4('m1')}/"),
    )

    def rules() -> str:
        listing = ["nft", "list", "table", "inet", "roddare"]
        return subprocess.run(listing, capture_output=True, text=True).stdout

    harness.retry(20, "NAT is back", lambda: "masquerade" in rules() and "dport 53 accept" in rules())
    print("PASS: the rules returned after nft flush ruleset")


if __name__ == "__main__":
    main()
