#!/usr/bin/env python3
"""Scenario: init m1 and join m2."""

import sys
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness


def main() -> None:
    print("=== init m1 and join m2 ===")
    cluster.boot_two_machines()
    print("PASS: both Machines joined")

    # No Service is declared, yet the Coordinator answers on its bridge gateway,
    # without an Access key because the request comes from the cluster subnet.
    def reachable() -> bool:
        with urllib.request.urlopen("http://10.1.0.1:7777/api/v1/machines", timeout=2) as reply:
            return reply.status == 200

    harness.retry(20, "the Coordinator answers on 10.1.0.1:7777", reachable)
    print("PASS: a cluster without Services serves its internal API")


if __name__ == "__main__":
    main()
