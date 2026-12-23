#!/usr/bin/env python3
"""Scenario: the gateway routes HTTP by domain, terminates TLS, reloads its
config without a restart and keeps the previous routes on an invalid file.

The gateway binary runs on the host (so it uses the host's glibc); cluster DNS
names are mapped in /etc/hosts to the backend Instances' bridge addresses.
"""

import http.client
import ssl
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

import lib

REPO = Path(__file__).resolve().parent.parent.parent.parent
FIXTURES = REPO / "crates" / "roddare-gateway" / "tests" / "fixtures"
HTTP_PORT = 18080
HTTPS_PORT = 18443


def request(host: str, path: str = "/", https: bool = False, connect_host=None):
    target = connect_host or host
    if https:
        ctx = ssl._create_unverified_context()
        conn = http.client.HTTPSConnection(target, HTTPS_PORT, context=ctx, timeout=10)
    else:
        conn = http.client.HTTPConnection(target, HTTP_PORT, timeout=10)
    try:
        conn.request("GET", path, headers={"Host": host})
        response = conn.getresponse()
        body = response.read()
        return response.status, dict(response.getheaders()), body
    finally:
        conn.close()


def wait_status(host: str, want: int, timeout: float = 30, https: bool = False, connect_host=None) -> tuple:
    deadline = time.monotonic() + timeout
    last = None
    while True:
        try:
            status, headers, body = request(host, https=https, connect_host=connect_host)
            last = status
            if status == want:
                return status, headers, body
        except OSError as exc:
            last = exc
        if time.monotonic() >= deadline:
            lib.fail(f"{host} never returned {want} (last: {last})")
        time.sleep(0.5)


def main() -> None:
    print("=== the gateway routes HTTP, terminates TLS and hot-reloads ===")
    if not lib.GATEWAY_BIN.exists():
        lib.fail(f"gateway binary missing at {lib.GATEWAY_BIN}; run cargo build --release -p roddare-gateway")
    lib.boot_two_machines()
    lib.roddare("service", "run", "web1", "--image", "nginx:alpine")
    lib.roddare("service", "run", "web2", "--image", "httpd:alpine")
    lib.wait_service_state("web1", "running", 90)
    lib.wait_service_state("web2", "running", 90)
    lib.retry(30, "web1 has a network address", lambda: lib.instance_ipv4("web1"))
    lib.retry(30, "web2 has a network address", lambda: lib.instance_ipv4("web2"))

    restore_hosts = lib.add_hosts(
        {
            "web1.roddare": lib.instance_ipv4("web1"),
            "web2.roddare": lib.instance_ipv4("web2"),
            "a.test": "127.0.0.1",
            "b.test": "127.0.0.1",
            "c.test": "127.0.0.1",
            "down.test": "127.0.0.1",
            "secure.test": "127.0.0.1",
            "one.wild.test": "127.0.0.1",
            "unknown.test": "127.0.0.1",
        }
    )
    try:
        work = lib.WORK / "gateway-http"
        work.mkdir(parents=True, exist_ok=True)
        config = work / "config.yaml"

        def write_config(routes: str) -> None:
            config.write_text(
                "http:\n  routes:\n" + routes,
            )

        base_routes = f"""    - host: a.test
      service: web1
      port: 80
      tls: off
    - host: b.test
      service: web2
      port: 80
      tls: off
    - host: down.test
      service: web1
      port: 9
      tls: off
    - host: secure.test
      service: web1
      port: 80
      tls:
        mode: manual
        cert: {FIXTURES / "localhost.crt"}
        key: {FIXTURES / "localhost.key"}
    - host: "*.wild.test"
      service: web1
      port: 80
      tls:
        mode: manual
        cert: {FIXTURES / "localhost.crt"}
        key: {FIXTURES / "localhost.key"}
"""
        write_config(base_routes)
        lib.start_process(
            [
                str(lib.GATEWAY_BIN),
                "--config",
                str(config),
                "--http-port",
                str(HTTP_PORT),
                "--https-port",
                str(HTTPS_PORT),
            ],
            "gateway-http.log",
        )

        _, _, body_a = wait_status("a.test", 200)
        _, _, body_b = wait_status("b.test", 200)
        if body_a == body_b:
            lib.fail("a.test and b.test returned the same body; routing did not hit two Services")
        print("PASS: two domains on one gateway reach two different Services")

        if lib.ipv6_available():
            wait_status("a.test", 200, connect_host="::1")
            print("PASS: IPv6 clients reach HTTP routes")
        else:
            print("SKIP: IPv6 loopback is not available on this host")

        wait_status("unknown.test", 404)
        print("PASS: unknown domains are refused with 404")

        wait_status("down.test", 502)
        print("PASS: an unreachable backend returns 502")

        status, headers, _ = request("secure.test")
        location = {k.lower(): v for k, v in headers.items()}.get("location")
        if status != 301 or location != f"https://secure.test:{HTTPS_PORT}/":
            lib.fail(f"secure.test did not redirect to HTTPS (status {status}, headers {headers})")
        status, _, _ = request("one.wild.test")
        if status != 301:
            lib.fail(f"a host under a wildcard route did not redirect to HTTPS (status {status})")
        status, _, _ = wait_status("secure.test", 200, https=True)
        print("PASS: HTTP redirects to HTTPS and the gateway terminates TLS")

        # Hot reload: a new route appears without restarting the process.
        write_config(base_routes + "    - host: c.test\n      service: web1\n      port: 80\n      tls: off\n")
        wait_status("c.test", 200)
        print("PASS: editing the route file applies without a restart")

        # An invalid file keeps the previous routes serving and logs a reason.
        write_config("    - host: a.test\n      service: web1\n      port: 80\n    - host: a.test\n      service: web2\n      port: 80\n")
        time.sleep(2.5)
        wait_status("a.test", 200)
        log = (lib.WORK / "gateway-http.log").read_text(errors="replace")
        if "config rejected" not in log:
            lib.fail("invalid config did not log a rejection reason")
        print("PASS: an invalid config keeps the previous routes and reports a reason")
    finally:
        restore_hosts()


if __name__ == "__main__":
    main()
