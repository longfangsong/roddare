# ADR 0007: Machine ports are DNAT rules on the Machine

Status: Accepted, 2026-12-16

Terms in **bold** are defined in `CONTEXT.md`. Implements PRD 0002; sits on top of ADR 0006's per-Machine subnets.

## Context

PRD 0002 has a **Service** declare **Machine ports**: ports on the **Machine** that runs it, forwarded to its **Instance**, so a client outside the cluster can reach it. ADR 0006 gave every **Instance** a cluster-unique address on its **Machine**'s `10.<index>.0/24`, reachable from other **Machines** — but nothing listens on a **Machine**'s **LAN address**, and the LAN's router knows nothing of `10.<index>.0.0/24`. Something on the **Machine** has to accept the connection and hand it to the **Instance**.

The alternatives considered:

- **A userland listener per port** (what `docker-proxy` does for loopback): a roddare process holding a socket and splicing bytes. Works, but every connection then depends on that process staying up, and it is a copy of the data in userspace for a job the kernel already does.
- **Publishing on every Machine** (a Kubernetes NodePort): needs the port open on **Machines** that do not run the **Service**, plus a way to reach the one that does. PRD 0002 decided against it: a **Machine port** exists only on the **Machine** running the **Service**.
- **iptables DNAT** (chosen): the kernel rewrites the destination to the **Instance**'s bridge address and routes it; conntrack reverses it on the way back. This is what Docker itself does for a published port, and what the rest of `infra::network` already does for NAT.

## Decision

**A Machine port is a DNAT rule in the Machine's `nat` table**, installed and removed by the **Keeper**, tagged with an iptables comment naming the **Service** and the port.

1. **Bound to every address (`Any`)**: one rule in `PREROUTING` matching `-m addrtype --dst-type LOCAL` and the port, and the same rule in `OUTPUT`. `PREROUTING` catches clients on the LAN; a connection the **Machine** itself makes to its own **LAN address** never traverses `PREROUTING`, so `OUTPUT` is needed for the story that the **Machine** is just another client on the LAN.
2. **Bound to loopback (`Loopback`)**: only the `OUTPUT` rule, matching `-d 127.0.0.1`. That is what keeps the LAN out — traffic from the LAN arrives with the **Machine**'s **LAN address** as its destination and is left alone.
3. **Loopback needs two supporting settings**, both set once at bridge setup: `net.ipv4.conf.roddare0.route_localnet=1`, so the **Instance**'s reply addressed to `127.0.0.1` is not dropped as a martian on arrival, and a `POSTROUTING` rule `-s 127.0.0.0/8 ! -d 127.0.0.0/8 -j MASQUERADE`, so the **Instance** does not see a packet from `127.0.0.1` on its `eth0` (it would drop that too). Both are what Docker does for `-p 127.0.0.1:…`.
4. **The rules are applied only while the Instance has an address.** The Keeper derives the set of forwarded ports from its assignment plus the network allocations on disk, and touches iptables only when that set changes. While an image is pulling, or after an **Instance** is removed, no rule exists — the client gets connection refused, not a black hole. While an **Instance** is exited or restarting its rule stays, pointing at a namespace with no listener: still refused, and it answers again as soon as the **Instance** runs.
5. **Per-Machine numbering.** A port is claimed by its number and protocol on one **Machine**; the same number on another **Machine** is a different **Machine port**. Two **Services** on one **Machine** claiming the same number and protocol conflict, and placement keeps the later one off that **Machine** until the port is free; a conflict knowable at submission (both pinned to that **Machine**) is refused there.
6. **The Service's own port number is the Machine port number.** No mapping between two numbers, matching PRD 0002.

## Consequences

- **No new dependency and no new daemon**, consistent with ADR 0005/0006: `iptables` is already the tool `infra::network` uses, and `iptables -t nat -S` shows exactly what roddare did, comments included.
- **Traffic is forwarded by the kernel**, so a **Machine port** costs nothing per connection and cannot become slower than the bridge itself.
- **The rules are host state, not roddare state.** A reboot or a flushed `nat` table loses them; the Keeper re-adds them on the next reconcile pass because it compares the set it wants against the set it last applied.
- **A stale rule can outlive a crash** between add and remove; it is cleaned up on the next reconcile, and `roddare-<service>-<proto>-<port>` comments make orphans findable by hand.
- **IPv6 is not handled** (PRD 0002 puts it out of scope): the rules are IPv4 only, like the rest of the network layer today.
- Revisit if a userland proxy is ever needed for a reason the kernel cannot serve (e.g. per-connection policy), or when the `ip`/`iptables` shell-outs are replaced under issue #5.
