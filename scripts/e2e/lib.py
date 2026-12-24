#!/usr/bin/env python3
"""Shared helpers for the end-to-end scenarios in scripts/e2e/scenarios/*/.

Imported by each scenario; not run directly. Each scenario boots its own
cluster on PORT, so scenarios must not run concurrently.
"""

from __future__ import annotations

import atexit
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import traceback
import urllib.request
from pathlib import Path
from typing import Callable, Dict, Iterator, List, Optional, Sequence, Tuple, Union

E2E_DIR = Path(__file__).resolve().parent
BIN = Path(
    os.environ.get("RODDARE_BIN")
    or E2E_DIR.parent.parent / "target" / "release" / "roddare"
)
# Where the Keepers keep runc's records and the bundles (src/infra/container.rs).
RUNC_ROOT = "/run/roddare/runc"
BUNDLES = Path("/run/roddare/bundles")
# Optional image store (`roddare image pull --store DIR IMAGE`) copied into each
# Machine's state directory, so that not every scenario pulls again.
IMAGE_SEED = os.environ.get("RODDARE_E2E_IMAGES")
PORT = 17777
LISTEN = f"127.0.0.1:{PORT}"
COORD = f"http://{LISTEN}"

WORK = Path(tempfile.mkdtemp(prefix="roddare-e2e-"))
STATE = WORK / "desired-state.json"
MACHINES = WORK / "machines"

_procs: List[subprocess.Popen] = []
INIT_PROC: Optional[subprocess.Popen] = None  # set by start_init()
# How to run a command on a Machine that has namespaces of its own (lan.py). The
# others are Keepers side by side on this host, and share its network.
ENTER: Dict[str, List[str]] = {}
# What is left to undo once no Instance runs any more.
AFTER_CLEANUP: List[Callable[[], None]] = []


def _cleanup() -> None:
    for proc in _procs:
        if proc.poll() is None:
            proc.terminate()
    for proc in _procs:
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    # Instances outlive their Keeper (ADR 0003). Remove only the ones this
    # scenario created; never let cleanup fail.
    for instance in MACHINES.glob("*/instances/*"):
        service, machine = instance.name, instance.parent.parent.name
        runc("delete", "--force", service, machine=machine, check=False)
        run_on(machine, "umount", str(BUNDLES / service / "rootfs"), check=False)
        run_on(machine, "ip", "netns", "del", f"roddare-{service}", check=False)
        shutil.rmtree(BUNDLES / service, ignore_errors=True)
    for undo in AFTER_CLEANUP:
        undo()
    shutil.rmtree(WORK, ignore_errors=True)


atexit.register(_cleanup)


def fail(message: str) -> None:
    """End the scenario, with the logs that say why: the cleanup deletes them."""
    print(f"FAIL: {message}", file=sys.stderr)
    for log in sorted(WORK.glob("*.log")):
        lines = log.read_text(errors="replace").splitlines()
        print(f"--- the last lines of {log.name}", *lines[-40:], sep="\n", file=sys.stderr)
    sys.exit(1)


def _fail_on_exception(kind, error, trace) -> None:
    traceback.print_exception(kind, error, trace)
    # Python is on its way out with status 1, and the cleanup comes after this.
    try:
        fail(f"{kind.__name__}: {error}")
    except SystemExit:
        pass


sys.excepthook = _fail_on_exception
# Python would die on the spot, without the cleanup.
signal.signal(signal.SIGTERM, lambda *_: fail("the scenario was stopped from outside"))


def _run(cmd: List[str], check: bool = True) -> subprocess.CompletedProcess:
    try:
        result = subprocess.run(cmd, capture_output=True, text=True)
    except OSError as exc:  # e.g. the binary or runc is not installed
        if check:
            raise RuntimeError(f"command failed to start: {' '.join(cmd)}\n{exc}") from exc
        return subprocess.CompletedProcess(cmd, returncode=-1, stdout="", stderr=str(exc))
    if check and result.returncode != 0:
        raise RuntimeError(
            f"command failed ({result.returncode}): {' '.join(cmd)}\n{result.stderr}"
        )
    return result


