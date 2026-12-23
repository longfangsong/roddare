# ADR 0006: Cross-Machine data plane via per-Machine subnets and static routes

Status: Accepted, 2026-12-14

Terms in **bold** are defined in `CONTEXT.md`. Completes the data-plane half of ADR 0005's DNS design; revises ADR 0005's claim that returning Machine IPs is sufficient.

## Context

ADR 0005 replaced Docker with an embedded runtime and promised that a per-Machine DNS proxy would let **Services** reach each other by name across **Machines**. The DNS half works: the Coordinator can hand every Keeper the full cluster mapping. The data-plane half did not exist.

Two failures surfaced when this was tested against real containers on two Machines:

1. **Machine IPs are not reachable from inside a Machine.** A container's listening port exists only in its own network namespace, bound to its bridge address (`10.200.0.x`). Nothing listens on the Machine's LAN IP at that port, so `web.roddare → 192.168.139.99:80` is refused even when `web` runs on the *same* Machine as the caller.
2. **Bridge subnets were identical on every Machine.** With all Machines using `10.200.0.0/24`, container addresses are not cluster-unique, and no route can distinguish m1's `10.200.0.5` from m2's.

The alternatives considered:

- **Overlay mesh (WireGuard/VXLAN)**: works, but adds a daemon, a failure mode, and concepts an operator must understand. Rejected: roddare sits between Docker Compose and Kubernetes, and this is the Kubernetes CNI end of that spectrum.
- **L7 proxy / service mesh**: pushes a networking problem into the application layer, requires per-port forwarding rules and a cross-Machine data channel. Rejected for the same reason, plus it makes every connection depend on a roddare process being up.
- **Same-Machine only, document cross-Machine as the operator's job**: contradicts stories 54/55, which are the reason the embedded runtime exists at all.

## Decision

**Every Machine gets its own /24 from `10.<index>.0/24`, and Keepers install static routes to each other's subnets over the LAN.** No overlay, no tunnel, no proxy in the data path.

1. **Subnet index assignment.** The Coordinator assigns each **Machine** a unique index (1–254) when it joins, persisted on its `MachineRecord`. Index 1 → `10.1.0.0/24`, index 2 → `10.2.0.0/24`. The index is stable for the Machine's lifetime; a rejoining Keeper keeps its index. Only a **Coordinator** rebuilt without its state can hand out other indices; a Keeper whose index changed moves its bridge and DNS responder and replaces the **Instances** whose addresses are on the old subnet, because those addresses route nowhere.
2. **Container addresses are cluster-unique.** Because subnets do not overlap, an Instance's bridge IP identifies one Service cluster-wide. DNS entries map `service → container bridge IP`, not Machine IP. Each Keeper reports its Instances' bridge IPs in the heartbeat; the Coordinator builds the mapping from those.
3. **Routes travel on the heartbeat.** The heartbeat response carries every other Machine as `(index, lan_ip)`. On receipt the Keeper ensures `ip route add 10.<N>.0/24 via <lan-ip>` and writes the peer subnets into the exclusion of its MASQUERADE rule, so cross-Machine traffic is routed rather than NATed.
4. **`rp_filter` is loose (2).** Cross-Machine paths are asymmetric from a single Machine's point of view; strict reverse-path filtering drops the return packets.
5. **Outbound NAT still applies** to destinations outside every cluster subnet, so Instances reach the internet as before.

Validated end-to-end on two Machines before landing: a listener container on m2 answered `hello-from-m2` to a curl from m1's host and from m1's container network, and vice versa, using only `ip route` and the firewall rules.

## Consequences

- **Zero new dependencies and zero new daemons.** The data plane is kernel routing plus one firewall rule per Machine, all observable with standard tools.
- **Container-to-container traffic is L3-direct.** No proxy hop, no encryption, no MTU tuning. Traffic between Machines crosses the LAN in the clear — acceptable for a single trusted operator on one network (PRD), and the reason an overlay was not chosen.
- **The `10.x.0.0/16` space is reserved for roddare.** An operator whose LAN already uses part of it will see conflicts; this is documented rather than configurable, matching the existing stance on bridge subnets. 254 Machines is the ceiling, far beyond the PRD's ~10.
- **Routes are refreshed every heartbeat**, so a Machine whose LAN IP changes (DHCP) self-heals within seconds while it is alive. A Machine that leaves permanently leaves a black-hole route behind; removing routes for departed Machines is future work, since Machines cannot be removed from the cluster yet.
- **DNS entries now carry container IPs**, which makes the planned in-netns DNS proxy a plain A-record responder: no translation, no forwarding logic beyond upstream passthrough.
- Revisit if clusters ever need to span networks (PRD puts that out of scope) or if encryption between Machines becomes a requirement — at that point an overlay wins back the simplicity argument it lost here.