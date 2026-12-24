#!/usr/bin/env python3
"""Scenario: a Machine whose LAN address changes is reached through the new one,
even when the old address begins with it."""

import atexit
import json
import os
import subprocess
import sys
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib

# No Machine of this name runs: only what the Coordinator is told of it matters.
PEER = "elsewhere"


def join_from(address: str) -> None:
    request = urllib.request.Request(
        f"{lib.COORD}/api/v1/join",
        data=json.dumps({"name": PEER, "lan_ipv4": address}).encode(),
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {os.environ['RODDARE_ACCESS_KEY']}",
        },
    )
    urllib.request.urlopen(request, timeout=5).close()


def main() -> None:
    print("=== a peer's new LAN address replaces the old route ===")
    lib.start_init()
    lib.retry(15, "m1 visible in machine ls", lambda: "m1" in lib.roddare("machine", "ls").stdout)
    lib.retry(15, "m1 has a LAN address", lambda: lib.lan_ipv4("m1"))
    own = lib.lan_ipv4("m1")
    network = own.rsplit(".", 1)[0]
    # The longer address begins with the shorter one. Neither may be this host's.
    new, old = next(
        (f"{network}.{n}", f"{network}.{n}1")
        for n in (2, 3, 4)
        if own not in (f"{network}.{n}", f"{network}.{n}1")
    )

    def next_hop() -> str:
        fields = subprocess.run(
            ["ip", "route", "show", "10.2.0.0/24"], capture_output=True, text=True
        ).stdout.split()
        return fields[fields.index("via") + 1] if "via" in fields else ""

    # The route outlives the Keeper, as it should; this host has no use for it.
    atexit.register(
        subprocess.run, ["ip", "route", "del", "10.2.0.0/24"], capture_output=True
    )
    join_from(old)
    lib.retry(20, f"the peer's subnet is routed through {old}", lambda: next_hop() == old)
    join_from(new)
    lib.retry(20, f"the peer's subnet is routed through {new}", lambda: next_hop() == new)
    print("PASS: the route followed the peer to its new address")


if __name__ == "__main__":
    main()
