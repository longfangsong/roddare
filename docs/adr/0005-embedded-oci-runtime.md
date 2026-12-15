# ADR 0005: Embedded OCI runtime replaces Docker daemon dependency

Status: Accepted, 2026-12-13

Terms in **bold** are defined in `CONTEXT.md`. Revises the container management approach from PoC 0001 (which used Docker via bollard). ADR 0003's adoption principle survives; its implementation changes.

## Context

The original architecture used Docker as an external daemon, accessed via bollard. This worked for single-machine service management but hit a hard wall on inter-**Service** networking:

- Docker's `--dns` flag does not support non-standard ports; `/etc/resolv.conf` has no port syntax.
- A Keeper DNS server on port 53 conflicts with operator-run DNS infrastructure (AdGuard, dnsmasq). Coexistence is a hard requirement.
- Docker network aliases solve same-Machine resolution but cannot cross Machine boundaries (bridge IPs are not routable; embedded DNS is per-daemon).
- Every workaround within the Docker API boundary (netns hacks, iptables DNAT, sidecars) introduces disproportionate complexity or new concepts.

The root cause: roddare consumes Docker's network abstraction from outside the daemon. It cannot inject custom resolv.conf, create its own namespaces, or manage routing without fighting Docker's ownership of those resources. Kubernetes solves this by owning the entire network stack (CNI, kube-proxy). roddare does not want to become Kubernetes, but it needs enough control to make service discovery work cleanly.

## Decision

**roddare embeds its own OCI container runtime.** The Keeper manages images, containers and networking directly, with no external daemon dependency for **Container Services**.

### Scope

- **Container Services**: managed by the embedded runtime (image pull, overlay rootfs, namespace/cgroup isolation, networking).
- **Native Services**: unchanged — processes run directly on the Machine with no isolation. This is their definition and remains an explicit exception.

### Architecture

The Keeper gains three new subsystems:

1. **Image Manager**: OCI distribution client (registry auth, manifest resolution, layer download) + local store in OCI image layout format (`blobs/sha256/` + `index.json`). Standard layout so operators can inspect images with skopeo/podman.
2. **Container Lifecycle**: uses an existing OCI runtime executor (youki or runc as a library/binary) for namespace setup, cgroup v2 resource limits, and process execution. roddare does not implement low-level isolation primitives from scratch.
3. **Network Manager**: creates a per-Machine bridge, assigns container IPs via simple IPAM, manages veth pairs, and runs the DNS proxy inside a dedicated network namespace bound to port 53. Because roddare owns the network stack, it writes each container's `/etc/resolv.conf` directly — no Docker `--dns` limitation applies.

### What this replaces

- bollard / Docker socket dependency for Container Services
- ADR 0003's adoption mechanism (Docker label scan → roddare state directory scan)
- The `roddare-<name>` container naming and `roddare.machine` label contract (no existing clusters to be compatible with)

### What survives from prior ADRs

- ADR 0001: Keepers still initiate all communication. Heartbeat protocol unchanged.
- ADR 0002: Keeper still owns restarts. Reconciliation loop unchanged in structure; only the execution layer changes (Docker API → embedded runtime).
- ADR 0003: Machine-is-source-of-truth principle survives. Adoption now scans roddare's own state directory instead of Docker labels. Instances still outlive the Coordinator and Keeper.

### DNS resolution

An earlier design ran a per-Machine DNS server on port 5353 and pointed containers at it via Docker's `--dns`. That cannot work: neither `--dns` nor `/etc/resolv.conf` supports non-standard ports, so containers would never reach the server. The new design:

- Each Keeper runs a DNS proxy inside its own network namespace, bound to the bridge gateway `10.<index>.0.1:53` — one socket for every Instance on the Machine, reached through the default gateway each Instance already has (a netns-local `127.0.0.1` would need one listener per namespace).
- Container `/etc/resolv.conf` points at this address. No conflict with operator DNS on the host's port 53.
- The proxy answers `.roddare` queries from heartbeat-delivered dns_entries; forwards everything else to the Machine's existing resolver (read from the host's resolv.conf). It lives in the Keeper process, which already holds the mapping and the bridge address — no separate daemon.
- Cross-Machine resolution works because the proxy has the full cluster mapping. The entries map a Service to its **container** bridge IP, not its Machine's LAN IP: a container's port is only reachable at its own namespace address, so resolving to the Machine IP would hand callers an address nothing listens on. Making those addresses cluster-unique and routable is ADR 0006's job.

### OCI spec compliance

Pragmatic, not strict. roddare generates valid OCI runtime configs that youki/runc can consume, but does not guarantee full spec compliance (hooks, annotations, platform fields). The goal is "roddare can run containers reliably," not "any OCI tool interops with roddare's state."

## Consequences

- **~7–12 weeks of additional engineering** before Container Services work end-to-end. This is the dominant cost of the project from this point forward.
- Network management (bridge, veth, IPAM, routing) is the highest-risk subsystem. It may require iterating on edge cases that Docker/CNI have already solved over a decade.
- Operators lose `docker ps` / `docker logs` visibility into Container Services. roddare must provide equivalent observability through its own API and CLI.
- Image storage uses disk space for layers + overlay mounts. Cleanup on container removal must be explicit to avoid leaks.
- macOS Machines still only run Native Services (no embedded runtime needed there). The Linux binary gains significant size from the runtime dependencies.
- Revisit if a mature CNI-lite or container-runtime-as-a-library emerges that reduces the engineering burden below ~4 weeks. Until then, embedding is the path with the fewest unresolved contradictions.