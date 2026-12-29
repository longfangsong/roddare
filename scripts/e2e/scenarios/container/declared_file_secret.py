#!/usr/bin/env python3
"""Scenario: a Declared File can take its content from a Secret, follows it when
it changes, and is readable only by the Instance's user."""

import hashlib
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import services

FIRST, SECOND = "first-cert-value", "second-cert-value"
SCRIPT = 'sha256sum /certs/hy.pem | cut -d" " -f1; sleep 3600'


def digest(value: str) -> str:
    return hashlib.sha256(value.encode()).hexdigest()


def main() -> None:
    print("=== a Declared File takes its content from a Secret ===")
    cluster.boot_two_machines()

    services.run(
        "hysteria",
        "--file-secret", "/certs/hy.pem=hy-cert",
        image="alpine",
        on="m1",
        sh=SCRIPT,
    )
    services.wait_state("hysteria", "no Secret named 'hy-cert'", 20)
    print("PASS: a Service waits for a missing file Secret and says so")

    cluster.roddare("secret", "set", "hy-cert", FIRST)
    services.wait_output("hysteria", digest(FIRST))
    services.wait_running("hysteria")
    print("PASS: creating the Secret starts the Service with its content")

    for args in (
        ["secret", "ls"],
        ["secret", "show", "hy-cert"],
        ["service", "show", "hysteria"],
        ["service", "show", "hysteria", "--json"],
        ["export"],
    ):
        out = cluster.roddare(*args)
        if FIRST in out.stdout + out.stderr:
            harness.fail(f"`{' '.join(args)}` tells the value of the file Secret")
        if "hy-cert" not in out.stdout:
            harness.fail(f"`{' '.join(args)}` does not name the file Secret: {out.stdout}")
    if "hysteria" not in cluster.roddare("secret", "show", "hy-cert").stdout:
        harness.fail("the file Secret does not list the Service that references it")
    print("PASS: show, the API and export show the reference, never the value")

    services.run(
        "private",
        "--file-secret", "/certs/hy.pem=hy-cert",
        "--user", "1000",
        image="alpine",
        on="m1",
        sh="cat /certs/hy.pem && sleep 3600",
    )
    services.wait_output("private", FIRST, 90)
    services.wait_running("private")
    source = cluster.state_dir("m1") / "instances" / "private" / "files" / "0"
    if not source.is_file():
        harness.fail(f"{source} does not exist")
    info = source.stat()
    if info.st_uid != 1000 or info.st_mode & 0o777 != 0o600:
        harness.fail(
            f"a file Secret is {info.st_mode & 0o777:o} owned by {info.st_uid}, "
            "not 600 owned by the Instance's user"
        )
    print("PASS: a non-root Instance reads its file Secret, private to its user")

    before = services.running_instance("hysteria")
    cluster.roddare("secret", "set", "hy-cert", SECOND)
    services.wait_output("hysteria", digest(SECOND))
    services.wait_running("hysteria")
    if services.running_instance("hysteria") == before:
        harness.fail("replacing the file Secret did not restart the Service")
    print("PASS: replacing the Secret restarts the Service with the new content")

    before = services.running_instance("hysteria")
    cluster.roddare("secret", "set", "hy-cert", SECOND)
    # Give reconciliation a heartbeat to (wrongly) replace the Instance.
    time.sleep(5)
    if services.running_instance("hysteria") != before:
        harness.fail("writing the same file Secret value restarted the Service")
    print("PASS: writing the same value does not restart the Service")

    cluster.roddare("secret", "rm", "hy-cert")
    services.wait_state("hysteria", "no Secret named 'hy-cert'", 20)
    harness.retry(30, "hysteria is stopped", lambda: not services.instance_exists("hysteria"))
    print("PASS: removing the Secret stops the Service and it waits again")

    cluster.roddare("service", "rm", "hysteria")
    cluster.roddare("service", "rm", "private")


if __name__ == "__main__":
    main()
