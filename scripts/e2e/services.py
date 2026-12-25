"""Services and their Instances: declaring them, and what became of them."""

import json
import subprocess
import time
from typing import Iterator, Optional, Sequence, Tuple

from cluster import ENTER, MACHINES, RUNC_ROOT, roddare, run_on, runc
from harness import fail, retry


def run(
    name: str,
    *options: str,
    image: str = "nginx:alpine",
    on: str = "",
    sh: str = "",
    command: Sequence[str] = (),
    check: bool = True,
) -> subprocess.CompletedProcess:
    """`service run`: declare a Service, or change it. `sh` is a script to run instead
    of a `command`."""
    if on:
        options += ("--on", on)
    if sh:
        command = ["sh", "-c", sh]
    if command:
        options += ("--", *command)
    return roddare("service", "run", name, "--image", image, *options, check=check)


def line(name: str) -> str:
    """The `service ls` line for `name`, or "" if not listed."""
    out = roddare("service", "ls", check=False).stdout
    for row in out.splitlines():
        fields = row.split()
        if fields and fields[0] == name:
            return row
    return ""


def view(name: str) -> dict:
    """What the Coordinator says of one Service (`ServiceView` in docs/api.md)."""
    for view in json.loads(roddare("service", "ls", "--json").stdout):
        if view["name"] == name:
            return view
    raise LookupError(f"no Service named {name}")


def wait_state(name: str, want: str, timeout_secs: float = 60) -> str:
    """Wait until the `service ls` line of a Service contains `want`.

    `running` only says that a process was there: one that is about to fail, or
    after an update the old one. What an Instance found out takes `wait_output`.
    """
    deadline = time.monotonic() + timeout_secs
    while True:
        found = line(name)
        if want in found:
            return found
        if time.monotonic() >= deadline:
            fail(f"service {name} never reached '{want}' (last: {found or '<missing>'})")
        time.sleep(1)


def wait_running(*names: str, timeout_secs: float = 60) -> None:
    for name in names:
        wait_state(name, "running", timeout_secs)


def wait_output(name: str, text: str, timeout_secs: float = 60) -> None:
    """Wait until a Service's current Instance has printed the line `text`, as a command does
    after its last check: `sh -c "check && echo line && sleep 3600"`. After an
    update it has to be another line, or the old Instance's would do."""
    retry(
        timeout_secs,
        f"{name} prints {text!r}",
        lambda: text in roddare("service", "logs", name).stdout.splitlines(),
    )


def _containers() -> Iterator[Tuple[str, dict]]:
    """Every container runc has a record of, and the Machine it is on."""
    # Without its directory runc lists nothing but an error: a Machine that has just
    # booted has none.
    listing = f"[ ! -d {RUNC_ROOT} ] || runc --root {RUNC_ROOT} list --format json"
    for machine in ENTER or [""]:
        for entry in json.loads(run_on(machine, "sh", "-c", listing).stdout or "[]") or []:
            yield machine, entry


def instance(service: str) -> Optional[Tuple[int, str]]:
    """What identifies a Service's running Instance: its process id and when it
    was created. None while nothing runs."""
    for _, entry in _containers():
        if entry["id"] == service and entry["status"] == "running":
            return entry["pid"], entry["created"]
    return None


def running_instance(service: str) -> Tuple[int, str]:
    """Like `instance`, but a Service with nothing running fails the scenario."""
    found = instance(service)
    if found is None:
        fail(f"runc has no running Instance of {service}")
    return found


def instance_exists(service: str) -> bool:
    """Whether runc still has any record of a Service's Instance."""
    return any(entry["id"] == service for _, entry in _containers())


def instance_ipv4(service: str) -> str:
    """The IPv4 bridge address allocated to one running Service's Instance, or ""."""
    for path in MACHINES.glob("*/network-allocations.json"):
        try:
            entry = json.loads(path.read_text()).get(service)
        except (OSError, ValueError):
            continue
        if entry:
            return entry["ipv4"]
    return ""


def exec_in(service: str, *cmd: str, check: bool = True) -> subprocess.CompletedProcess:
    """Run a command in a Service's Instance, on whichever Machine that is."""
    machine = next((m for m, entry in _containers() if entry["id"] == service), "")
    return runc("exec", service, *cmd, machine=machine, check=check)


def reaches(service: str, url: str) -> bool:
    """Whether a Service's Instance, which needs wget, gets an answer from `url`."""
    return exec_in(service, "wget", "-qO", "/dev/null", "-T", "2", url, check=False).returncode == 0


def resolve_in(service: str, name: str) -> str:
    """What `name` resolves to inside a Service's Instance, or ""."""
    out = exec_in(service, "getent", "ahostsv4", name, check=False).stdout.split()
    return out[0] if out else ""
