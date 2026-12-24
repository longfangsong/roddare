#!/usr/bin/env python3
"""Scenario: an Instance is asked to stop, with the signal its image names, and gets
the time to do so before it is killed."""

import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib

# nginx's image names SIGQUIT.
SAVES = """trap 'sleep 2; echo "$VERSION QUIT" >> /data/said; exit' QUIT
trap 'echo TERM >> /data/said; exit' TERM
echo up; while :; do sleep 0.1; done"""
IGNORES = "trap '' QUIT TERM; echo up; while :; do sleep 0.1; done"


def run(name: str, script: str, *options: str) -> None:
    lib.roddare(
        "service", "run", name, "--image", "nginx:alpine", "--on", "m1", *options, "--", "sh", "-c", script
    )


def wait_up(name: str) -> None:
    """The script has set its traps."""
    lib.retry(60, f"{name} is up", lambda: "up" in lib.roddare("service", "logs", name).stdout)


def main() -> None:
    print("=== an Instance gets the time to stop by itself ===")
    lib.boot_two_machines()
    lib.roddare("volume", "create", "data", "--on", "m1")
    file = lib.volume_dir("m1", "data") / "said"

    def check_said(want: str) -> None:
        said = file.read_text() if file.exists() else ""
        if said != want:
            lib.fail(f"the Instances said {said!r} when stopped, not {want!r}")

    options = ["--volume", "data:/data"]

    run("saves", SAVES, *options, "--env", "VERSION=1")
    wait_up("saves")
    old = lib.running_instance("saves")
    run("saves", SAVES, *options, "--env", "VERSION=2")
    lib.retry(30, "saves is replaced", lambda: lib.instance("saves") not in (None, old))
    check_said("1 QUIT\n")
    print("PASS: a replaced Instance finishes, asked with its image's signal")

    for name in ("ignores1", "ignores2"):
        run(name, IGNORES)
        wait_up(name)
    wait_up("saves")
    started = time.monotonic()
    for name in ("saves", "ignores1", "ignores2"):
        lib.roddare("service", "rm", name)
    lib.retry(30, "saves is removed", lambda: not lib.instance_exists("saves"))
    check_said("1 QUIT\n2 QUIT\n")
    print("PASS: so does a removed one")
    for name in ("ignores1", "ignores2"):
        lib.retry(40, f"{name} is removed", lambda: not lib.instance_exists(name))
    print(f"PASS: one that does not stop is killed (all gone after {time.monotonic() - started:.0f}s)")


if __name__ == "__main__":
    main()
