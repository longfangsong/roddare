"""An image that runs one of the release binaries: put into a Machine's image
store the way the published image is built, on top of a rootfs the binary can
run in."""

import hashlib
import json
import shutil
from pathlib import Path
from typing import Sequence

import cluster
import harness

# The rootfs the release binaries need: glibc, as the published images have.
BASE_IMAGE = "debian:trixie-slim"


def install(state_dir: Path, name: str, binary: Path, cmd: Sequence[str] = ()) -> None:
    """Put `binary` into a Machine's image store as `name:e2e`.

    The store's directory is named after a digest of `name`, so several of these
    images can live in one store.
    """
    if not binary.exists():
        harness.fail(f"binary missing at {binary}; run cargo build --release --workspace")
    store = state_dir / "images"
    pulled = harness.run(
        [str(cluster.BIN), "image", "pull", BASE_IMAGE, "--store", str(store)]
    ).stdout.strip()
    digest = hashlib.sha256(name.encode()).hexdigest()[:12]
    image = store / f"sha256-{digest}"
    if image.exists():
        shutil.rmtree(image)
    shutil.copytree(Path(pulled).parent, image)
    target = image / "rootfs" / "usr" / "local" / "bin" / name
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(binary, target)
    (image / "config.blob").write_text(
        json.dumps(
            {
                "config": {
                    "Entrypoint": [f"/usr/local/bin/{name}"],
                    "Cmd": list(cmd),
                    "Env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"],
                }
            }
        )
    )
    (image / "roddare.reference").write_text(f"docker.io/library/{name}:e2e")
