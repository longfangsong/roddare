"""Machines that are apart: each has a network and mounts of its own, and a cable
to a switch they share. What they send each other crosses that LAN, through the
routes and the firewall of both, as between two hosts.

    this host (HOST) ── switch (a network namespace) ──┬── m1, eth0
                                                       └── m2, eth0

They still share a kernel and a disk. The LAN leads nowhere else: a Machine has the
images it finds in RODDARE_E2E_IMAGES, or those `images` names, pulled beforehand.
"""

import subprocess
from typing import Dict, Sequence

import lib

SWITCH = "roddare-e2e-lan"
# A documentation range: neither the cluster's nor likely this host's.
HOST = "198.51.100.254"
IPV4 = {"m1": "198.51.100.1", "m2": "198.51.100.2"}
IPV6 = {"m1": "fd00:e2e::1", "m2": "fd00:e2e::2"}

# /run holds runc's records, the bundles and the named network namespaces. /sys
# shows the network of whoever mounted it; the cgroups below it stay the same ones.
OWN_MOUNTS = """set -e
mount -t tmpfs tmpfs /run
mkdir /run/cgroup
mount --rbind /sys/fs/cgroup /run/cgroup
mount -t sysfs sysfs /sys
mount --rbind /run/cgroup /sys/fs/cgroup
echo ready
exec sleep infinity"""

_holders: Dict[str, subprocess.Popen] = {}


def _ip(*args: str) -> None:
    lib.run_on("", "ip", *args)


def _on_switch(*args: str) -> None:
    _ip("-n", SWITCH, *args)


def _remove() -> None:
    # After the cleanup of lib, which still has to get into the Machines. A
    # namespace goes with the last process in it, and its interfaces with it.
    for name in list(_holders):
        _remove_machine(name)
    _remove_lan()


def _remove_machine(name: str) -> None:
    holder = _holders.pop(name)
    holder.kill()
    holder.wait()


def _remove_lan() -> None:
    # The kernel takes its time to remove a namespace, and the names of the cables
    # would be taken until then.
    lib.run_on("", "ip", "link", "del", "rde2e-host", check=False)
    lib.run_on("", "ip", "netns", "del", SWITCH, check=False)


def _plug_in(name: str) -> str:
    """Connect a new cable to the switch; returns the name of its other end."""
    end = f"rde2e-{name}"
    _ip("link", "add", end, "type", "veth", "peer", "name", name, "netns", SWITCH)
    _on_switch("link", "set", name, "master", "switch", "up")
    return end


def _add_machine(name: str) -> None:
    holder = subprocess.Popen(
        ["unshare", "--net", "--mount", "--propagation", "private", "sh", "-c", OWN_MOUNTS],
        stdout=subprocess.PIPE,
        text=True,
        # Ctrl-C and `timeout` signal the whole group, and without the holder there
        # is no way in to remove the Instances.
        start_new_session=True,
    )
    _holders[name] = holder
    if holder.stdout.readline() != "ready\n":
        lib.fail(f"could not set up Machine {name}")
    lib.ENTER[name] = ["nsenter", "--target", str(holder.pid), "--net", "--mount"]
    _ip("link", "set", _plug_in(name), "netns", str(holder.pid), "name", "eth0")
    lib.run_on(name, "sh", "-ec", "echo 0 > /proc/sys/net/ipv6/conf/all/disable_ipv6")
    for args in (
        ["link", "set", "lo", "up"],
        ["link", "set", "eth0", "up"],
        ["addr", "add", f"{IPV4[name]}/24", "dev", "eth0"],
        ["addr", "add", f"{IPV6[name]}/64", "dev", "eth0", "nodad"],
        ["route", "add", "default", "via", HOST],
    ):
        lib.run_on(name, "ip", *args)


def boot(images: Sequence[str]) -> Dict[str, subprocess.Popen]:
    """Boot the Coordinator on m1 and join m2, each a Machine of its own. Returns
    their processes."""
    # A scenario that was killed may have left it.
    _remove_lan()
    lib.AFTER_CLEANUP.append(_remove)
    _ip("netns", "add", SWITCH)
    _on_switch("link", "add", "switch", "type", "bridge")
    _on_switch("link", "set", "switch", "up")
    end = _plug_in("host")
    _ip("addr", "add", f"{HOST}/24", "dev", end)
    _ip("link", "set", end, "up")
    for name in IPV4:
        _add_machine(name)
        store = lib.prepare_state_dir(name) / "images"
        if not lib.IMAGE_SEED:
            for image in images:
                lib.run_on("", str(lib.BIN), "image", "pull", image, "--store", str(store))

    lib.LISTEN = f"{IPV4['m1']}:{lib.PORT}"
    lib.COORD = f"http://{lib.LISTEN}"
    m1 = lib.start_init()
    m2 = lib.join_machine("m2")
    for name in IPV4:
        lib.retry(15, f"{name} has its LAN address", lambda: lib.lan_ipv4(name) == IPV4[name])
    return {"m1": m1, "m2": m2}


def unplug(name: str) -> None:
    """Pull a Machine's cable out of the switch."""
    _on_switch("link", "set", name, "down")


def plug_back(name: str) -> None:
    _on_switch("link", "set", name, "up")


def move(name: str, ipv4: str) -> None:
    """Give a Machine another address on the LAN. Its Keeper only looks when it starts."""
    lib.run_on(name, "ip", "addr", "del", f"{IPV4[name]}/24", "dev", "eth0")
    IPV4[name] = ipv4
    lib.run_on(name, "ip", "addr", "add", f"{ipv4}/24", "dev", "eth0")
    lib.run_on(name, "ip", "route", "replace", "default", "via", HOST)
    # The others would find it at the old one until their neighbour entry expires.
    for other in IPV4:
        lib.run_on(other, "ip", "neigh", "flush", "dev", "eth0")


def reboot(name: str, keeper: subprocess.Popen) -> None:
    """Take away what a Machine loses when it restarts: every process, its network and
    /run. Its disk stays. Nothing starts the Keeper again."""
    keeper.kill()
    keeper.wait()
    for service in lib.runc("list", "--quiet", machine=name).stdout.split():
        lib.runc("delete", "--force", service, machine=name)
    _on_switch("link", "del", name)
    _remove_machine(name)
    _add_machine(name)
