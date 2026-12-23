#!/usr/bin/env python3
"""Scenario: remove a Service, its container is gone (step 7 of the original)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== remove a Service, its container is gone ===")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web2", "--image", "nginx:alpine")
    lib.wait_service_state("web2", "running", 60)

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