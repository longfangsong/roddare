#!/usr/bin/env python3
"""Scenario: update a Service's image, check the Instance is replaced
(step 4 of the original)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== update a Service's image, check the Instance is replaced ===")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.wait_service_state("web1", "running", 60)

    old = lib.running_instance("web1")
    lib.roddare("service", "run", "web1", "--image", "httpd:alpine")
    lib.retry(
        90,
        "web1 running as a new Instance",
        lambda: lib.instance("web1") not in (None, old),
    )
    # The program itself changed, not only the declaration.
    if lib.runc("exec", "web1", "sh", "-c", "command -v httpd", check=False).returncode != 0:
        lib.fail("the new Instance does not run the new image")
    print("PASS: Instance replaced and running httpd")


if __name__ == "__main__":
    main()