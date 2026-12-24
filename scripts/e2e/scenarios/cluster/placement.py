#!/usr/bin/env python3
"""Scenario: two Services land on different Machines."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import services


def main() -> None:
    print("=== two Services land on different Machines ===")
    cluster.boot_two_machines()
    services.run("web1")
    services.run("web2")
    services.wait_running("web1", "web2")
    m_web1 = services.view("web1")["machine"]
    m_web2 = services.view("web2")["machine"]
    if m_web1 == m_web2:
        harness.fail(f"both Services landed on {m_web1}")
    print(f"PASS: web1 on {m_web1}, web2 on {m_web2}")


if __name__ == "__main__":
    main()
