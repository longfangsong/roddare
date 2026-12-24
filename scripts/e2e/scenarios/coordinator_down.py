#!/usr/bin/env python3
"""Scenario: Coordinator down, Services keep running and find each other; restart
adopts them."""

import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lan
import lib


def main() -> None:
    print("=== Coordinator down, Services keep running; restart adopts them ===")
    lan.boot(images=["nginx:alpine"])
    nginx = ["--image", "nginx:alpine"]
    # The Coordinator is on m1, and so is what m2 calls.
    lib.roddare("service", "run", "web1", *nginx, "--on", "m1")
    lib.roddare("service", "run", "caller", *nginx, "--on", "m2")
    for service in ("web1", "caller"):
        lib.wait_service_state(service, "running", 60)
    lib.retry(20, "caller reaches web1 by name", lambda: lib.reaches("caller", "http://web1/"))

    before = {service: lib.running_instance(service) for service in ("web1", "caller")}

    def check_untouched(when: str) -> None:
        now = {service: lib.instance(service) for service in before}
        if now != before:
            lib.fail(f"Instances changed {when}: {before} -> {now}")

    lib.stop_init()
    for _ in range(5):
        if not lib.reaches("caller", "http://web1/"):
            lib.fail("caller lost web1 when the Coordinator stopped")
        time.sleep(1)
    check_untouched("while the Coordinator was down")
    print("PASS: Services kept running and reached each other by name without the Coordinator")

    lib.start_init()
    lib.retry(30, "both Machines report again", lambda: all(
        lib.service(service)["state"]["kind"] == "running" for service in before
    ))
    # Long enough for a few heartbeats to have changed something.
    time.sleep(8)
    check_untouched("when the Coordinator came back")
    if not lib.reaches("caller", "http://web1/"):
        lib.fail("caller lost web1 when the Coordinator came back")
    print("PASS: the restarted Coordinator adopted both Instances")


if __name__ == "__main__":
    main()
