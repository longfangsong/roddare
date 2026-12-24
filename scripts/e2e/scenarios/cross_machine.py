#!/usr/bin/env python3
"""Scenario: Services on two Machines that only a LAN connects reach each other by
name, as themselves, and find each other again after the LAN was cut."""

import http.server
import sys
import threading
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lan
import lib

CLIENTS = []


class Outside(http.server.BaseHTTPRequestHandler):
    """A server on the LAN that is not part of the cluster."""

    def do_GET(self) -> None:
        CLIENTS.append(self.client_address[0])
        self.send_response(204)
        self.end_headers()

    def log_message(self, *args) -> None:
        pass


def get(url: str) -> bool:
    """Whether `caller`, on m1, gets an answer."""
    wget = ["exec", "caller", "wget", "-qO", "/dev/null", "-T", "2", url]
    return lib.runc(*wget, machine="m1", check=False).returncode == 0


def addresses(service: str, machine: str) -> dict:
    out = lib.runc("exec", service, "ip", "-o", "addr", "show", "eth0", machine=machine).stdout
    fields = [line.split() for line in out.splitlines()]
    return {f[2]: f[3].split("/")[0] for f in fields if "scope link" not in " ".join(f)}


def main() -> None:
    print("=== Services on two Machines, with only a LAN between them ===")
    lan.boot(images=["nginx:alpine"])
    nginx = ["--image", "nginx:alpine"]
    lib.roddare("service", "run", "caller", *nginx, "--on", "m1")
    lib.roddare("service", "run", "web", *nginx, "--on", "m2", "--port", "80")
    for service in ("caller", "web"):
        lib.wait_service_state(service, "running", 60)
    caller, web = addresses("caller", "m1"), addresses("web", "m2")

    # Count what comes in from the LAN on m2 and still says it is from caller.
    lib.run_on("m2", "nft", "add table inet e2e")
    lib.run_on("m2", "nft", "add chain inet e2e in { type filter hook prerouting priority -300; }")
    for family, protocol in (("inet", "ip"), ("inet6", "ip6")):
        match = f"{protocol} saddr {caller[family]} {protocol} daddr {web[family]}"
        lib.run_on("m2", "nft", f"add rule inet e2e in iifname eth0 {match} tcp dport 80 counter")

    def arrived(protocol: str) -> int:
        for rule in lib.run_on("m2", "nft", "list table inet e2e").stdout.splitlines():
            if f" {protocol} saddr" in rule:
                return int(rule.split("packets ")[1].split()[0])
        return 0

    lib.retry(20, "caller reaches web by name", lambda: get("http://web/"))
    for protocol, host in (("ip", web["inet"]), ("ip6", f"[{web['inet6']}]")):
        before = arrived(protocol)
        lib.retry(20, f"caller reaches web at {host}", lambda: get(f"http://{host}/"))
        if arrived(protocol) == before:
            lib.fail(f"{host} answered, but not to caller's own address over the LAN")
    print("PASS: a Service reaches one on the other Machine, across the LAN and as itself")

    lib.retry(20, "m2's Machine port answers m1", lambda: get(f"http://{lan.IPV4['m2']}/"))
    server = http.server.ThreadingHTTPServer((lan.HOST, 0), Outside)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    if not get(f"http://{lan.HOST}:{server.server_port}/") or CLIENTS != [lan.IPV4["m1"]]:
        lib.fail(f"a server outside the cluster was asked by {CLIENTS}, not by m1")
    print("PASS: beyond the cluster it goes by its Machine's address")

    running = lib.running_instance("web", "m2")
    lan.unplug("m2")
    if get(f"http://{web['inet']}/"):
        lib.fail("web answers though m2's cable is pulled")
    lib.wait_service_state("web", "unknown", 30)
    if lib.instance("web", "m2") != running:
        lib.fail("the Instance did not keep running on the Machine that was cut off")
    lan.plug_back("m2")
    lib.wait_service_state("web", "running", 40)
    lib.retry(20, "caller reaches web again", lambda: get("http://web/"))
    if lib.instance("web", "m2") != running:
        lib.fail("the Instance was replaced when its Machine came back")
    print("PASS: a Machine that was cut off keeps its Instance and is found again")


if __name__ == "__main__":
    main()
