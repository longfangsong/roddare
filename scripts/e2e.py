#!/usr/bin/env python3
"""End-to-end tests: one scenario per feature in scripts/e2e/scenarios/, each
runnable alone and sharing the cluster boot / retry helpers in
scripts/e2e/lib.py. Kept out of CI: they need root, runc, nftables and iproute2,
and they share the host's bridge and nftables table with a roddare installed
there. scripts/e2e-docker.sh runs them isolated from the host instead.

Usage:
  scripts/e2e.py                 run every scenario, alphabetically
  scripts/e2e.py join restart    run only the named scenarios
"""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

SCENARIOS = Path(__file__).resolve().parent / "e2e" / "scenarios"


def run_scenario(path: Path) -> int:
    print(f"\n### {path.stem}", flush=True)
    return subprocess.call([sys.executable, str(path)])


def main(argv: list[str]) -> int:
    if not argv:
        names = sorted(p.stem for p in SCENARIOS.glob("*.py"))
    else:
        # Accept both "coordinator-down" and "coordinator_down".
        names = [name.replace("-", "_") for name in argv]
        available = sorted(p.stem for p in SCENARIOS.glob("*.py"))
        unknown = [n for n in names if n not in available]
        if unknown:
            print(
                f"FAIL: no such scenario: {' '.join(unknown)} "
                f"(available: {' '.join(available)})",
                file=sys.stderr,
            )
            return 1

    for name in names:
        code = run_scenario(SCENARIOS / f"{name}.py")
        if code != 0:
            return code

    print("\nALL SCENARIOS PASSED", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))