#!/usr/bin/env python3
"""Scenario: from outside the cluster nothing answers without a valid Access key, and
revoking one shuts out who holds it, not the cluster (ADR 0008)."""

import json
import os
import sys
import urllib.error
import urllib.request
from pathlib import Path
from typing import Optional

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import lan
import services

# What an outsider could learn, change or become part of.
REQUESTS = [
    ("GET", "services", None),
    ("GET", "services/caller/logs", None),
    ("GET", "secrets", None),
    ("GET", "desired-state", None),
    ("POST", "services/caller/exec", {"command": ["id"]}),
    ("DELETE", "services/caller", None),
    ("POST", "keys", {"name": "stolen"}),
    ("DELETE", "keys/default", None),
    ("POST", "join", {"name": "intruder", "labels": {}, "lan_ipv4": lan.HOST}),
    ("POST", "machines/m1/heartbeat", {"labels": {}, "instances": [], "lan_ipv4": lan.HOST}),
]


def status(method: str, path: str, body: Optional[dict], key: str) -> int:
    """What this host, which is on the LAN but not a Machine, is answered."""
    request = urllib.request.Request(f"{cluster.COORD}/api/v1/{path}", method=method)
    if body is not None:
        request.data = json.dumps(body).encode()
        request.add_header("Content-Type", "application/json")
    if key:
        request.add_header("Authorization", f"Bearer {key}")
    try:
        with urllib.request.urlopen(request, timeout=10) as reply:
            return reply.status
    except urllib.error.HTTPError as error:
        return error.code


def check_refused(key: str, whose: str) -> None:
    for method, path, body in REQUESTS:
        answer = status(method, path, body, key)
        if answer != 401:
            harness.fail(f"{method} {path} with {whose} returned {answer}, not 401")


def main() -> None:
    print("=== the Coordinator asks everyone outside the cluster for an Access key ===")
    lan.boot(images=["nginx:alpine"])
    services.run("caller", on="m2")
    services.wait_running("caller")
    default = os.environ["RODDARE_ACCESS_KEY"]
    if status("GET", "services", None, default) != 200:
        harness.fail("the default key is refused, so the checks below prove nothing")

    check_refused("", "no key")
    # As long as a real one, and all but the last digit of one.
    check_refused("0" * len(default), "a key nobody made")
    check_refused(default[:-1], "a part of a key")
    print("PASS: without a valid key every request is refused")

    url = "http://coordinator:7777/api/v1/services"
    harness.retry(20, "a Service asks the Coordinator without a key", lambda: services.reaches("caller", url))
    print("PASS: a Service inside the cluster needs none")

    created = cluster.roddare("key", "create", "laptop").stdout
    laptop = next((word for word in created.split() if len(word) == len(default)), "")
    if status("GET", "services", None, laptop) != 200:
        harness.fail(f"the new key does not work: {created!r}")
    listed = cluster.roddare("key", "ls", "--json").stdout
    if {view["name"] for view in json.loads(listed)} != {"default", "laptop"}:
        harness.fail(f"key ls lists {listed}")
    for key in (default, laptop):
        if key in listed or key in cluster.STATE.read_text():
            harness.fail("a key can be read back after it was created")
    print("PASS: a new key works, and is shown only once")

    os.environ["RODDARE_ACCESS_KEY"] = laptop
    cluster.roddare("key", "revoke", "default")
    check_refused(default, "a revoked key")
    # Both Machines joined with it, or are the Coordinator's own.
    for name in ("m1", "m2"):
        services.run(f"later-{name}", on=name)
        services.wait_running(f"later-{name}")
    print("PASS: a revoked key is refused at once, and the Machines work on")

    cluster.stop_init()
    cluster.start_init()
    # start_init takes the key it finds in the log, the revoked one.
    os.environ["RODDARE_ACCESS_KEY"] = laptop
    harness.retry(20, "the other key still works", lambda: status("GET", "services", None, laptop) == 200)
    check_refused(default, "a revoked key after a restart")
    print("PASS: a restarted Coordinator knows which keys are valid")
    # m2 joined with the revoked one, and nobody gave it another.
    services.wait_running("later-m1", "later-m2", timeout_secs=30)
    services.run("last", on="m2")
    services.wait_running("last")
    print("PASS: and its Machines, whichever key they joined with")


if __name__ == "__main__":
    main()
