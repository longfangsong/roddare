"""A tiny ACME server (RFC 8555) with a CA of its own, for the certificate
Service's scenarios.

It does not verify JWS signatures: it reads the payload and issues what is asked
for, after checking the HTTP-01 challenge over HTTP the way a CA does. The CA
signs with openssl, so the certificate a Service ends up holding is a real one
that a TLS client can verify.
"""

import base64
import http.client
import http.server
import json
import secrets
import socket
import ssl
import threading
from pathlib import Path
from typing import Dict, List, Optional, Tuple

import harness


class Ca:
    """A CA of the scenario's own: its certificate is what the Services trust."""

    def __init__(self, directory: Path):
        self.dir = directory
        self.dir.mkdir(parents=True, exist_ok=True)
        self.key = self.dir / "ca.key"
        self.cert = self.dir / "ca.crt"
        harness.run(
            [
                "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                "-keyout", str(self.key), "-out", str(self.cert),
                "-days", "30", "-subj", "/CN=roddare e2e CA",
                "-addext", "basicConstraints=critical,CA:TRUE",
                "-addext", "keyUsage=critical,keyCertSign,cRLSign",
                "-addext", "subjectKeyIdentifier=hash",
            ]
        )

    def server_cert(self, address: str) -> Tuple[Path, Path]:
        """A certificate for the ACME server itself, at `address`."""
        key = self.dir / "server.key"
        csr = self.dir / "server.csr"
        cert = self.dir / "server.crt"
        harness.run(
            [
                "openssl", "req", "-newkey", "rsa:2048", "-nodes",
                "-keyout", str(key), "-out", str(csr),
                "-subj", f"/CN={address}",
            ]
        )
        self._sign(csr, cert, f"subjectAltName=IP:{address}")
        return cert, key

    def issue(self, csr_der: bytes, host: str) -> str:
        """The certificate chain for one CSR, as a CA hands it out."""
        csr = self.dir / f"{host}.csr"
        csr.write_bytes(csr_der)
        leaf = self.dir / f"{host}.crt"
        self._sign(csr, leaf, f"subjectAltName=DNS:{host}", inform="DER")
        return leaf.read_text() + self.cert.read_text()

    def _sign(self, csr: Path, out: Path, extensions: str, inform: str = "PEM") -> None:
        ext = self.dir / "extensions.cnf"
        ext.write_text(
            f"{extensions}\nbasicConstraints=CA:FALSE\n"
            "keyUsage=digitalSignature,keyEncipherment\n"
            "extendedKeyUsage=serverAuth\n"
            "subjectKeyIdentifier=hash\n"
            "authorityKeyIdentifier=keyid:always\n"
        )
        harness.run(
            [
                "openssl", "x509", "-req", "-in", str(csr), "-inform", inform,
                "-CA", str(self.cert), "-CAkey", str(self.key), "-CAcreateserial",
                "-out", str(out), "-days", "30", "-extfile", str(ext),
            ]
        )


