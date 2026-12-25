#!/usr/bin/env python3
"""Scenario: what listens on a Machine's loopback is out of reach of its Instances."""

import socket
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import services


def main() -> None:
    print("=== an Instance cannot reach its Machine's loopback ===")
    cluster.boot_two_machines()
    # Its Machine port needs the setting that lets such packets in.
    services.run("web", "--port", "127.0.0.1:80", on="m1")
    services.wait_running("web")

    server = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    server.bind(("0.0.0.0", 0))
    server.settimeout(3)
    port = server.getsockname()[1]
    gateway = services.instance_ipv4("web").rsplit(".", 1)[0] + ".1"

    def in_the_instance(*cmd: str) -> None:
        """As a program there with NET_ADMIN could, in its network."""
        harness.run(["ip", "netns", "exec", "roddare-web", *cmd])

    # Its own loopback out of the way, 127.0.0.1 leads to the Machine.
    in_the_instance("ip", "addr", "flush", "dev", "lo")
    in_the_instance("ip", "route", "flush", "table", "local", "dev", "lo")
    in_the_instance("ip", "route", "add", "127.0.0.1", "via", gateway)

    def send(address: str) -> None:
        script = f"import socket as s; s.socket(2, 2).sendto(b'{address}', ('{address}', {port}))"
        in_the_instance("python3", "-c", script)

    # The second one shows that the first had the time to arrive.
    send("127.0.0.1")
    send(gateway)
    received = server.recv(100).decode()
    if received == "127.0.0.1":
        harness.fail("a packet from an Instance reached the Machine's 127.0.0.1")
    if received != gateway:
        harness.fail(f"received {received!r}, not what was sent to {gateway}")
    print("PASS: a packet to 127.0.0.1 is dropped, one to the bridge gateway arrives")


if __name__ == "__main__":
    main()
