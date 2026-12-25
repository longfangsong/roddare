#!/usr/bin/env python3
"""Scenario: an Instance that cannot be stopped is neither forgotten nor taken for
the one that should replace it."""

import os
import shutil
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import services


def main() -> None:
    print("=== an Instance that cannot be stopped is not lost track of ===")
    # A runc that can neither signal nor delete while the flag file exists, as if the
    # process does not die. Only the Keepers get it.
    stuck = harness.WORK / "stuck"
    wrapper = harness.WORK / "bin" / "runc"
    wrapper.parent.mkdir()
    wrapper.write_text(
        "#!/bin/sh\n"
        f'case " $* " in *" kill "*|*" delete "*) [ ! -e {stuck} ] || '
        '{ echo "container init still running" >&2; exit 1; };; esac\n'
        f'exec {shutil.which("runc")} "$@"\n'
    )
    wrapper.chmod(0o755)
    path = os.environ["PATH"]
    os.environ["PATH"] = f"{wrapper.parent}:{path}"
    cluster.start_init()
    os.environ["PATH"] = path

    services.run("web")
    services.wait_running("web")
    old = services.running_instance("web")
    record = cluster.state_dir("m1") / "instances" / "web"
    log = harness.WORK / "m1.log"

    def refusals() -> int:
        return log.read_text().count("cannot reconcile 'web'")

    stuck.touch()
    services.run("web", image="httpd:alpine")
    harness.retry(30, "the Keeper tried twice to replace web", lambda: refusals() >= 2)
    if services.instance("web") != old:
        harness.fail("the stuck Instance is not the one that is running")
    if "nginx" not in (record / "spec.json").read_text():
        harness.fail("the old Instance is recorded as the new one")
    print("PASS: the old Instance is not taken for the new one")

    stuck.unlink()
    harness.retry(60, "web replaced", lambda: services.instance("web") not in (None, old))
    cluster.runc("exec", "web", "sh", "-c", "command -v httpd")
    print("PASS: it is replaced once it can be stopped")

    stuck.touch()
    before = refusals()
    cluster.roddare("service", "rm", "web")
    harness.retry(30, "the Keeper tried twice to remove web", lambda: refusals() >= before + 2)
    if not record.exists():
        harness.fail("the Keeper forgot an Instance that is still running")
    stuck.unlink()
    harness.retry(30, "web removed", lambda: not services.instance_exists("web"))
    print("PASS: a removed Service's Instance is not forgotten while it runs")


if __name__ == "__main__":
    main()
