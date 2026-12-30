"""How a scenario runs the certificate Service: the image it runs from, the
configuration it is given, and waiting for what it writes."""

import json
import os
from pathlib import Path
from typing import List, Optional

import binary_image
import cluster
import harness
import services

# The image the scenario runs the certificate Service from. A tag of its own,
# so that the store's marker cannot be mistaken for a real image.
IMAGE = "roddare-certs:e2e"
BIN = Path(os.environ.get("RODDARE_CERTS_BIN") or harness.REPO / "target" / "release" / "roddare-certs")
STORE_DIR = "certs"


def install_image(state_dir: Path) -> None:
    """Put the release binary into a Machine's image store as `IMAGE`."""
    binary_image.install(
        state_dir, "roddare-certs", BIN, ["--config", "/etc/roddare-certs/config.yaml"]
    )


def run(
    *,
    on: str,
    directory_url: str,
    ca_cert: Path,
    certificates: List[dict],
    token_secret: Optional[str] = None,
    challenge: str = "http-01",
    dns_present: Optional[List[str]] = None,
    dns_cleanup: Optional[List[str]] = None,
    extra: Optional[List[str]] = None,
) -> None:
    """Declare the certificate Service with a Volume of its own at
    /var/lib/roddare-certs, and the given `certificates` entries."""
    config = harness.WORK / "certs.yaml"
    lines = [
        "acme:",
        "  email: ops@example.com",
        f"  challenge: {challenge}",
        "  storage_dir: /var/lib/roddare-certs",
        f"  directory_url: {directory_url}",
        "  root_cert: /etc/roddare-certs/ca.pem",
    ]
    if dns_present and dns_cleanup:
        lines += [
            "  dns_provider:",
            "    type: exec",
            f"    present: {json.dumps(dns_present)}",
            f"    cleanup: {json.dumps(dns_cleanup)}",
        ]
    if token_secret:
        lines += ["api:", "  token_env: CERTS_TOKEN"]
    if certificates:
        lines.append("certificates:")
        for certificate in certificates:
            lines.append(f"  - host: {certificate['host']}")
            lines.append(f"    secret: {certificate['secret']}")
    else:
        lines.append("certificates: []")
    config.write_text("\n".join(lines) + "\n")

    options = [
        "--volume",
        f"{STORE_DIR}:/var/lib/roddare-certs",
        "--file",
        f"/etc/roddare-certs/config.yaml={config}",
        "--file",
        f"/etc/roddare-certs/ca.pem={ca_cert}",
    ]
    if token_secret:
        options += ["--env-secret", f"CERTS_TOKEN={token_secret}"]
    options += extra or []
    services.run("certs", *options, image=IMAGE, on=on)


def wait_secret(name: str, timeout_secs: float = 90) -> None:
    """Wait until a Secret is there: written by the certificate Service."""
    harness.retry(
        timeout_secs,
        f"the Secret {name} is written",
        lambda: cluster.roddare("secret", "show", name, check=False).returncode == 0,
    )


def api(
    address: str,
    path: str,
    token: Optional[str] = None,
    etag: Optional[str] = None,
    port: int = 80,
) -> "tuple[int, dict, str]":
    """One request to the certificate API: the status, the headers (lower case)
    and the body."""
    import http.client

    headers = {}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if etag:
        headers["If-None-Match"] = etag
    connection = http.client.HTTPConnection(address, port, timeout=60)
    try:
        connection.request("GET", path, headers=headers)
        response = connection.getresponse()
        body = response.read().decode()
        return response.status, {k.lower(): v for k, v in response.getheaders()}, body
    finally:
        connection.close()
