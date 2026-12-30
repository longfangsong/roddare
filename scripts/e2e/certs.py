"""How a scenario runs the certificate Service: the image it runs from, the
configuration it is given, and waiting for what it writes."""

import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import List, Optional

import cluster
import harness
import services

# The image the scenario runs the certificate Service from. A tag of its own,
# so that the store's marker cannot be mistaken for a real image.
IMAGE = "roddare-certs:e2e"
MARKER = "docker.io/library/roddare-certs:e2e"
BIN = Path(os.environ.get("RODDARE_CERTS_BIN") or harness.REPO / "target" / "release" / "roddare-certs")
# The rootfs the release binary needs: glibc, as the published image has.
BASE_IMAGE = "debian:trixie-slim"
STORE_DIR = "certs"


def install_image(state_dir: Path) -> None:
    """Put the release binary into a Machine's image store as `IMAGE`, on top of
    a rootfs it can run in, the way the published image is built."""
    if not BIN.exists():
        harness.fail(f"certs binary missing at {BIN}; run cargo build --release -p roddare-certs")
    store = state_dir / "images"
    pulled = harness.run(
        [str(cluster.BIN), "image", "pull", BASE_IMAGE, "--store", str(store)]
    ).stdout.strip()
    image = store / "sha256-00000000ce27"
    if image.exists():
        shutil.rmtree(image)
    shutil.copytree(Path(pulled).parent, image)
    binary = image / "rootfs" / "usr" / "local" / "bin" / "roddare-certs"
    binary.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(BIN, binary)
    (image / "config.blob").write_text(
        json.dumps(
            {
                "config": {
                    "Entrypoint": ["/usr/local/bin/roddare-certs"],
                    "Cmd": ["--config", "/etc/roddare-certs/config.yaml"],
                    "Env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"],
                }
            }
        )
    )
    (image / "roddare.reference").write_text(MARKER)


def run(
    *,
    on: str,
    directory_url: str,
    ca_cert: Path,
    certificates: List[dict],
    token_secret: Optional[str] = None,
    extra: Optional[List[str]] = None,
) -> None:
    """Declare the certificate Service with a Volume of its own at
    /var/lib/roddare-certs, and the given `certificates` entries."""
    config = harness.WORK / "certs.yaml"
    lines = [
        "acme:",
        "  email: ops@example.com",
        "  challenge: http-01",
        "  storage_dir: /var/lib/roddare-certs",
        f"  directory_url: {directory_url}",
        "  root_cert: /etc/roddare-certs/ca.pem",
    ]
    if token_secret:
        lines += ["api:", "  token_env: CERTS_TOKEN"]
    lines.append("certificates:")
    for certificate in certificates:
        lines.append(f"  - host: {certificate['host']}")
        lines.append(f"    secret: {certificate['secret']}")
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
    connection = http.client.HTTPConnection(address, port, timeout=10)
    try:
        connection.request("GET", path, headers=headers)
        response = connection.getresponse()
        body = response.read().decode()
        return response.status, {k.lower(): v for k, v in response.getheaders()}, body
    finally:
        connection.close()
