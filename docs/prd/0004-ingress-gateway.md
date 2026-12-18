# PRD 0004: Official ingress gateway

Status: Draft, requirements agreed 2026-12-17

Terms in **bold** are defined in `CONTEXT.md`.

## Problem Statement

A **Machine port** makes one **Service** reachable at a **Machine**'s address and that port. That is enough for a single thing on its own port, but not for serving several **Services** on the ports the outside world expects:

- Several **Services** have to share port 80 and 443, and which one answers depends on the domain name the client asked for.
- HTTPS needs a certificate for each domain, issued and renewed as domains come and go.
- Some things are not HTTP at all: a database, a game server, a DNS server, a mail server, reached as raw TCP or UDP.
- A client outside the cluster should not have to know which **Machine** runs the **Service** or what port it listens on.

PRD 0001 put "routing by domain name and certificate management" out of scope for the core, expecting it to be covered by software the operator deploys as an ordinary **Service**. The operator can do that today, but then every operator builds the same gateway. An officially maintained one, comparable to Traefik, should be available out of the box (issue #25, under issue #24).

## Solution

roddare offers an official gateway **Service**, which the operator installs like any other **Service**. It is not a new cluster concept: it is an ordinary **Service** that forwards to other **Services** through the cluster's DNS names (PRD 0003).

The gateway takes outside traffic and routes it to **Services** by name:

- HTTP and HTTPS traffic is routed by domain name, and TLS is terminated at the gateway.
- Raw TCP and UDP traffic is routed by the port the gateway listens on.
- TCP traffic carrying TLS is routed by HostSNI, and TLS is terminated at the gateway.

Certificates are issued and renewed automatically; the operator may also supply certificates by hand. The operator declares the routes in a YAML configuration file kept in a **Volume**, which the gateway watches and applies as it changes. Because a **Service** mounting a **Volume** is a **Pinned Service**, the gateway is pinned to that **Volume**'s **Machine**; the operator chooses the **Machine** by creating the **Volume** there. The operator points the domains at the gateway's address and makes ports 80 and 443 reachable from outside.

The gateway also supports a pre-set n-level `base_domain`: a route with `subdomain: true` generates `<service>.<base_domain>` and, when a DNS provider is configured, ensures a CNAME to the base domain. Dynu is built in for DNS-01 and CNAME management, and a generic `exec` hook lets operators add any other DNS service without recompiling. Routes forward to Services through the cluster's own DNS names, so a target Service's move is followed automatically.

## User Stories

### Installing and running the gateway

1. As an operator, I want the official gateway to be installed like any other **Service**, so that I learn nothing new to use it.
2. As an operator, I want the gateway to be an ordinary **Service** that uses the cluster's DNS names, so that it needs no special support in the core.
3. As an operator, I want to expose the gateway to clients outside the cluster with **Machine ports** on 80 and 443, so that it is reachable the same way as any other **Service**.
4. As an operator, I want to choose which **Machine** runs the gateway by creating its configuration **Volume** there, so that I control its address.
5. As an operator, I want to pin the gateway to a **Machine** with a **Placement constraint** when I need a stable address, so that the choice is mine.
6. As an operator, I want the gateway to keep serving while the **Coordinator** is down, so that a management problem does not become an outage.
7. As an operator, I want it documented that the gateway is a single **Instance**, so that I know there is no high availability.

### Routing HTTP by domain

8. As an operator, I want to route requests for a domain to a **Service** by name, so that clients reach it without knowing its **Machine** or port.
9. As an operator, I want one gateway to serve several domains to several **Services** on the same ports, so that they share 80 and 443.
10. As an operator, I want the route to keep working when the target **Service** moves to another **Machine**, so that failover is invisible to clients.
11. As an operator, I want a route whose target **Service** is not running to return an error to the client, so that a missing backend does not look like a broken gateway.
12. As an operator, I want requests whose domain matches no route to be refused, so that unintended traffic does not reach a default backend.
13. As an operator, I want HTTP to be redirected to HTTPS for domains that have a certificate, so that clients reach the secure endpoint.

### TLS

14. As an operator, I want the gateway to obtain certificates for my domains automatically, so that I do not issue and renew them by hand.
15. As an operator, I want certificates renewed automatically before they expire, so that renewals need no attention.
16. As an operator, I want HTTP-01 as the default way of proving I control a domain when no DNS provider is configured, so that a reachable port 80 is enough.
17. As an operator, I want DNS-01 as an option, with DNS credentials read from an environment variable or a file in the gateway's **Volume**, so that domains behind a proxy or on port 80 can still get certificates (Secrets are not implemented yet).
18. As an operator, I want to supply a certificate and key by hand, so that I can use certificates obtained elsewhere.
19. As an operator, I want certificate acquisition failures to be visible to me, so that I notice a domain that never got its certificate.

### Raw TCP and UDP

20. As an operator, I want to route raw TCP traffic to a **Service** by the port the gateway listens on, so that a TCP **Service** is reachable without a domain.
21. As an operator, I want to route UDP traffic to a **Service** by the port the gateway listens on, so that a UDP **Service** is reachable the same way.
22. As an operator, I want to declare several listening ports on the gateway, so that several non-HTTP **Services** can be reached.
23. As an operator, I want TCP traffic carrying TLS to be routed by HostSNI, so that several TLS **Services** can share one port.
24. As an operator, I want the gateway to terminate TLS for HostSNI routes, so that the backend receives plain TCP.
25. As an operator, I want a route whose target **Service** is not running to refuse the connection, so that the client sees the backend is absent.
26. As an operator, I want TLS passthrough documented as not part of this version, so that I know the gateway decrypts everything it routes.

### Declaring routes

27. As an operator, I want to declare all routes in one declarative configuration file, so that they live in version control and are reviewed like any other declaration.
28. As an operator, I want the file to live in a **Volume**, so that it survives restarts and is edited like other configuration.
29. As an operator, I want the gateway to apply changes to the file without being restarted, so that changing a route does not interrupt other traffic.
30. As an operator, I want a route to name its target **Service** and port, so that the declaration is the same for every **Service** regardless of where it runs.
31. As an operator, I want an invalid configuration to be reported with a reason and the previous routes to keep serving, so that a typo does not take the gateway down.
32. As an operator, I want a web interface for routes in the future, so that I can change them without editing a file.
33. As an operator, I want to pre-set an n-level base domain and turn on `subdomain: true` on a route to generate `<service>.<base_domain>`, so that I do not type each hostname by hand.
34. As an operator, I want the generated subdomain's CNAME ensured through the DNS provider, so that a generated route resolves without manual DNS work.
35. As an operator, I want Dynu built in for DNS-01 and CNAME management, so that my Dynu DDNS domain works with Let's Encrypt out of the box.
36. As an operator, I want a generic `exec` DNS provider hook (present/cleanup/optional ensure_cname commands), so that I can use any other DNS service without recompiling the gateway.
37. As an operator, I want a route's `tls` to default to automatic issuance, with `off` and manual certificate options, so that the common case needs no extra configuration.

### Operating

38. As an operator, I want the gateway's logs to show which routes are active and where certificates stand, so that I can debug without guessing.
39. As an operator, I want to remove the gateway like any **Service**, so that nothing special is left behind.

## Testing Plans

- **HTTP routing**: two domains on one gateway reach two **Services**; unknown domains are refused; a target that is not running returns an error.
- **Moving target**: a route keeps working after its target **Service** moves to another **Machine**.
- **TLS**: a certificate is obtained automatically for a domain, renewed before expiry, and HTTPS works; a manually supplied certificate also works; HTTP-01 and DNS-01 both work.
- **Subdomain switch**: a route with `subdomain: true` generates `<service>.<base_domain>`; with a DNS provider configured the CNAME is ensured; without one the route and certificate still work.
- **Raw TCP and UDP**: TCP and UDP **Services** are reachable by the gateway's listening port.
- **HostSNI**: two TLS TCP **Services** share one port and are routed by SNI, with TLS terminated at the gateway.
- **Configuration**: editing the route file applies without restart; an invalid file keeps the previous routes serving and reports a reason.
- **Placement**: the gateway runs on the **Machine** holding its configuration **Volume**, and can be pinned there with a **Placement constraint** as well.
- **Reachability**: the gateway is reachable from outside the cluster through **Machine ports** only.
- **Installation**: the gateway runs as an ordinary **Service** with no special core support.

## Out of Scope

- TLS passthrough for HostSNI routes.
- High availability, several gateways sharing traffic, or load spreading.
- Route declarations in the core's **Desired state**; routes belong to the gateway's own configuration.
- Building a web interface for routes in this version.
- Automatic DNS management beyond the DNS provider's `_acme-challenge` TXT records and generated-subdomain CNAMEs; the operator points domains at the gateway's address.
- Certificates or routes for **Services** reached only inside the cluster.

## Further Notes

- The gateway is an ordinary **Service**; `CONTEXT.md` gains no new concept for it.
- It uses PRD 0003's cluster DNS responder to forward to `<service>.roddare:<port>`; it does not call the Coordinator API.
- It is delivered as a separate `roddare-gateway` binary and container image (`crates/roddare-gateway`).
- Being backed by a **Volume**, it is a **Pinned Service**; failover requires creating the **Volume** and **Service** on another **Machine**.
- **Secrets** are not implemented yet, so DNS provider credentials come from environment variables or a file in the gateway's **Volume**.
- TLS passthrough, high availability and a route web interface remain future work.
- This is issue #25, under issue #24.
- The operator is responsible for DNS and for making ports 80 and 443 reachable from outside.
- PRD 0001 listed "routing by domain name and certificate management" as out of scope and expected it to be covered by software the operator deploys as ordinary **Services**; this PRD moves that out-of-scope item into scope as the official gateway.
