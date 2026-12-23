#!/usr/bin/env python3
"""Scenario: a Volume's data outlives the Service that wrote it
(step 9 of the original)."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib


def main() -> None:
    print("=== a Volume's data outlives the Service that wrote it ===")
    lib.boot_two_machines()
    lib.roddare("volume", "create", "data", "--on", "m1")
    lib.roddare(
        "service",
        "run",
        "writer",
        "--image",
        "alpine",
        "--volume",
        "data:/data",
        "--",
        "sh",
        "-c",
        "echo kept > /data/marker; sleep 3600",
    )
    lib.wait_service_state("writer", "running", 90)
    lib.retry(
        30,
        "writer placed on m1 (its Volume's Machine)",
        lambda: lib.service_field("writer", "MACHINE") == "m1",
    )
    print("PASS: writer pinned to m1 by its Volume")

    # Removing the Service must not touch the Volume (story 40).
    lib.roddare("service", "rm", "writer")
    lib.roddare(
        "service",
        "run",
        "reader",
        "--image",
        "alpine",
        "--volume",
        "data:/data",
        "--",
        "sh",
        "-c",
        "grep -q kept /data/marker && sleep 3600",
    )
    lib.wait_service_state("reader", "running", 90)
    print("PASS: data written before service rm was there for the next Service")

    # A Volume in use cannot be deleted: data loss is always deliberate (story 43).
    if lib.roddare("volume", "rm", "data", check=False).returncode == 0:
        lib.fail("volume rm succeeded while reader still mounts it")
    lib.roddare("service", "rm", "reader")
    lib.retry(
        30,
        "reader removed",
        lambda: not lib.service_line("reader"),
    )
    data = lib.volume_dir("m1", "data")
    if not (data / "marker").exists():
        lib.fail(f"no data at {data} before volume rm")

    # A file cannot move a Volume: its old Machine would lose the data.
    moved = lib.WORK / "moved.yml"
    moved.write_text("kind: volume\nname: data\nmachine: m2\n")
    if lib.roddare("apply", "-f", str(moved), check=False).returncode == 0:
        lib.fail("apply moved a Volume to another Machine")
    print("PASS: a declaration file cannot move a Volume")

    # A directory no Volume accounts for is somebody's data.
    unknown = lib.volume_dir("m1", "unknown")
    unknown.mkdir()
    lib.roddare("volume", "rm", "data")
    lib.retry(30, "the removed Volume's data is deleted", lambda: not data.exists())
    if not unknown.exists():
        lib.fail("the Keeper deleted a directory nobody asked it to delete")
    print("PASS: volume rm deleted that Volume's data and nothing else")

    # The name is free once the Keeper has confirmed, and a new Volume is empty.
    listed = lambda: "data" in lib.roddare("volume", "ls").stdout.split()
    lib.retry(30, "the deleted Volume is no longer listed", lambda: not listed())
    lib.roddare("volume", "create", "data", "--on", "m1")
    lib.retry(30, "the new Volume has a directory", data.exists)
    if any(data.iterdir()):
        lib.fail("a new Volume started with data")
    print("PASS: the name of a deleted Volume can be used again, for an empty one")
    print("PASS: volume rm refused while in use, allowed once free")


if __name__ == "__main__":
    main()
