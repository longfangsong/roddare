"""What the scenarios of roddare-gateway share. The gateway runs on this host, so the
cluster DNS names of its backends have to be in /etc/hosts. A backend can be a
Service, or a server on this host that a scenario without a cluster starts."""

import http.client
import http.server
import json
import os
import socket
import ssl
import subprocess
import threading
from pathlib import Path
from typing import Dict, List, Optional, Tuple

import cluster
import harness
import localhost
import services

REPO = harness.REPO
BIN = Path(os.environ.get("RODDARE_GATEWAY_BIN") or REPO / "target" / "release" / "roddare-gateway")
# A certificate for localhost and its key.
FIXTURES = REPO / "crates" / "roddare-gateway" / "tests" / "fixtures"
CERT, KEY = FIXTURES / "localhost.crt", FIXTURES / "localhost.key"
HTTP_PORT = 18080
HTTPS_PORT = 18443
ECHO_PORT = 18090
CONFIG = harness.WORK / "gateway.yaml"
LOG = harness.WORK / "gateway.log"


class Echo(http.server.BaseHTTPRequestHandler):
    """A backend that returns the path and headers it was sent, and says which backend it is."""

    name = "echo"

    def do_GET(self) -> None:
        body = f"X-Request-Path: {self.path}\n{self.headers}".encode()
        self.send_response(200)
        self.send_header("X-Backend", self.name)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args) -> None:
        pass


def start_echo(name: str = "echo", port: int = ECHO_PORT) -> None:
    """Start an Echo backend, reachable in the cluster as `name`."""
    handler = type(f"Echo_{name}", (Echo,), {"name": name})
    server = http.server.ThreadingHTTPServer(("127.0.0.1", port), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    localhost.add_hosts({f"{name}.roddare": "127.0.0.1"})


def boot_with_backends() -> None:
    """Boot a cluster with the Services web1 (nginx) and web2 (httpd) as backends."""
    cluster.boot_two_machines()
    services.run("web1")
    services.run("web2", image="httpd:alpine")
    names = ("web1", "web2")
    services.wait_running(*names, timeout_secs=90)
    for name in names:
        harness.retry(30, f"{name} has a network address", lambda: services.instance_ipv4(name))
    localhost.add_hosts({f"{name}.roddare": services.instance_ipv4(name) for name in names})


def manual_tls(cert: Path = CERT, key: Path = KEY) -> dict:
    return {"mode": "manual", "cert": str(cert), "key": str(key)}


def http_route(
    host: str, service: str, port: int = 80, tls="off", path: Optional[str] = None
) -> dict:
    route = {"host": host, "service": service, "port": port, "tls": tls}
    if path is not None:
        route["path"] = path
    return route


def write_config(**routes: List[dict]) -> None:
    """Write the config with the routes under `http`, `tcp` and `udp`. JSON is YAML too."""
    CONFIG.write_text(json.dumps({kind: {"routes": those} for kind, those in routes.items()}))


def start() -> subprocess.Popen:
    if not BIN.exists():
        harness.fail(f"gateway binary missing at {BIN}; run cargo build --release -p roddare-gateway")
    ports = ["--http-port", str(HTTP_PORT), "--https-port", str(HTTPS_PORT)]
    return harness.start_process([str(BIN), "--config", str(CONFIG), *ports], LOG.name)


def rejections() -> int:
    """How often the gateway has refused a config so far."""
    return LOG.read_text(errors="replace").count("config rejected")


def connect_tls(name: str, port: int) -> ssl.SSLSocket:
    """Connect to the gateway and ask for `name` in the handshake. Any certificate will do."""
    sock = socket.create_connection(("127.0.0.1", port), timeout=10)
    return ssl._create_unverified_context().wrap_socket(sock, server_hostname=name)


def request(
    host: str,
    https: bool = False,
    method: str = "GET",
    headers: Optional[Dict[str, str]] = None,
    address: str = "127.0.0.1",
    path: str = "/",
) -> Tuple[int, Dict[str, str], bytes]:
    """The status, headers (names in lower case) and body the gateway answers with."""
    connection = http.client.HTTPConnection(address, HTTP_PORT, timeout=10)
    if https:
        connection.sock = connect_tls(host, HTTPS_PORT)
    try:
        connection.request(method, path, headers={"Host": host, **(headers or {})})
        response = connection.getresponse()
        body = response.read()
        return response.status, {k.lower(): v for k, v in response.getheaders()}, body
    finally:
        connection.close()


def wait_status(host: str, want: int, timeout_secs: float = 30, **how) -> bytes:
    """Wait until a request (see `request`) returns a status; returns the body."""
    last = b""

    def answers() -> bool:
        nonlocal last
        status, _, last = request(host, **how)
        if status != want:
            raise RuntimeError(f"status {status}")
        return True

    harness.retry(timeout_secs, f"{host} returns {want}", answers)
    return last
