#!/usr/bin/env python3
"""Scenario: the gateway takes the certificate of a `tls: auto` route from the
certificate Service, whose HTTP-01 challenge reaches it through a route the
gateway itself forwards, and serves a new certificate without a restart. The
gateway is an ordinary Service with a Declared File and no Volume."""

import http.client
import socket
import ssl
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import acme
import binary_image
import certs
import cluster
import gateway
import harness
import services

TOKEN = "gateway-certs-token"
HOST = "web1.apps.test"
GATEWAY_IMAGE = "roddare-gateway:e2e"
# The gateway's configuration: the challenge path of every domain goes to the
# certificate Service, and the one domain of the scenario to a backend.
GATEWAY_CONFIG = f"""\
base_domain: apps.test

certificates_from:
  service: certs
  token_env: CERTS_TOKEN

http:
  routes:
    - host: "*"
      path: /.well-known/acme-challenge/
      service: certs
      port: 80
      tls: off
    - subdomain: true
      service: web1
      port: 80
"""


def main() -> None:
    print("=== the gateway serves a certificate it fetched from the certificate Service ===")
    ca = acme.Ca(harness.WORK / "ca")
    server = acme.AcmeServer(ca, "0.0.0.0", "10.1.0.1")
    server.start()
    # The CA fetches the challenge at the domain's port 80, which is the
    # gateway's Machine port.
    server.serve_challenges_at("127.0.0.1", 80)

    cluster.boot_two_machines()
    certs.install_image(cluster.state_dir("m1"))
    binary_image.install(cluster.state_dir("m1"), "roddare-gateway", gateway.BIN,
                         ["--config", "/etc/roddare-gateway/config.yaml"])
    cluster.roddare("volume", "create", "certs", "--on", "m1")
    cluster.roddare("secret", "set", "certs-token", TOKEN)
    certs.run(
        on="m1",
        directory_url=server.directory_url,
        ca_cert=ca.cert,
        certificates=[],
        token_secret="certs-token",
    )
    services.run("web1", on="m1")
    services.wait_running("certs", "web1", timeout_secs=120)

    config = harness.WORK / "gateway.yaml"
    config.write_text(GATEWAY_CONFIG)
    services.run(
        "gateway",
        "--port", "80",
        "--port", "443",
        "--file", f"/etc/roddare-gateway/config.yaml={config}",
        "--env-secret", "CERTS_TOKEN=certs-token",
        image=GATEWAY_IMAGE,
        on="m1",
    )
    services.wait_running("gateway", timeout_secs=120)
    if services.view("gateway").get("mounts"):
        harness.fail(f"the gateway mounts a Volume: {services.view('gateway')['mounts']}")
    print("PASS: the gateway runs from a Declared File with no Volume of its own")

    def verified_socket() -> ssl.SSLSocket:
        context = ssl.create_default_context(cafile=str(ca.cert))
        sock = socket.create_connection(("127.0.0.1", 443), timeout=10)
        return context.wrap_socket(sock, server_hostname=HOST)

    def served_certificate() -> str:
        with verified_socket() as tls:
            return ssl.DER_cert_to_PEM_cert(tls.getpeercert(binary_form=True))

    def https_get() -> int:
        connection = http.client.HTTPConnection("127.0.0.1", 443, timeout=10)
        connection.sock = verified_socket()
        try:
            connection.request("GET", "/", headers={"Host": HOST})
            response = connection.getresponse()
            response.read()
            return response.status
        finally:
            connection.close()

    # The certificate Service issued the certificate after the CA fetched the
    # challenge through the gateway's route, and the gateway now serves it.
    harness.retry(120, "the gateway serves a certificate the CA issued", served_certificate)
    first = served_certificate()
    if https_get() != 200:
        harness.fail(f"the backend answered {https_get()}, not 200")
    print("PASS: the CA's HTTP-01 challenge passed through the gateway's route, and HTTPS works")

    connection = http.client.HTTPConnection("127.0.0.1", 80, timeout=10)
    try:
        connection.request("GET", "/", headers={"Host": HOST})
        response = connection.getresponse()
        location = response.getheader("Location")
        response.read()
    finally:
        connection.close()
    if response.status != 301 or location != f"https://{HOST}/":
        harness.fail(f"HTTP answered {response.status} {location}, not a redirect to HTTPS")
    print("PASS: a domain whose certificate arrived is redirected to HTTPS")

    print("=== a new certificate is served without restarting the gateway ===")
    running = services.running_instance("gateway")
    # The certificate Service reissues once its stored certificate is gone; the
    # gateway keeps serving the old one while it is away.
    volume = cluster.volume_dir("m1", "certs")
    for suffix in (".crt", ".key"):
        (volume / f"{HOST}{suffix}").unlink()
    cluster.roddare("service", "rm", "certs")
    harness.retry(30, "certs removed", lambda: not services.line("certs"))
    if served_certificate() != first:
        harness.fail("the gateway dropped its certificate while the certificate Service was down")
    certs.run(
        on="m1",
        directory_url=server.directory_url,
        ca_cert=ca.cert,
        certificates=[],
        token_secret="certs-token",
    )
    services.wait_running("certs", timeout_secs=120)
    harness.retry(
        120,
        "the gateway serves the new certificate",
        lambda: served_certificate() != first,
    )
    if https_get() != 200:
        harness.fail("the backend stopped answering after the certificate changed")
    if services.running_instance("gateway") != running:
        harness.fail("the gateway was restarted to serve the new certificate")
    print("PASS: the gateway keeps the certificate while the Service is away, and swaps in the new one")


if __name__ == "__main__":
    main()
