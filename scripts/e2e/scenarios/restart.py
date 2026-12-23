#!/usr/bin/env python3
"""Scenario: kill a container, check it is restarted (step 3 of the original)."""

import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== kill a container, check it is restarted ===")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.wait_service_state("web1", "running", 60)

    before = lib.running_instance("web1")
    lib.runc("kill", "web1", "KILL")
    # Wait for the restart count to reach >= 1 while running. The "restarting"
    # phase may be missed entirely (heartbeats carry observed state every 3 s and
    # the back-off can be shorter than one heartbeat interval), so the restart
    # count is the only reliable signal.
    deadline = time.monotonic() + 60
    while True:
        line = lib.service_line("web1")
        fields = line.split()
        try:
            rc = int(fields[-1]) if fields else 0
        except ValueError:
            rc = 0
        if "running" in line and rc >= 1:
            break
        if time.monotonic() >= deadline:
            lib.fail(f"web1 never restarted (last: {line or '<missing>'})")
        time.sleep(0.5)
    if lib.running_instance("web1") == before:
        lib.fail("the restart count grew but the same process is running")
    print(f"PASS: web1 restarted (count={rc})")


if __name__ == "__main__":
    main()