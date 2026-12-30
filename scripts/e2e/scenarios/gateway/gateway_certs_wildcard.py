#!/usr/bin/env python3
"""Scenario: with DNS-01, the certificate Service maps two subdomains of one
parent to a single wildcard certificate, and the gateway serves both hosts with
it without knowing about wildcards or DNS-01."""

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

TOKEN = "gateway-certs-wildcard-token"
GATEWAY_IMAGE = "roddare-gateway:e2e"
# Writes the TXT record the certificate Service's exec DNS provider publishes
# into its Volume, where the scenario's ACME server reads it.
DNS_SCRIPT = """\
#!/bin/sh
records=/var/lib/roddare-certs/dns-records.txt
case "$1" in
present)
  printf '%s %s\\n' "$RODDARE_DNS_RECORD_NAME" "$RODDARE_DNS_RECORD_VALUE" >> "$records"
  ;;
cleanup)
  if [ -f "$records" ]; then
    grep -vF "$RODDARE_DNS_RECORD_NAME $RODDARE_DNS_RECORD_VALUE" "$records" > "$records.tmp" || true
    mv "$records.tmp" "$records"
  fi
  ;;
esac
"""
GATEWAY_CONFIG = """\
base_domain: apps.test

certificates_from:
  service: certs
  token_env: CERTS_TOKEN

http:
  routes:
    - subdomain: true
      service: web
      port: 80
    - subdomain: true
      service: api
      port: 80
"""


def main() -> None:
    print("=== one wildcard certificate serves two subdomains ===")
    ca = acme.Ca(harness.WORK / "ca")
    server = acme.AcmeServer(ca, "0.0.0.0", "10.1.0.1")
    server.start()

    cluster.boot_two_machines()
    certs.install_image(cluster.state_dir("m1"))
    binary_image.install(cluster.state_dir("m1"), "roddare-gateway", gateway.BIN,
                         ["--config", "/etc/roddare-gateway/config.yaml"])
    cluster.roddare("volume", "create", "certs", "--on", "m1")
    cluster.roddare("secret", "set", "certs-token", TOKEN)
    script = harness.WORK / "dns.sh"
    script.write_text(DNS_SCRIPT)
    server.serve_dns_records_at(cluster.volume_dir("m1", "certs") / "dns-records.txt")
    certs.run(
        on="m1",
        directory_url=server.directory_url,
        ca_cert=ca.cert,
        certificates=[],
        token_secret="certs-token",
        challenge="auto",
        dns_present=["/bin/sh", "/etc/roddare-certs/dns.sh", "present"],
        dns_cleanup=["/bin/sh", "/etc/roddare-certs/dns.sh", "cleanup"],
        extra=["--file", f"/etc/roddare-certs/dns.sh={script}"],
    )
    services.run("web", on="m1")
    services.run("api", on="m1")
    services.wait_running("certs", "web", "api", timeout_secs=120)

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

    def served_certificate(host: str) -> str:
        context = ssl.create_default_context(cafile=str(ca.cert))
        sock = socket.create_connection(("127.0.0.1", 443), timeout=10)
        with context.wrap_socket(sock, server_hostname=host) as tls:
            return ssl.DER_cert_to_PEM_cert(tls.getpeercert(binary_form=True))

    def wait_served(host: str) -> str:
        holder = {}

        def check() -> bool:
            holder["pem"] = served_certificate(host)
            return True

        harness.retry(120, f"the gateway serves {host}", check)
        return holder["pem"]

    web = wait_served("web.apps.test")
    api = wait_served("api.apps.test")
    if web != api:
        harness.fail("the two subdomains were not served by one wildcard certificate")

    connection = http.client.HTTPConnection("127.0.0.1", 80, timeout=10)
    try:
        connection.request("GET", "/", headers={"Host": "web.apps.test"})
        response = connection.getresponse()
        location = response.getheader("Location")
        response.read()
    finally:
        connection.close()
    if response.status != 301 or location != "https://web.apps.test/":
        harness.fail(f"HTTP answered {response.status} {location}, not a redirect to HTTPS")
    print("PASS: one wildcard certificate covers both subdomains and the gateway serves it")


if __name__ == "__main__":
    main()
