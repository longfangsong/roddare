# ADR 0014: A Service hands its Machine ports to the kernel through the Coordinator

Status: Accepted, 2026-12-28

Terms in **bold** are defined in `CONTEXT.md`.

## Context

The gateway (ADR 0009) forwards raw TCP and UDP routes in its own process, so every byte crosses the gateway **Instance** even when the route is only a port mapping. The **Machine ports** already use kernel DNAT (ADR 0007); letting a **Service** ask for its own **Machine port** to go straight to another **Service** would remove that hop without giving the gateway a special place in the core.

The alternatives considered:

- **A gateway-specific core option**: rejected because the gateway is an ordinary **Service** (PRD 0004).
- **A generic rules API exposing tables, interfaces or addresses**: rejected because a **Service** should say what it wants, not how the host carries it, and because an address names an **Instance** that moves.
- **An operator-declared forwarding field on every Service**: rejected because the gateway discovers routes in its own configuration and would need a second declaration to keep in step.
- **Only same-Machine targets**: rejected because a target **Service** may run anywhere; source NAT to the requesting **Instance**'s address lets replies return across **Machines** and keeps the target seeing the same source as through the requesting **Instance**.

## Decision

1. **A forwarding plan belongs to a Service.** It is a list of entries `(port, protocol) → (to_service, to_port)`. Every port must be one of the Service's declared **Machine ports**, so its protocol and bind come from that declaration; the target is a **Service** name and port, never an address.
2. **The Service submits its plan through the Coordinator.** `PUT /api/v1/forwarding` from a **Service**'s **Instance** needs no Access key and no Service name: the Coordinator identifies the **Service** by the source address of the request. `PUT /api/v1/services/{name}/forwarding` is the same for an authenticated outside caller. `DELETE` withdraws it. A plan is complete and replaces the previous one; a port left out goes back to the Service's own **Instance**.
3. **The plan is kept in the Desired state**, though it is not part of a declaration file and is not exported. It survives a Coordinator restart, travels to the owning **Machine**'s Keeper on the heartbeat, and is saved with the last assignment so the Keeper keeps following it while the Coordinator is down. Deleting a **Service** drops its own plan; removing a port from a declaration drops that entry. A plan that pointed at a deleted **Service** stays, so a **Service** of that name coming back makes it work again.
4. **The Keeper resolves the target and installs the rules.** It looks up the target **Service**'s current cluster DNS addresses; a target that is not running has none, so that port stays with the Service's own **Instance**. A matching **Machine port** DNATs straight to the target **Instance**, marks the packet, and a `forwarding` postrouting chain source-NATs it to the requesting **Instance**'s own address (both families when dual-stack). The existing masquerade rules leave marked packets alone. Rules change with the same whole-set transaction as every other **Machine port** (ADR 0012).
5. **It is an optimization, never required.** The requesting **Service** keeps its listener and its own forwarding path. If the Coordinator refuses the plan or cannot be reached, or the target has no address, traffic falls back to the Service itself. A plan is withdrawn when the **Service** or its port is removed; a Keeper restart and a Coordinator restart do not lose it.

## Consequences

- The gateway automatically hands its raw TCP and UDP routes to the cluster, with no configuration of its own; HTTP, HTTPS and HostSNI routes stay in the gateway because they read or terminate the protocol.
- Raw TCP and UDP offloaded ports cost no user-space copy and are not limited by the gateway process, while the gateway remains an ordinary **Service**.
- The kernel forwards to an **Instance** address, so a target that moves is followed on the next heartbeat; a target that stops falls back to the gateway's own path.
- The mark is roddare's own in the `inet roddare` table; host firewall marks outside its masked range are untouched. Cross-Machine forwarding relies on the existing cluster routes and the source NAT to the requesting **Instance**'s address.
- **Forwarding** is a new domain concept for a Service's runtime request, not an operator declaration.
