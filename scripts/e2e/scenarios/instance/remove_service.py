#!/usr/bin/env python3
"""Scenario: remove a Service, its container is gone."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import lib


def main() -> None:
    print("=== remove a Service, its container is gone ===")
    lib.boot_two_machines()
    lib.run_service("web2")
    lib.wait_running("web2")

    lib.running_instance("web2")
    lib.roddare("service", "rm", "web2")
    lib.retry(
        30,
        "web2 container removed",
        lambda: not lib.instance_exists("web2"),
    )
    print("PASS: web2 removed, container gone")


if __name__ == "__main__":
    main()
