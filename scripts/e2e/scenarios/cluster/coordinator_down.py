#!/usr/bin/env python3
"""Scenario: Coordinator down, Services keep running and find each other; restart
adopts them."""

import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import lan
import services


def main() -> None:
    print("=== Coordinator down, Services keep running; restart adopts them ===")
    lan.boot(images=["nginx:alpine"])
    # The Coordinator is on m1, and so is what m2 calls.
    services.run("web1", on="m1")
    services.run("caller", on="m2")
    services.wait_running("web1", "caller")
    harness.retry(20, "caller reaches web1 by name", lambda: services.reaches("caller", "http://web1/"))

    before = {service: services.running_instance(service) for service in ("web1", "caller")}

    def check_untouched(when: str) -> None:
        now = {service: services.instance(service) for service in before}
        if now != before:
            harness.fail(f"Instances changed {when}: {before} -> {now}")

    cluster.stop_init()
    for _ in range(5):
        if not services.reaches("caller", "http://web1/"):
            harness.fail("caller lost web1 when the Coordinator stopped")
        time.sleep(1)
    check_untouched("while the Coordinator was down")
    print("PASS: Services kept running and reached each other by name without the Coordinator")

    cluster.start_init()
    harness.retry(30, "both Machines report again", lambda: all(
        services.view(service)["state"]["kind"] == "running" for service in before
    ))
    # Long enough for a few heartbeats to have changed something.
    time.sleep(8)
    check_untouched("when the Coordinator came back")
    if not services.reaches("caller", "http://web1/"):
        harness.fail("caller lost web1 when the Coordinator came back")
    print("PASS: the restarted Coordinator adopted both Instances")


if __name__ == "__main__":
    main()
