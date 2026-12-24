#!/usr/bin/env python3
"""Scenario: a Declared File is written read-only into the Instance, changes
with the declaration, and disappears when it is removed (PRD 0006)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import localhost
import services


def main() -> None:
    print("=== a Declared File lives read-only in the Instance ===")
    cluster.boot_two_machines()

    local = harness.WORK / "config.yaml"
    local.write_text("listen: 8080\n")
    services.run(
        "web", "--file", f"/etc/app/config.yaml={local}",
        image="alpine",
        sh="grep -q 'listen: 8080' /etc/app/config.yaml"
        # The complaint is dropped: busybox mixes it into the line below.
        " && ! (echo x >> /etc/app/config.yaml) 2>/dev/null"
        " && echo as declared && sleep 3600",
    )
    services.wait_output("web", "as declared", 90)
    # `service show` lists the declared paths; `service ls` has no FILES column.
    harness.retry(
        30,
        "web shows its Declared File",
        lambda: "/etc/app/config.yaml"
        in cluster.roddare("service", "show", "web").stdout,
    )
    print("PASS: content present at the path, read-only, before the program starts")

    # The user a container runs as reads the file; other users of the Machine, who
    # may have the same id, reach neither it nor the Secrets roddare keeps.
    services.run(
        "unprivileged", "--user", "1000", "--file", f"/etc/app/config.yaml={local}",
        image="alpine",
        on="m1",
        sh="cat /etc/app/config.yaml && sleep 3600",
    )
    services.wait_output("unprivileged", "listen: 8080", 90)
    # Reported once the Keeper has written down all it keeps of an Instance.
    services.wait_running("unprivileged")
    # The scenario's own directory must not be what keeps them out.
    harness.WORK.chmod(0o755)
    local.chmod(0o644)
    if not localhost.can_read(1000, local):
        harness.fail(f"other users cannot even read {local}, so the check below proves nothing")
    instance = cluster.state_dir("m1") / "instances" / "unprivileged"
    for path in (
        instance / "files" / "0",
        instance / "spec.json",
        cluster.state_dir("m1") / "assignment.json",
        cluster.STATE,
    ):
        if not path.is_file():
            harness.fail(f"{path} does not exist")
        if localhost.can_read(1000, path):
            harness.fail(f"other users of the Machine can read {path}")
    print("PASS: a non-root Instance reads its file, other users of the Machine do not")

    # Changing the content restarts the Instance with the new content.
    local.write_text("listen: 9090\n")
    services.run(
        "web", "--file", f"/etc/app/config.yaml={local}",
        image="alpine",
        sh="grep -q 'listen: 9090' /etc/app/config.yaml && echo changed && sleep 3600",
    )
    services.wait_output("web", "changed", 90)
    print("PASS: editing the content restarted the Instance with it")

    # Removing it from the declaration restarts the Instance without it.
    services.run(
        "web",
        image="alpine",
        sh="[ ! -e /etc/app/config.yaml ] && echo gone && sleep 3600",
    )
    services.wait_output("web", "gone", 90)
    print("PASS: removing the declaration removed the file")

    # A Declared File and a Volume may not claim overlapping paths.
    cluster.roddare("volume", "create", "data", "--on", "m1")
    clash = services.run(
        "clash", "--volume", "data:/config", "--file", f"/config/app.yaml={local}",
        image="alpine",
        check=False,
    )
    if clash.returncode == 0:
        harness.fail("a Declared File inside a Volume's path was accepted")
    print("PASS: a path shared with a Volume is rejected at submission")

    cluster.roddare("service", "rm", "web")
    cluster.roddare("volume", "rm", "data")


if __name__ == "__main__":
    main()
