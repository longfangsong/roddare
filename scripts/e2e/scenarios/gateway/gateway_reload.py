#!/usr/bin/env python3
"""Scenario: the gateway takes over a changed config or certificate without a restart,
and keeps what it has while the config is invalid. No cluster: the backend is a
server on this host."""

import shutil
import ssl
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import gateway
import harness


def make_certificate(cert: Path, key: Path, name: str) -> None:
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2"]
        + ["-subj", f"/CN={name}", "-keyout", str(key), "-out", str(cert)],
        check=True,
        capture_output=True,
    )


def served_certificate(host: str) -> str:
    with gateway.connect_tls(host, gateway.HTTPS_PORT) as tls:
        return ssl.DER_cert_to_PEM_cert(tls.getpeercert(binary_form=True))


def write_rejected_config(*routes: dict) -> None:
    before = gateway.rejections()
    gateway.write_config(http=list(routes))
    harness.retry(10, "the gateway says why it rejects the config", lambda: gateway.rejections() > before)


def main() -> None:
    print("=== the gateway reloads its config and certificates ===")
    cert, key = harness.WORK / "secure.crt", harness.WORK / "secure.key"
    shutil.copy(gateway.CERT, cert)
    shutil.copy(gateway.KEY, key)

    def route(host: str, tls="off") -> dict:
        return gateway.http_route(host, "echo", gateway.ECHO_PORT, tls)

    routes = [route("a.test"), route("secure.test", gateway.manual_tls(cert, key))]
    gateway.start_echo()
    gateway.write_config(http=routes)
    process = gateway.start()
    gateway.wait_status("a.test", 200)

    # With the config left alone, or that would be what makes it look.
    if served_certificate("secure.test") != gateway.CERT.read_text():
        harness.fail("secure.test is not served with its certificate")
    make_certificate(cert, key, "secure.test")
    harness.retry(
        10,
        "the replaced certificate is served",
        lambda: served_certificate("secure.test") == cert.read_text(),
    )
    print("PASS: a replaced certificate is served")

    gateway.wait_status("c.test", 404)
    gateway.write_config(http=[*routes, route("c.test")])
    gateway.wait_status("c.test", 200)
    print("PASS: editing the config applies")

    # Two routes for one host.
    write_rejected_config(route("a.test"), route("a.test"))
    for host in ("a.test", "c.test"):
        gateway.wait_status(host, 200, timeout_secs=0)
    print("PASS: an invalid config keeps the previous routes and reports a reason")

    late_cert, late_key = harness.WORK / "late.crt", harness.WORK / "late.key"
    write_rejected_config(*routes, route("late.test", gateway.manual_tls(late_cert, late_key)))
    gateway.wait_status("late.test", 404, timeout_secs=0)
    make_certificate(late_cert, late_key, "late.test")
    gateway.wait_status("late.test", 200, https=True)
    print("PASS: a config that lacked a certificate applies once it is there")
    if process.poll() is not None:
        harness.fail("the gateway did not keep running")


if __name__ == "__main__":
    main()
