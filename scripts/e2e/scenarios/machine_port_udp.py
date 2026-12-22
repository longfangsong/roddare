#!/usr/bin/env python3
"""Scenario: a UDP Machine port is reachable from outside the Machine on both
families, through prerouting DNAT, conntrack reverse mapping and postrouting
masquerade."""

import atexit
import ipaddress
import json
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib

UDP_PORT = 15353
CLIENT_NS = "roddare-e2e-client"
VETH_HOST = "rdcli-h"
VETH_CLIENT = "rdcli-c"
# Documentation ranges, distinct from the cluster's 10.x/fd00:x subnets and
# from a typical LAN, so the test client is genuinely off the Machine's LAN
# while still routed to it.
HOST_V4, CLIENT_V4 = "192.0.2.81", "192.0.2.82"
HOST_V6, CLIENT_V6 = "2001:db8:82::1", "2001:db8:82::2"

SERVER_CODE = """
import selectors
import socket
import sys

port = int(sys.argv[1])
selector = selectors.DefaultSelector()
for family, host in ((socket.AF_INET, "0.0.0.0"), (socket.AF_INET6, "::")):
    try:
        sock = socket.socket(family, socket.SOCK_DGRAM)
        if family == socket.AF_INET6:
            sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        sock.bind((host, port))
        sock.setblocking(False)
        selector.register(sock, selectors.EVENT_READ)
    except OSError:
        pass
while True:
    for key, _ in selector.select():
        sock = key.fileobj
        data, peer = sock.recvfrom(65535)
        sock.sendto(data, peer)
"""

CLIENT_CODE = """
import json
import socket
import sys

family = socket.AF_INET6 if sys.argv[1] == "6" else socket.AF_INET
dest = sys.argv[2]
port = int(sys.argv[3])
payload = sys.argv[4].encode()
sock = socket.socket(family, socket.SOCK_DGRAM)
sock.settimeout(5)
sock.sendto(payload, (dest, port))
data, addr = sock.recvfrom(65535)
print(json.dumps({"data": data.decode(), "host": addr[0], "port": addr[1]}))
"""


def _ip(*args: str, check: bool = True) -> None:
    result = subprocess.run(["ip", *args], capture_output=True, text=True)
    if check and result.returncode != 0:
        lib.fail(f"ip {' '.join(args)} failed: {result.stderr.strip()}")


def cleanup_client_netns() -> None:
    _ip("netns", "del", CLIENT_NS, check=False)
    _ip("link", "del", VETH_HOST, check=False)


def setup_client_netns(ipv6: bool) -> None:
    cleanup_client_netns()
    atexit.register(cleanup_client_netns)
    _ip("netns", "add", CLIENT_NS)
    _ip("link", "add", VETH_HOST, "type", "veth", "peer", "name", VETH_CLIENT)
    _ip("link", "set", VETH_CLIENT, "netns", CLIENT_NS)
    _ip("addr", "add", f"{HOST_V4}/30", "dev", VETH_HOST)
    _ip("link", "set", VETH_HOST, "up")
    _ip("netns", "exec", CLIENT_NS, "ip", "link", "set", "lo", "up")
    _ip("netns", "exec", CLIENT_NS, "ip", "link", "set", VETH_CLIENT, "up")
    _ip("netns", "exec", CLIENT_NS, "ip", "addr", "add", f"{CLIENT_V4}/30", "dev", VETH_CLIENT)
    _ip("netns", "exec", CLIENT_NS, "ip", "route", "add", "default", "via", HOST_V4)
    if ipv6:
        _ip("-6", "addr", "add", f"{HOST_V6}/64", "dev", VETH_HOST, "nodad")
        _ip(
            "netns",
            "exec",
            CLIENT_NS,
            "ip",
            "-6",
            "addr",
            "add",
            f"{CLIENT_V6}/64",
            "dev",
            VETH_CLIENT,
            "nodad",
        )
        _ip("netns", "exec", CLIENT_NS, "ip", "-6", "route", "add", "default", "via", HOST_V6)


def machine_addresses(name: str):
    machines = json.loads(lib.roddare("machine", "ls", "--json").stdout)
    for machine in machines:
        if machine.get("name") == name:
            return machine.get("lan_ipv4") or "", machine.get("lan_ipv6") or ""
    return "", ""


def udp_exchange(family: int, dest: str, payload: str):
    result = subprocess.run(
        [
            "ip",
            "netns",
            "exec",
            CLIENT_NS,
            sys.executable,
            "-c",
            CLIENT_CODE,
            str(family),
            dest,
            str(UDP_PORT),
            payload,
        ],
        capture_output=True,
        text=True,
        timeout=10,
    )
    if result.returncode != 0:
        return None
    try:
        return json.loads(result.stdout.strip().splitlines()[-1])
    except (IndexError, ValueError):
        return None


def wait_for_echo(family: int, dest: str, payload: str, description: str):
    reply = None

    def check() -> bool:
        nonlocal reply
        try:
            reply = udp_exchange(family, dest, payload)
        except (OSError, subprocess.TimeoutExpired):
            reply = None
        return reply is not None and reply.get("data") == payload

    lib.retry(30, description, check)
    return reply


def check_reply(reply, dest: str, payload: str, family: str) -> None:
    if reply["data"] != payload:
        lib.fail(f"{family} UDP echo returned {reply['data']!r}")
    if ipaddress.ip_address(reply["host"]) != ipaddress.ip_address(dest):
        lib.fail(
            f"{family} UDP reply came from {reply['host']}, not the Machine's address {dest}"
        )
    if reply["port"] != UDP_PORT:
        lib.fail(f"{family} UDP reply came from port {reply['port']}, not {UDP_PORT}")


def main() -> None:
    print("=== a UDP Machine port answers from outside the Machine ===")
    lib.start_init()
    lib.retry(
        15,
        "m1 visible in machine ls",
        lambda: "m1" in lib.roddare("machine", "ls").stdout,
    )
    lib.roddare(
        "service",
        "run",
        "udpecho",
        "--image",
        "python:3-alpine",
        "--port",
        f"{UDP_PORT}/udp",
        "--",
        "python3",
        "-u",
        "-c",
        SERVER_CODE,
        str(UDP_PORT),
    )
    lib.wait_service_state("udpecho", "running", 120)
    machine = lib.service_field("udpecho", "MACHINE")
    if not machine:
        lib.fail("udpecho was not assigned to a Machine")
    lan_ipv4, lan_ipv6 = machine_addresses(machine)
    if not lan_ipv4:
        lib.fail(f"Machine {machine} reported no IPv4 LAN address")

    setup_client_netns(bool(lan_ipv6))
    try:
        reply = wait_for_echo(4, lan_ipv4, "ping4", "IPv4 UDP Machine port answers")
        check_reply(reply, lan_ipv4, "ping4", "IPv4")
        print("PASS: a client outside the Machine reaches its UDP Machine port over IPv4")

        if lan_ipv6:
            reply = wait_for_echo(6, lan_ipv6, "ping6", "IPv6 UDP Machine port answers")
            check_reply(reply, lan_ipv6, "ping6", "IPv6")
            print("PASS: a client outside the Machine reaches its UDP Machine port over IPv6")
        else:
            print("SKIP: Machine has no IPv6 LAN address")
    finally:
        cleanup_client_netns()


if __name__ == "__main__":
    main()
