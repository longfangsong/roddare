#!/usr/bin/env python3
"""Scenario: a container has a writable rootfs, /tmp, /dev and /sys, and
loopback works inside it (step 8 of the original)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== a container has a writable rootfs, /tmp, /dev and /sys, and loopback ===")
    lib.boot_two_machines()
    # The container only stays running when every check passes: if one fails
    # the command exits at once and the Service shows as restarting instead of
    # running. Writing to /etc (not just /tmp) proves the overlay layer is
    # really there.
    lib.roddare(
        "service",
        "run",
        "fscheck",
        "--image",
        "alpine",
        "--",
        "sh",
        "-c",
        'set -e; echo hi > /tmp/probe; echo hi > /etc/probe; cat /dev/null; '
        "head -c 16 /dev/urandom > /dev/null; ls /sys > /dev/null; "
        'grep -q "roddare-fscheck" /etc/hosts; '
        'ip link show lo | grep -q "<LOOPBACK,UP"; '
        'mkdir -p /tmp/www; echo loopback-ok > /tmp/www/index.html; '
        'busybox httpd -p 127.0.0.1:18081 -h /tmp/www; '
        'wget -q -O - http://127.0.0.1:18081/ | grep -q loopback-ok; '
        "sleep 3600",
    )
    lib.wait_service_state("fscheck", "running", 90)
    print(
        "PASS: container wrote to its rootfs and /tmp, opened /dev/null, "
        "read /sys and /etc/hosts, and reached 127.0.0.1 over loopback"
    )


if __name__ == "__main__":
    main()
