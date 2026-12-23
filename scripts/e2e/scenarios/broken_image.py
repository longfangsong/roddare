#!/usr/bin/env python3
"""Scenario: a Service whose image cannot be pulled says why and does not get in
the way of the other Services on its Machine."""

import json
import urllib.request
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== a broken image stays that Service's own problem ===")
    lib.boot_two_machines()
    # Refused at once, without asking any registry on the internet.
    lib.roddare("service", "run", "broken", "--image", "127.0.0.1:1/none:1", "--on", "m1")
    lib.wait_service_state("broken", "could not start", 60)
    print("PASS: the reason is visible to the operator")

    lib.roddare("service", "run", "web", "--image", "nginx:alpine", "--on", "m1", "--port", "80")
    lib.wait_service_state("web", "running", 60)
    address = next(
        machine["lan_ipv4"]
        for machine in json.loads(lib.roddare("machine", "ls", "--json").stdout)
        if machine["name"] == "m1"
    )

    def answers() -> bool:
        with urllib.request.urlopen(f"http://{address}/", timeout=2) as reply:
            return reply.status == 200

    lib.retry(20, "web answers on its Machine port", answers)
    print("PASS: another Service on that Machine started and opened its Machine port")


if __name__ == "__main__":
    main()
