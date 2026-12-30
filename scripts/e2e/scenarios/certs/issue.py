#!/usr/bin/env python3
"""Scenario: the certificate Service gets a certificate from a CA, writes it into
a Secret, and another Service reads that Secret as a file and completes a TLS
handshake with it. A program that knows the certificate Service asks it for a
certificate over the API instead."""

import socket
import ssl
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

import acme
import certs
import cluster
import harness
import services

TOKEN = "certs-api-token"
# Serves HTTPS with the certificate from the Secret, the way a program that
# terminates TLS itself does.
TLS_SERVER = """\
import http.server
import ssl

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, *args):
        pass

server = http.server.HTTPServer(("0.0.0.0", 8443), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
# The chain and the key are one file.
context.load_cert_chain("/certs/hy.pem", "/certs/hy.pem")
server.socket = context.wrap_socket(server.socket, server_side=True)
print("listening", flush=True)
server.serve_forever()
"""


def main() -> None:
    print("=== the certificate Service issues a certificate and writes a Secret ===")
    ca = acme.Ca(harness.WORK / "ca")
    # Listening on every address: the Service reaches it at m1's bridge gateway,
    # which exists only once a Service runs there.
    server = acme.AcmeServer(ca, "0.0.0.0", "10.1.0.1")
    server.start()

    cluster.boot_two_machines()
    certs.install_image(cluster.state_dir("m1"))
    cluster.roddare("volume", "create", "certs", "--on", "m1")
    cluster.roddare("secret", "set", "certs-token", TOKEN)
    certs.run(
        on="m1",
        directory_url=server.directory_url,
        ca_cert=ca.cert,
        certificates=[{"host": "hy.example.com", "secret": "hy-cert"}],
        token_secret="certs-token",
    )
    services.wait_running("certs", timeout_secs=120)
    harness.retry(30, "certs has a network address", lambda: services.instance_ipv4("certs"))
    certs_ip = services.instance_ipv4("certs")
    server.serve_challenges_at(certs_ip, 80)

    certs.wait_secret("hy-cert")
    print("PASS: a certificate was issued and written into the Secret")

    print("=== a Service reads the Secret as a file and terminates TLS with it ===")
    script = harness.WORK / "tls_server.py"
    script.write_text(TLS_SERVER)
    services.run(
        "hysteria",
        "--file",
        f"/server.py={script}",
        "--file-secret",
        "/certs/hy.pem=hy-cert",
        image="python:3-alpine",
        command=["python3", "/server.py"],
        on="m1",
    )
    services.wait_output("hysteria", "listening", timeout_secs=90)
    ip = services.instance_ipv4("hysteria")
    # Verifying against the test CA's certificate: the chain the CA issued, with
    # the name that was asked for.
    context = ssl.create_default_context(cafile=str(ca.cert))
    with socket.create_connection((ip, 8443), timeout=10) as sock:
        with context.wrap_socket(sock, server_hostname="hy.example.com") as tls:
            tls.sendall(b"GET / HTTP/1.1\r\nHost: hy.example.com\r\nConnection: close\r\n\r\n")
            answer = tls.recv(4096)
    if b"ok" not in answer:
        harness.fail(f"the TLS server answered {answer!r}")
    print("PASS: another Service completes a TLS handshake with the certificate")

    print("=== the API hands out a certificate to a caller that asks for one ===")
    status, _, _ = certs.api(certs_ip, "/certs/hy.example.com")
    if status != 401:
        harness.fail(f"a request without the token returned {status}")
    status, headers, body = certs.api(certs_ip, "/certs/hy.example.com", token=TOKEN)
    if status != 200 or "BEGIN CERTIFICATE" not in body or "PRIVATE KEY" not in body:
        harness.fail(f"the API answered {status}: {body[:200]}")
    status, _, _ = certs.api(certs_ip, "/certs/hy.example.com", token=TOKEN, etag=headers["etag"])
    if status != 304:
        harness.fail(f"an unchanged certificate was sent again ({status})")
    print("PASS: a configured certificate is served over the API, and not twice")

    # A host asked for the first time is issued on demand.
    asked = "/certs/asked.example.com"
    status, _, _ = certs.api(certs_ip, asked, token=TOKEN)
    if status != 503:
        harness.fail(f"a host that has no certificate yet returned {status}")
    harness.retry(
        60,
        "the certificate for asked.example.com is issued",
        lambda: certs.api(certs_ip, asked, token=TOKEN)[0] == 200,
    )
    print("PASS: a host asked for the first time is issued on demand")


if __name__ == "__main__":
    main()
