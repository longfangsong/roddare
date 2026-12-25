#!/usr/bin/env python3
"""End-to-end tests: one scenario per feature, in a directory of
scripts/e2e/scenarios/ per subject, each runnable alone. What they share is in
scripts/e2e/: harness.py (waiting, failing, cleanup), cluster.py (Machines and the
Coordinator), services.py, localhost.py, lan.py (Machines apart) and gateway.py.

Kept out of CI: they need root, runc, nftables and iproute2, and they share the
host's bridge and nftables table with a roddare installed there.
scripts/e2e-docker.sh runs them isolated from the host instead.

Usage:
  scripts/e2e.py                 run every scenario
  scripts/e2e.py network join    run the scenarios in network/, and join
"""

from __future__ import annotations

import signal
import subprocess
import sys
from pathlib import Path

SCENARIOS = Path(__file__).resolve().parent / "e2e" / "scenarios"


# The slowest takes about 80 seconds.
TIMEOUT_SECS = 300
# For a scenario that is told to stop to remove what it made.
CLEANUP_SECS = 30


def run_scenario(path: Path) -> bool:
    """Whether the scenario passed."""
    print(f"\n### {path.stem}", flush=True)
    scenario = subprocess.Popen([sys.executable, str(path)])
    try:
        return scenario.wait(TIMEOUT_SECS) == 0
    except subprocess.TimeoutExpired:
        print(f"FAIL: {path.stem} took more than {TIMEOUT_SECS}s", file=sys.stderr, flush=True)
        return False
    finally:
        if scenario.poll() is None:
            scenario.terminate()
            try:
                scenario.wait(CLEANUP_SECS)
            except subprocess.TimeoutExpired:
                scenario.kill()


def main(argv: list[str]) -> int:
    available = sorted(SCENARIOS.glob("*/*.py"))
    # Accept both "coordinator-down" and "coordinator_down".
    names = [name.replace("-", "_") for name in argv]
    unknown = [n for n in names if not any(n in (p.stem, p.parent.name) for p in available)]
    if unknown:
        print(f"FAIL: no such scenario or directory: {' '.join(unknown)}; there are", file=sys.stderr)
        for path in available:
            print(f"  {path.parent.name}/{path.stem}", file=sys.stderr)
        return 1
    chosen = [p for p in available if not names or p.stem in names or p.parent.name in names]

    # Stopped from outside, still stop the scenario that runs.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    failed = [path.stem for path in chosen if not run_scenario(path)]
    if failed:
        print(f"\nFAILED: {' '.join(failed)}", file=sys.stderr, flush=True)
        return 1
    print("\nALL SCENARIOS PASSED", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
