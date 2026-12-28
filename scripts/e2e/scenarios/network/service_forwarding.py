#!/usr/bin/env python3
"""Scenario: a Service hands its Machine ports to another Service through the
Coordinator, and the kernel carries them straight to the target's Instance —
including across Machines, for a client outside the cluster."""

import socket
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import lan
import services

TCP_PORT, UDP_PORT = 15432, 15354

ECHO = """
import socket, threading

def tcp():
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("0.0.0.0", 19001))
    s.listen()
    while True:
        c, _ = s.accept()
        try:
            while True:
                data = c.recv(4096)
                if not data:
                    break
                c.sendall(data)
        finally:
            c.close()

def udp():
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("0.0.0.0", 19001))
    while True:
        data, peer = s.recvfrom(65535)
        s.sendto(data, peer)

threading.Thread(target=tcp, daemon=True).start()
udp()
"""

GATEWAY = """
import json, time, urllib.request

plan = {"forwards": [
    {"port": 15432, "protocol": "tcp", "to_service": "echo", "to_port": 19001},
    {"port": 15354, "protocol": "udp", "to_service": "echo", "to_port": 19001},
]}
while True:
    try:
        req = urllib.request.Request(
            "http://coordinator:7777/api/v1/forwarding",
            data=json.dumps(plan).encode(),
            method="PUT",
            headers={"Content-Type": "application/json"},
        )
        urllib.request.urlopen(req, timeout=5).read()
        break
    except Exception:
        time.sleep(1)
time.sleep(3600)
"""


def tcp_echo(address: str, payload: bytes) -> bytes:
    with socket.create_connection((address, TCP_PORT), timeout=2) as sock:
        sock.sendall(payload)
        sock.shutdown(socket.SHUT_WR)
        answer = b""
        while True:
            data = sock.recv(4096)
            if not data:
                return answer
            answer += data


def udp_echo(address: str, payload: bytes) -> bytes:
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.settimeout(2)
        sock.sendto(payload, (address, UDP_PORT))
        return sock.recvfrom(65535)[0]


def main() -> None:
    print("=== a Service's Machine ports go straight to another Service ===")
    lan.boot(images=["python:3-alpine"])
    services.run(
        "echo",
        "--on",
        "m2",
        image="python:3-alpine",
        command=["python3", "-u", "-c", ECHO],
    )
    services.run(
        "gateway",
        "--on",
        "m1",
        "--port",
        str(TCP_PORT),
        "--port",
        f"{UDP_PORT}/udp",
        image="python:3-alpine",
        command=["python3", "-u", "-c", GATEWAY],
    )
    services.wait_running("echo", "gateway", timeout_secs=120)

    m1 = lan.IPV4["m1"]
    harness.retry(
        40,
        "TCP reaches the other Machine's Service through the forwarded port",
        lambda: tcp_echo(m1, b"ping") == b"ping",
    )
    print("PASS: a forwarded TCP Machine port goes straight to the target across Machines")
    harness.retry(
        20,
        "UDP reaches the other Machine's Service through the forwarded port",
        lambda: udp_echo(m1, b"pong") == b"pong",
    )
    print("PASS: a forwarded UDP Machine port goes straight to the target across Machines")

    # The gateway's own Instance has no listener on the port; with the plan
    # withdrawn the kernel rules go back to pointing at it, and the port is
    # refused.
    withdraw = (
        "import urllib.request; "
        "urllib.request.urlopen(urllib.request.Request("
        "'http://coordinator:7777/api/v1/forwarding', method='DELETE'), "
        "timeout=5).read()"
    )
    services.exec_in("gateway", "python3", "-c", withdraw)
    harness.retry(
        20,
        "withdrawing the plan takes the forwarded port away",
        lambda: _refused(m1),
    )
    print("PASS: withdrawing the plan removes the kernel forwarding")


def _refused(address: str) -> bool:
    try:
        tcp_echo(address, b"ping")
        return False
    except OSError:
        return True


if __name__ == "__main__":
    main()
