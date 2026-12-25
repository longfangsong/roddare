# ADR 0013: The cluster is IPv4/IPv6 dual-stack

Status: Accepted, 2026-12-22

Terms in **bold** are defined in `CONTEXT.md`. Builds on ADR 0006's per-**Machine** subnets, ADR 0007's DNAT **Machine ports**, ADR 0008's bridge-gateway access, and ADR 0012's single `inet roddare` nftables table.

## Context

Everything the cluster does on the network is IPv4-only: each **Machine** gets `10.<index>.0.0/24`, **Instances** get IPv4 bridge addresses, the in-Machine DNS responder answers only A records, **Machine ports** match `meta nfproto ipv4`, the **Coordinator**'s internal listener binds only `10.<index>.0.1`, and a **Machine** reports one LAN address (IPv4 when the network gives it both). The ingress gateway already listens dual-stack.

The operator runs the cluster on one LAN and can guarantee every **Machine** a fixed IPv4 address and a stable IPv6 address (a ULA or a global unicast address), with no ISP prefix churn during operation. IPv6-only clusters are not required yet.

Alternatives considered:

- **IPv6-only first / IPv4-only forever**: an IPv6-only cluster would need every control-plane and client default reworked; staying IPv4-only leaves the gateway's IPv6 listeners and modern clients unreachable end-to-end.
- **Overlay/tunnel for IPv6**: rejected for the same reason as ADR 0006 — kernel routing and static routes already fit a handful of **Machines** on one network.
- **NAT46/translation so IPv4-only programs answer IPv6 clients**: rejected; roddare forwards, it does not proxy. A **Service** that wants IPv6 clients listens on IPv6.
- **roddare configuring a ULA host address on every Machine's LAN interface**: would remove dependence on the operator's IPv6 prefix, but breaks the rule that roddare does not configure a **Machine**'s LAN addresses (it never configures IPv4 either) and would assume one L2 segment. Rejected in favour of operator-provided stable LAN addresses.
- **Link-local next hops to survive prefix renumbering**: needs an interface per route and only works on-link; deferred with LAN-address drift.

## Decision

**Every layer is dual-stack and always on; IPv4 and IPv6 coexist.** There is no per-**Service** or per-cluster switch and no translation.

1. **Machine LAN addresses.** A **Machine** has an IPv4 **LAN address** and an IPv6 **LAN address**, provided and kept stable by the operator; roddare detects and reports them but does not configure them. The Keeper detects both once at startup. IPv6 detection picks the interface by route lookup, ignores link-local, temporary, tentative and deprecated addresses, prefers a ULA, and falls back to global unicast. A **Machine** without an IPv6 **LAN address** still joins and degrades to IPv4-only; a **Machine** without IPv4 is not supported.
2. **Cluster IPv6 address space.** **Machine** `index` owns `fe00:<index>::/64`, mirroring `10.<index>.0.0/24`. The index is written as its decimal digits so the two read alike: **Machine** 10 owns `fe00:10::/64`, whose second hextet is 0x10. The bridge gateway is `fe00:<index>::1`; **Instances** are allocated `::2` upward (using the same host number as their IPv4 address) and persisted in the allocation file alongside IPv4. A degraded IPv4-only **Machine** allocates no IPv6 address and emits no AAAA records. The prefix is deliberately outside `fd00::/8`: operator LANs are commonly numbered out of `fd00::/8`, and a cluster subnet inside it would overlap the LAN it routes over. `fe00:<index>::/64` sits inside `fe00::/9` (reserved by IANA, so no conflict with link-local `fe80::/10` or site-local `fec0::/10`).
3. **Routing and NAT66.** Peer routes install both families: IPv4 `10.<index>.0.0/24` via the peer's IPv4 **LAN address**, and IPv6 `fe00:<index>::/64` via the peer's IPv6 **LAN address** when both sides have one. IPv6 forwarding is enabled. Outbound IPv6 is masqueraded in `postrouting` (NAT66), excluding every peer's cluster prefix, symmetric with IPv4 NAT. DNS reachability rules accept both families on the bridge subnet. `rp_filter` remains IPv4-only (IPv6 has no equivalent).
4. **DNS.** The in-Machine responder listens on both bridge gateways (port 53, UDP and TCP) and answers A and AAAA: A from the Instance's IPv4 address, AAAA from its IPv6 address when present. `TYPE_ANY` returns both. A name whose Instance has no IPv6 gets NOERROR with no AAAA (the client falls back to A). `resolv.conf` still names only the IPv4 bridge gateway; the transport family is independent of the record type. `coordinator.roddare` resolves to both bridge gateways.
5. **Machine ports.** Every **Machine port** gets rules for both families: `Any` matches `meta nfproto ipv4/ipv6 fib daddr type local` and DNATs to the Instance's matching address; `Loopback` matches `127.0.0.1` only. `::1` is never forwarded, for `Any` neither: Linux takes no packet for `::1` from another interface and has no `route_localnet` for IPv6, so the Instance's reply would be dropped. A client that tries `::1` is refused at once, and the CLI refuses `[::1]:PORT`. An Instance without IPv6 has no IPv6 port rule.
6. **Coordinator.** The internal listener binds both bridge gateways on port 7777. The external listener default stays `127.0.0.1:7777`; `--listen [::]:7777` (or any unspecified IPv6) binds dual-stack; on the wildcard-plus-7777 path the external listener binds both loopbacks and both **LAN addresses**, leaving the bridge gateways to the internal listener. The trust boundary recognises any **Machine**'s IPv4 subnet, IPv6 cluster subnet, and reported **LAN addresses** of either family.
7. **Address drift deferred.** The operator guarantees stable addresses, so the Keeper does not re-detect them while running and the **Coordinator** does not re-bind its external listener. Periodic re-detection, listener re-binding and **Coordinator** address discovery are backlog.

## Consequences

- **No new dependency or daemon**, consistent with ADRs 0005/0006/0007/0012: `ip` and `nft` gain `ip -6` and `ip6` rules in the same chains.
- **`inet roddare` carries both families.** IPv4 rules keep `ip`/`meta nfproto ipv4`; IPv6 rules use `ip6`/`meta nfproto ipv6`, as ADR 0012 anticipated.
- **Degraded Machines are cleanly IPv4-only**: no IPv6 address, no AAAA, no IPv6 routes or ports, so a missing IPv6 **LAN address** never hands clients an unreachable AAAA.
- **The `10.x` and `fe00:x` spaces are reserved** for roddare, with the same collision caveat as ADR 0006 (two clusters on one LAN collide). Neither space is one an operator is likely to be using already, so the cluster subnets do not shadow LAN addresses.
- **External clients** still need to know the **Machine**'s current global IPv6 or IPv4 address; roddare never resolved names for clients outside the cluster.
- **IPv6-only clusters** and **LAN address drift** are recorded in `docs/backlog.md`.
