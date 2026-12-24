#!/usr/bin/env python3
"""Scenario: a Service whose image cannot be pulled says why and does not get in
the way of the other Services on its Machine."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import localhost
import services


def main() -> None:
    print("=== a broken image stays that Service's own problem ===")
    cluster.boot_two_machines()
    # Refused at once, without asking any registry on the internet.
    services.run("broken", image="127.0.0.1:1/none:1", on="m1")
    services.wait_state("broken", "could not start", 60)
    print("PASS: the reason is visible to the operator")

    services.run("web", "--port", "80", on="m1")
    services.wait_running("web")
    url = f"http://{cluster.lan_ipv4('m1')}/"
    harness.retry(20, "web answers on its Machine port", lambda: b"nginx" in localhost.fetch(url))
    print("PASS: another Service on that Machine started and opened its Machine port")


if __name__ == "__main__":
    main()
