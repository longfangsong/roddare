#!/usr/bin/env python3
"""Scenario: kill a container, check it is restarted."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import services


def main() -> None:
    print("=== kill a container, check it is restarted ===")
    cluster.boot_two_machines()
    services.run("web1")
    services.wait_running("web1")

    before = services.running_instance("web1")
    cluster.runc("kill", "web1", "KILL")
    # Wait for the restart count to reach >= 1 while running. The "restarting"
    # phase may be missed entirely (heartbeats carry observed state every 3 s and
    # the back-off can be shorter than one heartbeat interval), so the restart
    # count is the only reliable signal.
    def restarted() -> bool:
        view = services.view("web1")
        return view["state"]["kind"] == "running" and view["restarts"] >= 1

    harness.retry(60, "web1 runs again and its restart is counted", restarted)
    if services.running_instance("web1") == before:
        harness.fail("the restart count grew but the same process is running")
    print(f"PASS: web1 restarted (count={services.view('web1')['restarts']})")


if __name__ == "__main__":
    main()
