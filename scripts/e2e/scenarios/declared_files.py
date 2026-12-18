#!/usr/bin/env python3
"""Scenario: a Declared File is written read-only into the Instance, changes
with the declaration, and disappears when it is removed (PRD 0006)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== a Declared File lives read-only in the Instance ===")
    lib.boot_two_machines()

    local = lib.WORK / "config.yaml"
    local.write_text("listen: 8080\n")
    lib.roddare(
        "service",
        "run",
        "web",
        "--image",
        "alpine",
        "--file",
        f"/etc/app/config.yaml={local}",
        "--",
        "sh",
        "-c",
        "grep -q 'listen: 8080' /etc/app/config.yaml"
        " && ! echo x >> /etc/app/config.yaml"
        " && sleep 3600",
    )
    lib.wait_service_state("web", "running", 90)
    # `service show` lists the declared paths; `service ls` has no FILES column.
    lib.retry(
        30,
        "web shows its Declared File",
        lambda: "/etc/app/config.yaml"
        in lib.roddare("service", "show", "web").stdout,
    )
    print("PASS: content present at the path, read-only, before the program starts")

    # Changing the content restarts the Instance with the new content.
    local.write_text("listen: 9090\n")
    lib.roddare(
        "service",
        "run",
        "web",
        "--image",
        "alpine",
        "--file",
        f"/etc/app/config.yaml={local}",
        "--",
        "sh",
        "-c",
        "grep -q 'listen: 9090' /etc/app/config.yaml && sleep 3600",
    )
    lib.wait_service_state("web", "running", 90)
    print("PASS: editing the content restarted the Instance with it")

    # Removing it from the declaration restarts the Instance without it.
    lib.roddare(
        "service",
        "run",
        "web",
        "--image",
        "alpine",
        "--",
        "sh",
        "-c",
        "[ ! -e /etc/app/config.yaml ] && sleep 3600",
    )
    lib.wait_service_state("web", "running", 90)
    print("PASS: removing the declaration removed the file")

    # A Declared File and a Volume may not claim overlapping paths.
    lib.roddare("volume", "create", "data", "--on", "m1")
    clash = lib.roddare(
        "service",
        "run",
        "clash",
        "--image",
        "alpine",
        "--volume",
        "data:/config",
        "--file",
        f"/config/app.yaml={local}",
        check=False,
    )
    if clash.returncode == 0:
        lib.fail("a Declared File inside a Volume's path was accepted")
    print("PASS: a path shared with a Volume is rejected at submission")

    lib.roddare("service", "rm", "web")
    lib.roddare("volume", "rm", "data")


if __name__ == "__main__":
    main()
