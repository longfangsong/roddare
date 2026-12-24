#!/usr/bin/env python3
"""Scenario: a restarted Instance keeps what it wrote to its own filesystem, but not
when `latest` names another image by then."""

import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib

# Nothing listens there, so the Keeper uses what its image store has.
IMAGE = "localhost:1/moved:latest"
SCRIPT = """echo "$(cat /etc/release-name) after $(cat /etc/before)" >> /data/starts
cat /etc/release-name > /etc/before
while :; do sleep 1; done"""


def publish(store: Path, name: str) -> None:
    """Put an image in the store that says which one it is, as the newest IMAGE."""
    base = next(m.parent for m in store.glob("*/roddare.reference") if "nginx" in m.read_text())
    image = store / f"sha256-{name}"
    subprocess.run(["cp", "-a", base, image], check=True)
    (image / "rootfs/etc/release-name").write_text(name)
    (image / "rootfs/etc/before").write_text("nothing")
    (image / "roddare.reference").write_text(IMAGE)


def main() -> None:
    print("=== a restart keeps the writable layer only on the same image ===")
    lib.boot_two_machines()
    lib.roddare("volume", "create", "data", "--on", "m1")
    lib.roddare("service", "run", "base", "--image", "nginx:alpine", "--on", "m1")
    lib.wait_service_state("base", "running", 60)
    store = lib.state_dir("m1") / "images"
    file = lib.volume_dir("m1", "data") / "starts"

    def check_start(want: str) -> None:
        count = check_start.count = getattr(check_start, "count", 0) + 1
        starts = lambda: file.read_text().splitlines() if file.exists() else []
        lib.retry(40, f"start {count} of web", lambda: len(starts()) >= count)
        if starts()[count - 1] != want:
            lib.fail(f"start {count} was {starts()[count - 1]!r}, not {want!r}")

    publish(store, "one")
    lib.roddare(
        "service", "run", "web", "--image", IMAGE, "--on", "m1",
        "--volume", "data:/data", "--", "sh", "-c", SCRIPT,
    )
    check_start("one after nothing")
    lib.running_instance("web")
    lib.runc("kill", "web", "KILL")
    check_start("one after one")
    print("PASS: the same image keeps the writable layer")

    publish(store, "two")
    lib.runc("kill", "web", "KILL")
    check_start("two after nothing")
    print("PASS: another image starts without the old one's layer")
    lib.runc("kill", "web", "KILL")
    check_start("two after two")
    print("PASS: and keeps its own from then on")


if __name__ == "__main__":
    main()
