#!/usr/bin/env python3
"""Scenario: removing a Service leaves nothing of it on its Machine but the data in its
Volume, and other Services alone."""

import json
import subprocess
import sys
from pathlib import Path
from typing import Dict, List

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import localhost
import services


def traces() -> Dict[str, bool]:
    """What a running Service web has on m1 besides its container, and whether it is there."""
    state = cluster.state_dir("m1")
    rules = ["nft", "list", "table", "inet", "roddare"]
    return {
        "its files": (state / "instances" / "web").exists(),
        "its logs": (state / "logs" / "web").exists(),
        "its bundle": (cluster.BUNDLES / "web").exists(),
        "its mount": f"{cluster.BUNDLES}/web/" in Path("/proc/self/mountinfo").read_text(),
        "its network namespace": Path("/run/netns/roddare-web").exists(),
        # The other one is caller's.
        "its network interface": len(bridge_ports()) > 1,
        "its address": "web" in json.loads((state / "network-allocations.json").read_text()),
        "its Machine port": "roddare-web-" in output(rules),
    }


def check_traces(want: bool) -> bool:
    wrong = [what for what, there in traces().items() if there != want]
    if wrong:
        raise RuntimeError(f"{'missing' if want else 'still there'}: {', '.join(wrong)}")
    return True


def output(command: List[str]) -> str:
    return subprocess.run(command, capture_output=True, text=True, check=True).stdout


def bridge_ports() -> List[str]:
    """The interfaces of the Instances on this host."""
    return output(["ip", "-o", "link", "show", "master", "roddare0"]).splitlines()


def main() -> None:
    print("=== a removed Service leaves nothing but its Volume ===")
    cluster.boot_two_machines()
    cluster.roddare("volume", "create", "data", "--on", "m1")
    services.run("caller", on="m1")
    services.run("web", "--port", "80", "--volume", "data:/data", on="m1")
    services.wait_running("caller", "web")
    services.exec_in("web", "sh", "-c", "echo kept > /data/marker")
    page = f"http://{cluster.lan_ipv4('m1')}/"
    harness.retry(20, "the Machine port answers", lambda: b"nginx" in localhost.fetch(page))
    harness.retry(20, "caller resolves web", lambda: services.resolve_in("caller", "web"))
    harness.retry(20, "web has all that a Service has", lambda: check_traces(True))
    caller = services.running_instance("caller")

    cluster.roddare("service", "rm", "web")
    harness.retry(30, "the container is removed", lambda: not services.instance_exists("web"))
    # The Machine port goes one pass later than the rest.
    harness.retry(20, "nothing of web is left on m1", lambda: check_traces(False))
    harness.retry(20, "web no longer resolves", lambda: not services.resolve_in("caller", "web"))
    if services.line("web"):
        harness.fail(f"web is still listed: {services.line('web')}")
    print("PASS: its container, files, network, Machine port and name are gone")

    if (cluster.volume_dir("m1", "data") / "marker").read_text() != "kept\n":
        harness.fail("the data in the Volume did not survive")
    if services.running_instance("caller") != caller:
        harness.fail("the other Service on the Machine was restarted")
    print("PASS: its Volume and the other Service are untouched")


if __name__ == "__main__":
    main()
