#!/usr/bin/env python3
"""Scenario: remove a Service, its container is gone."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import services


def main() -> None:
    print("=== remove a Service, its container is gone ===")
    cluster.boot_two_machines()
    services.run("web2")
    services.wait_running("web2")

    services.running_instance("web2")
    cluster.roddare("service", "rm", "web2")
    harness.retry(
        30,
        "web2 container removed",
        lambda: not services.instance_exists("web2"),
    )
    print("PASS: web2 removed, container gone")


if __name__ == "__main__":
    main()
