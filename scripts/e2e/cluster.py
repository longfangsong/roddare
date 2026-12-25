"""The Machines of a scenario and the Coordinator on m1. They are Keepers side by side on
this host, unless lan.py sets them apart."""

import atexit
import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Callable, Dict, List, Optional

import harness
from harness import WORK, retry

BIN = Path(os.environ.get("RODDARE_BIN") or harness.REPO / "target" / "release" / "roddare")
# Where the Keepers keep runc's records and the bundles (src/infra/container.rs).
RUNC_ROOT = "/run/roddare/runc"
BUNDLES = Path("/run/roddare/bundles")
# Optional image store (`roddare image pull --store DIR IMAGE`) copied into each
# Machine's state directory, so that not every scenario pulls again.
IMAGE_SEED = os.environ.get("RODDARE_E2E_IMAGES")
PORT = 17777
LISTEN = f"127.0.0.1:{PORT}"
COORD = f"http://{LISTEN}"
# The Coordinator's Desired state.
STATE = WORK / "desired-state.json"
MACHINES = WORK / "machines"

INIT_PROC: Optional[subprocess.Popen] = None  # set by start_init()
# How to run a command on a Machine that has namespaces of its own (lan.py). The
# others share this host's network.
ENTER: Dict[str, List[str]] = {}
# What is left to undo once no Instance runs any more.
AFTER_CLEANUP: List[Callable[[], None]] = []


def _cleanup() -> None:
    harness.stop_processes()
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


atexit.register(_cleanup)


def roddare(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    """Run the binary against the Coordinator started by this scenario."""
    return harness.run([str(BIN), "--coordinator", COORD, *args], check=check)


def run_on(machine: str, *cmd: str, check: bool = True) -> subprocess.CompletedProcess:
    """Run a command where a Machine's Keeper runs."""
    return harness.run([*ENTER.get(machine, []), *cmd], check=check)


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
            harness.run(["cp", "-a", IMAGE_SEED, str(directory / "images")])
    return directory


def volume_dir(machine: str, name: str) -> Path:
    """The host directory holding one Volume's data."""
    return state_dir(machine) / "volumes" / name


def _start_machine(name: str, args: List[str]) -> subprocess.Popen:
    """Run one roddare process as Machine `name`, logging to WORK/<name>.log."""
    directory = prepare_state_dir(name)
    return harness.start_process(
        [*ENTER.get(name, []), str(BIN), *args],
        f"{name}.log",
        env={"RODDARE_STATE_DIR": str(directory)},
    )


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


def boot_two_machines() -> subprocess.Popen:
    """Boot the Coordinator on m1 and join m2, waiting until both are visible.
    Returns m2's process."""
    start_init()
    m2 = join_machine("m2")
    retry(15, "m1 visible in machine ls", lambda: "m1" in roddare("machine", "ls").stdout)
    retry(15, "m2 visible in machine ls", lambda: "m2" in roddare("machine", "ls").stdout)
    return m2


def machine(name: str) -> dict:
    """What the Coordinator says of one Machine (`MachineView` in docs/api.md)."""
    for view in json.loads(roddare("machine", "ls", "--json").stdout):
        if view["name"] == name:
            return view
    raise LookupError(f"no Machine named {name}")


def lan_ipv4(name: str) -> str:
    """The LAN address one Machine reported."""
    return machine(name)["lan_ipv4"]
