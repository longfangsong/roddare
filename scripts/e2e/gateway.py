"""What the scenarios of roddare-gateway share. The gateway runs on the host, so
cluster DNS names have to be in /etc/hosts (`lib.add_hosts`)."""

import os
import subprocess
from pathlib import Path

import lib

REPO = lib.E2E_DIR.parent.parent
BIN = Path(os.environ.get("RODDARE_GATEWAY_BIN") or REPO / "target" / "release" / "roddare-gateway")
# A certificate and its key: localhost.crt, localhost.key.
FIXTURES = REPO / "crates" / "roddare-gateway" / "tests" / "fixtures"
HTTP_PORT = 18080
HTTPS_PORT = 18443


def boot_with_backends() -> None:
    """Boot a cluster with the Services web1 (nginx) and web2 (httpd)."""
    if not BIN.exists():
        lib.fail(f"gateway binary missing at {BIN}; run cargo build --release -p roddare-gateway")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.roddare("service", "run", "web2", "--image", "httpd:alpine")
    for service in ("web1", "web2"):
        lib.wait_service_state(service, "running", 90)
        lib.retry(30, f"{service} has a network address", lambda: lib.instance_ipv4(service))


def start(config: Path, log_name: str) -> subprocess.Popen:
    ports = ["--http-port", str(HTTP_PORT), "--https-port", str(HTTPS_PORT)]
    return lib.start_process([str(BIN), "--config", str(config), *ports], log_name)
