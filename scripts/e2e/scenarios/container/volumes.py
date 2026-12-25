#!/usr/bin/env python3
"""Scenario: a Volume's data outlives the Service that wrote it."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import cluster
import harness
import services


def main() -> None:
    print("=== a Volume's data outlives the Service that wrote it ===")
    cluster.boot_two_machines()
    cluster.roddare("volume", "create", "data", "--on", "m1")
    services.run(
        "writer", "--volume", "data:/data",
        image="alpine",
        sh="echo kept > /data/marker && echo written && sleep 3600",
    )
    services.wait_output("writer", "written", 90)
    if services.view("writer")["machine"] != "m1":
        harness.fail("writer is not on m1, its Volume's Machine")
    print("PASS: writer pinned to m1 by its Volume")

    # Removing the Service must not touch the Volume (story 40).
    cluster.roddare("service", "rm", "writer")
    services.run(
        "reader", "--volume", "data:/data",
        image="alpine",
        sh="grep -q kept /data/marker && echo found && sleep 3600",
    )
    services.wait_output("reader", "found", 90)
    print("PASS: data written before service rm was there for the next Service")

    # A Volume in use cannot be deleted: data loss is always deliberate (story 43).
    if cluster.roddare("volume", "rm", "data", check=False).returncode == 0:
        harness.fail("volume rm succeeded while reader still mounts it")
    cluster.roddare("service", "rm", "reader")
    harness.retry(
        30,
        "reader removed",
        lambda: not services.line("reader"),
    )
    data = cluster.volume_dir("m1", "data")
    if not (data / "marker").exists():
        harness.fail(f"no data at {data} before volume rm")

    # A file cannot move a Volume: its old Machine would lose the data.
    moved = harness.WORK / "moved.yml"
    moved.write_text("kind: volume\nname: data\nmachine: m2\n")
    if cluster.roddare("apply", "-f", str(moved), check=False).returncode == 0:
        harness.fail("apply moved a Volume to another Machine")
    print("PASS: a declaration file cannot move a Volume")

    # A directory no Volume accounts for is somebody's data.
    unknown = cluster.volume_dir("m1", "unknown")
    unknown.mkdir()
    cluster.roddare("volume", "rm", "data")
    harness.retry(30, "the removed Volume's data is deleted", lambda: not data.exists())
    if not unknown.exists():
        harness.fail("the Keeper deleted a directory nobody asked it to delete")
    print("PASS: volume rm deleted that Volume's data and nothing else")

    # The name is free once the Keeper has confirmed, and a new Volume is empty.
    listed = lambda: "data" in cluster.roddare("volume", "ls").stdout.split()
    harness.retry(30, "the deleted Volume is no longer listed", lambda: not listed())
    cluster.roddare("volume", "create", "data", "--on", "m1")
    harness.retry(30, "the new Volume has a directory", data.exists)
    if any(data.iterdir()):
        harness.fail("a new Volume started with data")
    print("PASS: the name of a deleted Volume can be used again, for an empty one")
    print("PASS: volume rm refused while in use, allowed once free")


if __name__ == "__main__":
    main()
