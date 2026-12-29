# ADR 0009: The ingress gateway is an ordinary, pinned Service with DNS-based forwarding

Status: Accepted, 2026-12-17. Decisions 2, 4, 5 and 6 are amended by ADR 0015: certificates come from a separate Service.

Terms in **bold** are defined in `CONTEXT.md`.

## Context

PRD 0004 asks for an official ingress gateway: HTTP routing by domain name, TLS termination with automatic certificates, raw TCP/UDP routing, and HostSNI routing with TLS termination. It is an ordinary **Service**, configured by a YAML file in a **Volume**, and reaches backends through the cluster's DNS responder (PRD 0003).

The alternatives considered:

- **A separate core concept for ingress**: rejected by PRD 0004; the gateway must install like any other **Service**.
- **Embedding the gateway in the `roddare` binary**: would put ACME, YAML config and proxy dependencies into the core binary and make the container image large; rejected in favour of a separate crate and image.
- **Gateway routes in the Desired state**: PRD 0004 keeps them in the gateway's own file in a **Volume**; the core stays free of routing concepts.
- **SDK polling for instance addresses**: the programmatic interface does not expose Instance IPs, and the per-**Machine** DNS responder already tracks Service moves with a 5s TTL; forwarding through cluster DNS is simpler and works while the **Coordinator** is down.
- **A built-in list of DNS providers only**: rejected because the operator needs Dynu while others will need other providers; a generic `exec` hook keeps the gateway extensible without recompiling.

## Decision

1. **Separate binary and image.** `crates/roddare-gateway` is a workspace crate producing the `roddare-gateway` binary; the release workflow publishes it as `ghcr.io/<owner>/roddare-gateway`. It is installed as an ordinary **Container Service** with **Machine ports** matching the ports it listens on.
2. **Volume-backed and pinned.** Configuration, ACME account credentials and issued certificates live in one **Volume** mounted at `/etc/roddare-gateway`. Because a **Service** mounting a **Volume** is a **Pinned Service** under current cluster rules, the gateway is pinned to that **Volume**'s **Machine**; moving it means creating the Volume and **Service** on another **Machine**.
3. **DNS-based data plane.** HTTP and raw TCP/UDP routes forward to `<service>.roddare:<port>` using the cluster's existing DNS responder and cross-**Machine** routing. The **Coordinator** being down does not stop routing. The gateway does not call the Coordinator API in the data plane, so the SDK is not in the per-connection path; it may ask the Coordinator to hand raw TCP/UDP Machine ports to the kernel (ADR 0014), keeping its own proxy as fallback.
4. **YAML configuration, hot reload.** The file declares `base_domain`, `acme`, `http`, `tcp` and `udp`. A `subdomain: true` switch generates `<service>.<base_domain>` (lowercased, `_` → `-`). Changes are validated and swapped in without restarting; an invalid file keeps the previous routes and logs the reason.
5. **TLS and ACME.** Routes with `tls: auto` (the default) get an ACME certificate; `tls: off` disables TLS; `tls: { mode: manual, cert, key }` uses operator-supplied files. With a DNS provider configured, DNS-01 is preferred and supports wildcards; otherwise HTTP-01 is used on port 80. Certificates are renewed once less than a third of their validity remains (30 days for a 90-day certificate). HTTP redirects to HTTPS for routes with a certificate unless disabled.
6. **DNS provider extension.** Dynu (API v2, `API-Key` header) is built in for `_acme-challenge` TXT challenges. A generic `exec` provider runs operator commands for `present` and `cleanup`, receiving the values in environment variables, so any DNS service can be added without recompiling. The operator owns every record in the zone; the gateway only writes `_acme-challenge` TXT records for DNS-01.
7. **Listeners.** HTTP listens on 80 and HTTPS on 443 by default (overridable with `--http-port` / `--https-port` for tests and non-root runs); raw TCP/UDP routes declare their `listen` port. A HostSNI route on 443 shares the HTTPS listener: after TLS termination the SNI decides whether the connection is raw TCP or HTTP.

## Consequences

- The gateway is an ordinary **Service** with no special support in the core; removing it leaves nothing behind.
- Because it is pinned, failover is not automatic while it uses a **Volume**. This matches the current **Volume** semantics and is documented; revisiting movable configuration would be a core change.
- In-cluster DNS is the source of backend addresses, so a target **Service** move is followed within the DNS TTL (5s), and a target that is not running yields a 502 (HTTP) or a closed/refused TCP/UDP connection.
- ACME needs outbound HTTPS from the gateway and inbound port 80 (HTTP-01) or a DNS provider (DNS-01); credentials come from the environment or a file in the **Volume** because **Secrets** are not implemented yet.
- `exec` hooks make DNS providers a shell script away, at the cost of operators managing those scripts in the same **Volume**.
- **Events** and a route web UI remain future work; failures and active routes are reported in the gateway's logs.
