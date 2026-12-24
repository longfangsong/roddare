#!/usr/bin/env python3
"""Scenario: gpu constraint waits, then a suitable Machine appears."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import lib


def main() -> None:
    print("=== gpu constraint waits, then a suitable Machine appears ===")
    lib.boot_two_machines()
    lib.run_service("gpujob", "--constraint", "gpu=true", image="alpine", command=["sleep", "3600"])
    lib.wait_service_state("gpujob", "waiting: no Machine with label gpu=true", 30)
    print("PASS: gpujob waits with a reason")
    lib.join_machine("m3", "--label", "gpu=true")
    lib.retry(
        60,
        "gpujob placed on m3",
        lambda: lib.service("gpujob")["machine"] == "m3",
    )
    lib.wait_running("gpujob", timeout_secs=90)
    print("PASS: gpujob started on m3 after it joined with gpu=true")


if __name__ == "__main__":
    main()
