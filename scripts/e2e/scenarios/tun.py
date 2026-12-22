#!/usr/bin/env python3
"""Scenario: a Service with CAP_NET_ADMIN can open /dev/net/tun and create a
tun device."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== a Service can open /dev/net/tun and create a tun device ===")
    lib.boot_two_machines()
    lib.roddare(
        "service",
        "run",
        "tuncheck",
        "--image",
        "alpine",
        "--cap-add",
        "NET_ADMIN",
        "--",
        "sh",
        "-c",
        "set -e; [ -c /dev/net/tun ]; exec 3<>/dev/net/tun; "
        "if ! ip tuntap add dev tun0 mode tun 2>/dev/null; then "
        "apk add --no-cache iproute2 >/dev/null; "
        "ip tuntap add dev tun0 mode tun; fi; "
        "ip link show tun0 >/dev/null; sleep 3600",
    )
    lib.wait_service_state("tuncheck", "running", 90)
    print("PASS: /dev/net/tun opened and tun0 created")


if __name__ == "__main__":
    main()
