#!/usr/bin/env python3
"""Scenario: Coordinator down, containers keep running; restart adopts them
(step 6 of the original)."""

import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== Coordinator down, containers keep running; restart adopts them ===")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.wait_service_state("web1", "running", 60)

    before = lib.running_instance("web1")
    lib.stop_init()
    time.sleep(3)
    mid = lib.instance("web1")
    if before != mid:
        lib.fail(f"the Instance did not keep running: {before} -> {mid}")
    print("PASS: the Instance kept running while the Coordinator was down")

    lib.start_init()
    time.sleep(8)
    after = lib.instance("web1")
    if before != after:
        lib.fail(f"the Instance was recreated instead of adopted: {before} -> {after}")
    lib.retry(
        30,
        "services still listed after Coordinator restart",
        lambda: "web1" in lib.roddare("service", "ls").stdout,
    )
    print("PASS: Instance adopted (same process), services still listed")


if __name__ == "__main__":
    main()