def roddare(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    """Run the binary against the Coordinator started by this scenario."""
    return _run([str(BIN), "--coordinator", COORD, *args], check=check)


def run_on(machine: str, *cmd: str, check: bool = True) -> subprocess.CompletedProcess:
    """Run a command where a Machine's Keeper runs."""
    return _run([*ENTER.get(machine, []), *cmd], check=check)


def runc(*args: str, machine: str = "", check: bool = True) -> subprocess.CompletedProcess:
    """Run runc on this host, or on a `machine` with namespaces of its own."""
    return run_on(machine, "runc", "--root", RUNC_ROOT, *args, check=check)


def state_dir(machine: str) -> Path:
    """One Machine's state directory. Every Keeper on this host needs its own: a
    Keeper removes the Instances recorded there that are not assigned to it."""
    return MACHINES / machine


def prepare_state_dir(machine: str) -> Path:
    """Make a Machine's state directory, with the images there are."""
    directory = state_dir(machine)
    if not directory.exists():
        directory.mkdir(parents=True)
        if IMAGE_SEED:
            _run(["cp", "-a", IMAGE_SEED, str(directory / "images")])
    return directory


def _start_machine(name: str, args: List[str]) -> subprocess.Popen:
    """Run one roddare process as Machine `name`, logging to WORK/<name>.log."""
    directory = prepare_state_dir(name)
    with open(WORK / f"{name}.log", "ab") as log:
        proc = subprocess.Popen(
            [*ENTER.get(name, []), str(BIN), *args],
            stdout=log,
            stderr=subprocess.STDOUT,
            env={**os.environ, "RODDARE_STATE_DIR": str(directory)},
        )
    _procs.append(proc)
    return proc


def _use_access_key() -> bool:
    """Give every later command the key the first `init` printed."""
    for line in (WORK / "m1.log").read_text().splitlines():
        if line.startswith("Access key 'default': "):
            os.environ["RODDARE_ACCESS_KEY"] = line.split(": ", 1)[1].strip()
            return True
    return False


def start_init() -> subprocess.Popen:
    """Boot the Coordinator on m1 in the background."""
    global INIT_PROC
    INIT_PROC = _start_machine(
        "m1",
        ["init", "--name", "m1", "--listen", LISTEN, "--state", str(STATE)],
    )
    retry(15, "init printed the default Access key", _use_access_key)
    return INIT_PROC


def stop_init() -> None:
    """Stop the Coordinator process started by start_init()."""
    global INIT_PROC
    if INIT_PROC is not None and INIT_PROC.poll() is None:
        INIT_PROC.terminate()
        try:
            INIT_PROC.wait(timeout=10)
        except subprocess.TimeoutExpired:
            INIT_PROC.kill()
            INIT_PROC.wait()
    INIT_PROC = None


def join_machine(name: str, *extra_args: str) -> subprocess.Popen:
    """Join a Machine to the cluster in the background."""
    return _start_machine(name, ["join", COORD, "--name", name, *extra_args])


def ipv6_available() -> bool:
    """Whether this host can use IPv6 loopback (for dual-stack e2e checks)."""
    if not socket.has_ipv6:
        return False
    try:
        with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as server:
            server.bind(("::1", 0))
            server.listen(1)
            with socket.create_connection(("::1", server.getsockname()[1]), timeout=1):
                pass
        return True
    except OSError:
        return False


def retry(timeout_secs: float, description: str, check: Callable[[], object]) -> None:
    """Wait until `check()` returns a truthy value, up to a timeout. While it
    raises, the answer is no."""
    deadline = time.monotonic() + timeout_secs
    while True:
        error = ""
        try:
            if check():
                return
        except Exception as e:
            error = f" ({type(e).__name__}: {e})"
        if time.monotonic() >= deadline:
            fail(f"not within {timeout_secs}s: {description}{error}")
        time.sleep(0.5)


def service_line(name: str) -> str:
    """The `service ls` line for `name`, or "" if not listed."""
    out = roddare("service", "ls", check=False).stdout
    for row in out.splitlines():
        fields = row.split()
        if fields and fields[0] == name:
            return row
    return ""


def service(name: str) -> dict:
    """What the Coordinator says of one Service (`ServiceView` in docs/api.md)."""
    for view in json.loads(roddare("service", "ls", "--json").stdout):
        if view["name"] == name:
            return view
    raise LookupError(f"no Service named {name}")


def run_service(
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


def wait_service_state(name: str, want: str, timeout_secs: float = 60) -> str:
    """Wait until the `service ls` line of a Service contains `want`.

    `running` only says that a process was there: one that is about to fail, or
    after an update the old one. What an Instance found out takes `wait_output`.
    """
    deadline = time.monotonic() + timeout_secs
    while True:
        line = service_line(name)
        if want in line:
            return line
        if time.monotonic() >= deadline:
            fail(f"service {name} never reached '{want}' (last: {line or '<missing>'})")
        time.sleep(1)


def wait_running(*names: str, timeout_secs: float = 60) -> None:
    for name in names:
        wait_service_state(name, "running", timeout_secs)


def wait_output(name: str, line: str, timeout_secs: float = 60) -> None:
    """Wait until a Service's current Instance has printed `line`, as a command does
    after its last check: `sh -c "check && echo line && sleep 3600"`. After an
    update it has to be another line, or the old Instance's would do."""
    retry(
        timeout_secs,
        f"{name} prints {line!r}",
        lambda: line in roddare("service", "logs", name).stdout.splitlines(),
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


def exec_in(service: str, *cmd: str, check: bool = True) -> subprocess.CompletedProcess:
    """Run a command in a Service's Instance, on whichever Machine that is."""
    machine = next((m for m, entry in _containers() if entry["id"] == service), "")
    return runc("exec", service, *cmd, machine=machine, check=check)


def reaches(service: str, url: str) -> bool:
    """Whether a Service's Instance, which needs wget, gets an answer from `url`."""
    return exec_in(service, "wget", "-qO", "/dev/null", "-T", "2", url, check=False).returncode == 0


def boot_two_machines() -> subprocess.Popen:
    """Boot the Coordinator on m1 and join m2, waiting until both are visible.
    Returns m2's process."""
    start_init()
    m2 = join_machine("m2")
    retry(15, "m1 visible in machine ls", lambda: "m1" in roddare("machine", "ls").stdout)
    retry(15, "m2 visible in machine ls", lambda: "m2" in roddare("machine", "ls").stdout)
    return m2


def start_process(cmd: List[str], log_name: str) -> subprocess.Popen:
    """Start an auxiliary process (the gateway) and clean it up at exit."""
    with open(WORK / log_name, "wb") as log:
        proc = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT)
    _procs.append(proc)
    return proc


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


def machine(name: str) -> dict:
    """What the Coordinator says of one Machine (`MachineView` in docs/api.md)."""
    for view in json.loads(roddare("machine", "ls", "--json").stdout):
        if view["name"] == name:
            return view
    raise LookupError(f"no Machine named {name}")


def lan_ipv4(name: str) -> str:
    """The LAN address one Machine reported."""
    return machine(name)["lan_ipv4"]


def fetch(url: str) -> bytes:
    with urllib.request.urlopen(url, timeout=2) as reply:
        return reply.read()


def resolve_in(service: str, name: str) -> str:
    """What `name` resolves to inside a Service's Instance, or ""."""
    out = exec_in(service, "getent", "ahostsv4", name, check=False).stdout.split()
    return out[0] if out else ""


def can_read(uid: int, path: Path) -> bool:
    """Whether a user of this host can read a file, whatever protects it."""
    result = subprocess.run(["cat", str(path)], user=uid, group=uid, capture_output=True)
    return result.returncode == 0


def volume_dir(machine: str, name: str) -> Path:
    """The host directory holding one Volume's data."""
    return state_dir(machine) / "volumes" / name


def add_hosts(entries: Dict[str, Union[str, List[str]]]) -> Callable[[], None]:
    """Append host entries for the scenario and return a restore callback.

    E2E scenarios run as root (the Keeper needs it for bridges and nftables),
    so /etc/hosts is writable. The gateway process runs on the host, outside a
    cluster container, so this is how its cluster DNS names resolve to the
    Services' Instance addresses. A name may have several addresses.
    """
    path = Path("/etc/hosts")
    original = path.read_text()
    lines = [
        f"{address} {name}"
        for name, addresses in entries.items()
        for address in ([addresses] if isinstance(addresses, str) else addresses)
    ]
    path.write_text(original.rstrip() + "\n# roddare e2e gateway\n" + "\n".join(lines) + "\n")

    def restore() -> None:
        path.write_text(original)

    atexit.register(restore)
    return restore
