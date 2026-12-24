#!/usr/bin/env python3
"""Scenario: an Instance that cannot be stopped is neither forgotten nor taken for
the one that should replace it."""

import os
import shutil
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== an Instance that cannot be stopped is not lost track of ===")
    # A runc that can neither signal nor delete while the flag file exists, as if the
    # process does not die. Only the Keepers get it.
    stuck = lib.WORK / "stuck"
    wrapper = lib.WORK / "bin" / "runc"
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
    lib.start_init()
    os.environ["PATH"] = path

    lib.roddare("service", "run", "web", "--image", "nginx:alpine")
    lib.wait_service_state("web", "running", 60)
    old = lib.running_instance("web")
    record = lib.state_dir("m1") / "instances" / "web"
    log = lib.WORK / "m1.log"

    def refusals() -> int:
        return log.read_text().count("cannot reconcile 'web'")

    stuck.touch()
    lib.roddare("service", "run", "web", "--image", "httpd:alpine")
    lib.retry(30, "the Keeper tried twice to replace web", lambda: refusals() >= 2)
    if lib.instance("web") != old:
        lib.fail("the stuck Instance is not the one that is running")
    if "nginx" not in (record / "spec.json").read_text():
        lib.fail("the old Instance is recorded as the new one")
    print("PASS: the old Instance is not taken for the new one")

    stuck.unlink()
    lib.retry(60, "web replaced", lambda: lib.instance("web") not in (None, old))
    lib.runc("exec", "web", "sh", "-c", "command -v httpd")
    print("PASS: it is replaced once it can be stopped")

    stuck.touch()
    before = refusals()
    lib.roddare("service", "rm", "web")
    lib.retry(30, "the Keeper tried twice to remove web", lambda: refusals() >= before + 2)
    if not record.exists():
        lib.fail("the Keeper forgot an Instance that is still running")
    stuck.unlink()
    lib.retry(30, "web removed", lambda: not lib.instance_exists("web"))
    print("PASS: a removed Service's Instance is not forgotten while it runs")


if __name__ == "__main__":
    main()
