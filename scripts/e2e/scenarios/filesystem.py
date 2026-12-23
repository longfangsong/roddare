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
        '(echo loopback-ok | nc -l -p 18081 -s 127.0.0.1 &); sleep 1; '
        'nc -w 5 127.0.0.1 18081 < /dev/null | grep -q loopback-ok; '
        # Owner, group and mode as the image has them.
        'test "$(stat -c %u:%g:%a /etc/shadow)" = 0:42:640; '
        'test "$(stat -c %a /var/tmp)" = 1777; '
        "sleep 3600",
    )
    lib.wait_service_state("fscheck", "running", 90)
    print(
        "PASS: container wrote to its rootfs and /tmp, opened /dev/null, "
        "read /sys and /etc/hosts, and reached 127.0.0.1 over loopback"
    )
    for private in (lib.state_dir("m1") / "images", lib.state_dir("m2") / "images", lib.BUNDLES):
        for path in private.iterdir() if private == lib.BUNDLES else [private]:
            if path.stat().st_mode & 0o077:
                lib.fail(f"other users of the Machine can enter {path}")
    print("PASS: files keep their owner and mode, out of reach of the Machine's other users")


if __name__ == "__main__":
    main()
