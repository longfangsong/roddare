# ADR 0008: In-cluster API access via the bridge gateway and source-IP trust

Status: Accepted, 2026-12-17

Terms in **bold** are defined in `CONTEXT.md`.

## Context

PRD 0003 promises that every **Container Service** reaches the **Coordinator** by a reserved cluster-internal name, wherever the **Coordinator** runs, with no **Machine port** and no **Access key**. It also promises that **Services** inside the cluster are trusted while entry points from outside require an **Access key**, and that an official Rust SDK covers the cluster operations the command line can do.

The existing network (ADR 0006) gives each **Machine** a `/24` and static routes between them, and NAT excludes cluster subnets so source addresses survive across **Machines**. The **Coordinator** currently binds one operator-chosen address (default `127.0.0.1:7777`); **Keepers** talk to it from the **Machine** host network using a static URL; the per-**Machine** DNS responder answers only **Service** names from heartbeat data. There are no **Access keys**, no TLS, no SDK, and no **Event** history yet.

Alternatives considered:

- **A forwarding proxy in each Keeper**: resolves the name to the local bridge gateway, then proxies to the **Coordinator**. Rejected: the **Coordinator** would see the **Machine**'s address, not the caller's, and every connection would gain a hop that depends on a Keeper being up.
- **Resolve the reserved name to the Coordinator Machine's LAN address**: rejected because traffic from an **Instance** to a destination outside every cluster subnet is MASQUERADEd, losing the source IP, and the LAN address is not a cluster-internal destination.
- **A separate cluster-wide virtual IP or overlay**: rejected for the same reasons as ADR 0006: another moving part for a problem kernel routing already solves.
- **Encrypt everything by default**: rejected as unnecessary friction for a single trusted operator on one network; TLS stays optional for outside entry points.

## Decision

1. **Reserved name and target.** The reserved cluster-internal name is `coordinator` (`coordinator.roddare`, bare `coordinator` through the `search roddare` suffix). The **Coordinator**'s Machine's bridge gateway `10.<index>.0.1` is added to every heartbeat's `dns_entries`. Because a bridge gateway belongs to a **Machine**'s subnet, it is reachable from every other **Machine** through the existing static routes, and traffic to it is not NATed. A **Service** named `coordinator` is rejected.
2. **Two listeners.** The **Coordinator** always serves a plain-HTTP internal listener on its own bridge gateway `10.<index>.0.1:7777`, independent of the operator's external `--listen` choice. The external listener keeps the existing default `127.0.0.1:7777`. If `--listen` is a wildcard on port 7777, it binds loopback and the **Machine**'s LAN address so the bridge gateway stays on the internal listener. TLS is optional on the external listener with an operator-provided certificate and key.
3. **Trust boundary.** A request is inside the cluster when its source IP is in any **Machine**'s cluster subnet (`10.<index>.0.0/24`) or equals an already-joined **Machine**'s reported LAN address. In-cluster requests need no **Access key**; every other source (loopback, LAN, outside) must present `Authorization: Bearer <key>`. A **Machine** joins with an **Access key**; its later heartbeats are recognized by its LAN address. Loopback is deliberately outside, so a local command line still authenticates; a reported LAN address that is loopback or link-local is ignored. The **Keeper** that shares the **Coordinator**'s process connects over loopback too, and authenticates with a key generated in memory at every start, so revoking an **Access key** never cuts it off.
4. **Access keys.** **Access keys** live in the **Desired state** as a name and a SHA-256 hash; the plaintext key is shown once at creation. `roddare init` creates an initial `default` key and prints it. Every key grants full power and revocation is immediate.
5. **SDK and wire types.** The repository becomes a Cargo workspace with `crates/roddare-sdk`, a public asynchronous client and wire types with no server dependencies. The **Coordinator** reuses the SDK's wire types and the command line calls the SDK, so the two cannot drift apart. The SDK defaults to `http://coordinator.roddare:7777` with no key; outside callers configure an address, an **Access key**, and optionally a certificate.
6. **Coordinator movement.** No discovery mechanism is added. The reserved name is derived from whichever **Machine** currently runs the **Coordinator** and is resent on every heartbeat, so when the **Coordinator** is rebuilt elsewhere and **Keepers** reach it, the name follows within the DNS TTL.

## Consequences

- The reserved name works on every **Machine** without a **Machine port** or an **Access key**, and **Keepers** remain the only party that initiates connections (ADR 0001).
- Internal traffic stays plain HTTP, consistent with ADR 0006's trusted-LAN assumption; outside traffic can be encrypted when the operator supplies a certificate.
- The **Coordinator** needs to know its own **Machine** name (`init --name`) to find its subnet index and bind the internal listener; the listener starts once that **Machine** has joined and its bridge exists.
- A **Machine**'s LAN address changing (DHCP) makes its heartbeats look external until it re-authenticates with its **Access key**; the Keeper retries with the key on rejection.
- The **Desired state** file keeps each **Machine**'s last LAN address, so a restarted **Coordinator** recognizes its **Machines** before they have reported, also when the key they joined with was revoked. A **Machine** whose key was revoked and whose address changes has to join with a valid one.
- Because the trust boundary is source-IP based, an attacker able to spoof a cluster address on the LAN is inside. Acceptable for the single-trusted-operator model, and the reason outside entry points still require a key.
- **Events** and their attribution are not part of this decision; PRD 0001 story 78 keeps the eventual requirement.
