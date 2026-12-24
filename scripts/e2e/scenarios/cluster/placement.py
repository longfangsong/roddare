#!/usr/bin/env python3
"""Scenario: two Services land on different Machines."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import lib


def main() -> None:
    print("=== two Services land on different Machines ===")
    lib.boot_two_machines()
    lib.run_service("web1")
    lib.run_service("web2")
    lib.wait_running("web1", "web2")
    m_web1 = lib.service("web1")["machine"]
    m_web2 = lib.service("web2")["machine"]
    if m_web1 == m_web2:
        lib.fail(f"both Services landed on {m_web1}")
    print(f"PASS: web1 on {m_web1}, web2 on {m_web2}")


if __name__ == "__main__":
    main()
