#!/usr/bin/env python3
"""Scenario: a Secret reaches the Services that refer to it and no one else, and they
follow it when it changes (ADR 0010)."""

import hashlib
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import localhost
import services

FIRST, SECOND = "first-hunter2 with spaces", "second-hunter2"
# Prints what it was given in a form that does not give it away in the logs.
SCRIPT = 'printf %s "$PASSWORD" | sha256sum | cut -d" " -f1; sleep 3600'


def digest(value: str) -> str:
    return hashlib.sha256(value.encode()).hexdigest()


def check_not_told(value: str) -> None:
    """Nothing the command line or the logs say has the value in it."""
    for args in (
        ["secret", "ls"],
        ["secret", "ls", "--json"],
        ["secret", "show", "password"],
        ["secret", "show", "password", "--json"],
        ["service", "ls", "--json"],
        ["service", "show", "web"],
        ["service", "show", "web", "--json"],
        ["export"],
    ):
        out = cluster.roddare(*args)
        if value in out.stdout + out.stderr:
            harness.fail(f"`{' '.join(args)}` tells the value of the Secret")
        if "password" not in out.stdout:
            harness.fail(f"`{' '.join(args)}` does not name the Secret: {out.stdout}")
    for log in harness.WORK.glob("*.log"):
        if value in log.read_text(errors="replace"):
            harness.fail(f"{log.name} has the value of the Secret in it")


def check_kept_from_others(value: str) -> None:
    """Other users of the Machine can read none of the files that hold the value."""
    # The scenario's own directory must not be what keeps them out.
    harness.WORK.chmod(0o755)
    holding = [
        path
        for top in (cluster.MACHINES, cluster.BUNDLES, cluster.STATE)
        for path in ([top] if top.is_file() else top.rglob("*"))
        # The images are large, and older than the Secret.
        if "images" not in path.parts
        and "rootfs" not in path.parts
        and path.is_file()
        and value.encode() in path.read_bytes()
    ]
    if cluster.STATE not in holding or len(holding) < 2:
        harness.fail(f"the Secret is only in {holding}, so the check below proves little")
    for path in holding:
        if localhost.can_read(1000, path):
            harness.fail(f"other users of the Machine can read the Secret in {path}")


def main() -> None:
    print("=== a Secret reaches the Services that refer to it, and no one else ===")
    cluster.boot_two_machines()
    services.run("bystander", on="m1")
    services.run("web", "--env-secret", "PASSWORD=password", on="m1", sh=SCRIPT)
    services.wait_state("web", "no Secret named 'password'", 20)
    print("PASS: a Service waits for a Secret that is not there, and says so")

    cluster.roddare("secret", "set", "password", FIRST)
    services.wait_output("web", digest(FIRST))
    services.wait_running("web", "bystander")
    print("PASS: once it is set the Service starts with it")

    check_not_told(FIRST)
    check_kept_from_others(FIRST)
    print("PASS: neither the command line, an export, the logs nor a readable file tell it")

    bystander = services.running_instance("bystander")
    cluster.roddare("secret", "set", "password", SECOND)
    services.wait_output("web", digest(SECOND))
    services.wait_running("web")
    check_not_told(SECOND)
    if services.running_instance("bystander") != bystander:
        harness.fail("a Service that does not refer to the Secret was restarted")
    print("PASS: a new value restarts the Services that refer to it, and only those")

    cluster.roddare("secret", "rm", "password")
    services.wait_state("web", "no Secret named 'password'", 20)
    harness.retry(30, "web is stopped", lambda: not services.instance_exists("web"))
    print("PASS: without it they stop and wait again")


if __name__ == "__main__":
    main()
