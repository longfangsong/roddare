#!/usr/bin/env python3
"""Scenario: two Services land on different Machines (step 2 of the original)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== two Services land on different Machines ===")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.roddare("service", "run", "web2", "--image", "nginx:alpine")
    lib.wait_service_state("web1", "running", 60)
    lib.wait_service_state("web2", "running", 60)
    m_web1 = lib.service("web1")["machine"]
    m_web2 = lib.service("web2")["machine"]
    if m_web1 == m_web2:
        lib.fail(f"both Services landed on {m_web1}")
    print(f"PASS: web1 on {m_web1}, web2 on {m_web2}")


if __name__ == "__main__":
    main()