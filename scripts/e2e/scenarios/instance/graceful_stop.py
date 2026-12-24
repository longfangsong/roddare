#!/usr/bin/env python3
"""Scenario: an Instance is asked to stop, with the signal its image names, and gets
the time to do so before it is killed."""

import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import lib

# nginx's image names SIGQUIT. Both say `up` once they have set their traps.
SAVES = """trap 'sleep 2; echo "$VERSION QUIT" >> /data/said; exit' QUIT
trap 'echo TERM >> /data/said; exit' TERM
echo up; while :; do sleep 0.1; done"""
IGNORES = "trap '' QUIT TERM; echo up; while :; do sleep 0.1; done"


def main() -> None:
    print("=== an Instance gets the time to stop by itself ===")
    lib.boot_two_machines()
    lib.roddare("volume", "create", "data", "--on", "m1")
    file = lib.volume_dir("m1", "data") / "said"

    def check_said(want: str) -> None:
        said = file.read_text() if file.exists() else ""
        if said != want:
            lib.fail(f"the Instances said {said!r} when stopped, not {want!r}")

    volume = ["--volume", "data:/data"]

    lib.run_service("saves", *volume, "--env", "VERSION=1", on="m1", sh=SAVES)
    lib.wait_output("saves", "up")
    old = lib.running_instance("saves")
    lib.run_service("saves", *volume, "--env", "VERSION=2", on="m1", sh=SAVES)
    lib.retry(30, "saves is replaced", lambda: lib.instance("saves") not in (None, old))
    check_said("1 QUIT\n")
    print("PASS: a replaced Instance finishes, asked with its image's signal")

    for name in ("ignores1", "ignores2"):
        lib.run_service(name, on="m1", sh=IGNORES)
        lib.wait_output(name, "up")
    lib.wait_output("saves", "up")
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