class AcmeServer:
    """The ACME endpoints the certificate Service talks to, over HTTPS."""

    def __init__(self, ca: Ca, listen: str, advertise: str):
        self.ca = ca
        self.listen = listen
        # The address the Service reaches the server at, which is what the URLs
        # in the directory name.
        self.advertise = advertise
        self.orders: Dict[int, dict] = {}
        self.next_id = 1
        self.lock = threading.Lock()
        # Where the HTTP-01 challenge is fetched from: the Instance's address.
        self.challenge: Optional[Tuple[str, int]] = None
        self.challenge_ready = threading.Event()
        # Where an exec DNS provider records the TXT values it published.
        self.dns_records: Optional[Path] = None
        self.server = None
        self.thread = None

    @property
    def base(self) -> str:
        return f"https://{self.advertise}:{self.port}"

    @property
    def directory_url(self) -> str:
        return f"{self.base}/directory"

    def start(self) -> None:
        cert, key = self.ca.server_cert(self.advertise)
        self.server = http.server.ThreadingHTTPServer((self.listen, 0), Handler)
        self.port = self.server.server_address[1]
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(str(cert), str(key))
        self.server.socket = context.wrap_socket(self.server.socket, server_side=True)
        self.server.acme = self
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def serve_challenges_at(self, address: str, port: int) -> None:
        """Where the CA fetches `/.well-known/acme-challenge/`."""
        self.challenge = (address, port)
        self.challenge_ready.set()

    def serve_dns_records_at(self, path: Path) -> None:
        """The file the exec DNS provider writes TXT records to."""
        self.dns_records = path

    # ---- the orders, authorizations and challenges --------------------------

    def new_order(self, hosts: List[str]) -> int:
        if len(hosts) != 1:
            raise ValueError("the certificate Service issues one host per order")
        with self.lock:
            id = self.next_id
            self.next_id += 1
            self.orders[id] = {
                "host": hosts[0],
                "status": "pending",
                "token": secrets.token_urlsafe(24),
                "certificate": None,
            }
        return id

    def order(self, id: int) -> dict:
        order = self.orders[id]
        json = {
            "status": order["status"],
            "identifiers": [{"type": "dns", "value": order["host"]}],
            "authorizations": [f"{self.base}/authz/{id}"],
            "finalize": f"{self.base}/finalize/{id}",
        }
        if order["certificate"]:
            json["certificate"] = f"{self.base}/cert/{id}"
        return json

    def authorization(self, id: int) -> dict:
        order = self.orders[id]
        return {
            "identifier": {"type": "dns", "value": order["host"]},
            "status": "valid" if order["status"] != "pending" else "pending",
            "challenges": [
                self.challenge_of(id, "http-01"),
                self.challenge_of(id, "dns-01"),
            ],
            "expires": "2030-01-01T00:00:00Z",
        }

    def challenge_of(self, id: int, kind: str = "http-01") -> dict:
        order = self.orders[id]
        valid = order["status"] != "pending"
        return {
            "type": kind,
            "url": f"{self.base}/challenge/{id}/{kind}",
            "token": order["token"],
            "status": "valid" if valid else "pending",
        }

    def validate(self, id: int, kind: str = "http-01") -> None:
        """Check the challenge the way a CA does, and answer whether it was met."""
        order = self.orders[id]
        if kind == "dns-01":
            self._validate_dns(order)
            return
        if not self.challenge_ready.wait(timeout=60):
            harness.fail("the scenario never said where the challenge is served")
        address, port = self.challenge
        token = order["token"]
        connection = http.client.HTTPConnection(address, port, timeout=5)
        try:
            connection.request(
                "GET",
                f"/.well-known/acme-challenge/{token}",
                headers={"Host": order["host"]},
            )
            response = connection.getresponse()
            body = response.read().decode()
        except OSError as e:
            body = f"{e}"
            response = None
        finally:
            connection.close()
        # The key authorization is the token, a dot, and the account key's
        # thumbprint; the thumbprint is the CA's to check, and this one does not.
        if response is None or response.status != 200 or not body.startswith(f"{token}."):
            order["status"] = "invalid"
            order["error"] = f"http-01 for {order['host']} was answered with {body!r}"
            return
        order["status"] = "ready"

    def _validate_dns(self, order: dict) -> None:
        """Check that the DNS provider published a TXT record for the host."""
        host = order["host"]
        domain = host[2:] if host.startswith("*.") else host
        record_name = f"_acme-challenge.{domain}"
        if self.dns_records is None:
            order["status"] = "invalid"
            order["error"] = f"dns-01 for {host}: no DNS records file was configured"
            return
        try:
            lines = self.dns_records.read_text().splitlines()
        except OSError:
            lines = []
        published = []
        for line in lines:
            fields = line.split(None, 1)
            if len(fields) == 2 and fields[0] == record_name and fields[1].strip():
                published.append(fields[1].strip())
        if not published:
            order["status"] = "invalid"
            order["error"] = f"dns-01 for {host}: no TXT record at {record_name}"
            return
        order["status"] = "ready"

    def finalize(self, id: int, csr: str) -> None:
        order = self.orders[id]
        der = base64.urlsafe_b64decode(csr + "=" * (-len(csr) % 4))
        order["certificate"] = self.ca.issue(der, order["host"])
        order["status"] = "valid"


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    @property
    def acme(self) -> AcmeServer:
        return self.server.acme

    def log_message(self, *args) -> None:
        pass

    def do_GET(self) -> None:
        if self.path == "/directory":
            base = self.acme.base
            self.reply(
                200,
                {
                    "newNonce": f"{base}/new-nonce",
                    "newAccount": f"{base}/new-account",
                    "newOrder": f"{base}/new-order",
                },
            )
        else:
            self.reply(404, {"type": "urn:ietf:params:acme:error:malformed"})

    def do_HEAD(self) -> None:
        if self.path == "/new-nonce":
            self.reply(200, None)
        else:
            self.reply(404, None)

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(length) if length else b""
        payload = json.loads(body).get("payload", "") if body else ""
        data = json.loads(decode(payload)) if payload else None
        path = self.path
        if path == "/new-account":
            self.reply(201, {"status": "valid"}, {"Location": f"{self.acme.base}/account/1"})
        elif path == "/new-order":
            hosts = [identifier["value"] for identifier in data["identifiers"]]
            id = self.acme.new_order(hosts)
            self.reply(201, self.acme.order(id), {"Location": f"{self.acme.base}/order/{id}"})
        elif path.startswith("/order/"):
            self.reply(200, self.acme.order(int(path.rsplit("/", 1)[1])))
        elif path.startswith("/authz/"):
            self.reply(200, self.acme.authorization(int(path.rsplit("/", 1)[1])))
        elif path.startswith("/challenge/"):
            parts = path.split("/")
            id = int(parts[2])
            kind = parts[3] if len(parts) > 3 else "http-01"
            self.acme.validate(id, kind)
            self.reply(200, self.acme.challenge_of(id, kind))
        elif path.startswith("/finalize/"):
            id = int(path.rsplit("/", 1)[1])
            self.acme.finalize(id, data["csr"])
            self.reply(200, self.acme.order(id))
        elif path.startswith("/cert/"):
            id = int(path.rsplit("/", 1)[1])
            self.reply(
                200,
                self.acme.orders[id]["certificate"],
                {"Content-Type": "application/pem-certificate-chain"},
            )
        else:
            self.reply(404, {"type": "urn:ietf:params:acme:error:malformed"})

    def reply(self, status: int, body, headers: Optional[Dict[str, str]] = None) -> None:
        if isinstance(body, dict):
            body = json.dumps(body)
            content_type = "application/json"
        else:
            content_type = None
        data = body.encode() if isinstance(body, str) else b""
        self.send_response(status)
        if content_type:
            self.send_header("Content-Type", content_type)
        self.send_header("Replay-Nonce", secrets.token_urlsafe(16))
        self.send_header("Content-Length", str(len(data)))
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        if data and self.command != "HEAD":
            self.wfile.write(data)


def decode(payload: str) -> bytes:
    """The JSON of one JWS payload."""
    return base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4))
