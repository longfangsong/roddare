"""This host, which the scenario runs on and changes as root."""

import atexit
import socket
import subprocess
import urllib.request
from pathlib import Path
from typing import Callable, Dict, List, Union


def ipv6_available() -> bool:
    """Whether this host can use IPv6 loopback (for dual-stack e2e checks)."""
    if not socket.has_ipv6:
        return False
    try:
        with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as server:
            server.bind(("::1", 0))
            server.listen(1)
            with socket.create_connection(("::1", server.getsockname()[1]), timeout=1):
                pass
        return True
    except OSError:
        return False


def fetch(url: str) -> bytes:
    with urllib.request.urlopen(url, timeout=2) as reply:
        return reply.read()


def can_read(uid: int, path: Path) -> bool:
    """Whether a user of this host can read a file, whatever protects it."""
    result = subprocess.run(["cat", str(path)], user=uid, group=uid, capture_output=True)
    return result.returncode == 0


def add_hosts(entries: Dict[str, Union[str, List[str]]]) -> Callable[[], None]:
    """Append host entries for the scenario and return a restore callback.

    E2E scenarios run as root (the Keeper needs it for bridges and nftables),
    so /etc/hosts is writable. The gateway process runs on the host, outside a
    cluster container, so this is how its cluster DNS names resolve to the
    Services' Instance addresses. A name may have several addresses.
    """
    path = Path("/etc/hosts")
    original = path.read_text()
    lines = [
        f"{address} {name}"
        for name, addresses in entries.items()
        for address in ([addresses] if isinstance(addresses, str) else addresses)
    ]
    path.write_text(original.rstrip() + "\n# roddare e2e gateway\n" + "\n".join(lines) + "\n")

    def restore() -> None:
        path.write_text(original)

    atexit.register(restore)
    return restore
