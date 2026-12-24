#!/usr/bin/env python3
"""Scenario: a Service with CAP_NET_ADMIN can open /dev/net/tun and create a
tun device."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import services

CREATE_TUN = """
import fcntl, socket, struct, time

TUNSETIFF, IFF_TUN = 0x400454CA, 1
tun = open("/dev/net/tun", "r+b", buffering=0)
fcntl.ioctl(tun, TUNSETIFF, struct.pack("16sH22x", b"tun0", IFF_TUN))
if "tun0" in [name for _, name in socket.if_nameindex()]:
    print("tun0 is there", flush=True)
    time.sleep(3600)
"""


def main() -> None:
    print("=== a Service can open /dev/net/tun and create a tun device ===")
    cluster.boot_two_machines()
    create_tun = {"image": "python:3-alpine", "command": ["python3", "-c", CREATE_TUN]}
    services.run("tuncheck", "--cap-add", "NET_ADMIN", **create_tun)
    services.wait_output("tuncheck", "tun0 is there", 90)
    print("PASS: /dev/net/tun opened and tun0 created")

    # The capability is what allows it.
    services.run("without", **create_tun)
    harness.retry(
        60,
        "creating a tun device without NET_ADMIN is refused",
        lambda: "PermissionError"
        in "".join(
            cluster.roddare("service", "logs", "without", *previous).stdout
            for previous in ([], ["--previous"])
        ),
    )
    print("PASS: without NET_ADMIN it is refused")


if __name__ == "__main__":
    main()
