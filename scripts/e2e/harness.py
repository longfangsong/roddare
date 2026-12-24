"""What every scenario needs: its own directory, waiting, failing with the logs that say
why, and a cleanup that comes however it ends.

A scenario boots its own cluster on fixed ports, so scenarios must not run concurrently
on one host.
"""

import atexit
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path
from typing import Callable, Dict, List, Optional

REPO = Path(__file__).resolve().parent.parent.parent
# Gone with the scenario. Every *.log in it is shown when the scenario fails.
WORK = Path(tempfile.mkdtemp(prefix="roddare-e2e-"))

_procs: List[subprocess.Popen] = []


def stop_processes() -> None:
    for proc in _procs:
        if proc.poll() is None:
            proc.terminate()
    for proc in _procs:
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def _cleanup() -> None:
    stop_processes()
    shutil.rmtree(WORK, ignore_errors=True)


# The last to run: what other modules register comes before it.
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


def run(cmd: List[str], check: bool = True) -> subprocess.CompletedProcess:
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


def start_process(
    cmd: List[str], log_name: str, env: Optional[Dict[str, str]] = None
) -> subprocess.Popen:
    """Start a process that writes to a log in WORK and ends with the scenario."""
    with open(WORK / log_name, "ab") as log:
        proc = subprocess.Popen(
            cmd, stdout=log, stderr=subprocess.STDOUT, env={**os.environ, **(env or {})}
        )
    _procs.append(proc)
    return proc
