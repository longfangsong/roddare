# ADR 0015: Certificates come from their own Service, and the gateway is one of its users

Status: Accepted, 2026-12-29. Amends ADR 0009 (decisions 2, 4, 5 and 6).

Terms in **bold** are defined in `CONTEXT.md`.

## Context

The gateway (ADR 0009) obtains certificates and terminates TLS, and the two cannot be used apart. Some **Services** have to terminate TLS themselves: Hysteria runs on QUIC, where the TLS handshake is part of the transport, so there is no plaintext form the gateway could forward. Its traffic already reaches it, through its own **Machine port** or a raw UDP route. What it lacks is a certificate: the gateway only issues for the hosts it routes, and sharing the gateway's **Volume** would hand over every private key and the ACME account, and pin the **Service** to the gateway's **Machine**.

Obtaining certificates has nothing to do with routing. The gateway and Hysteria are both users of a certificate.

The alternatives considered:

- **A Certificate concept in the core**: a certificate is a sensitive file that a program replaces now and then. **Secrets** and **Declared Files** already cover that once a file's content can come from a **Secret** (#140), so it gets no special standing.
- **The certificate inline in a Declared File**: rejected because the private key would show in the API and in the exported **Desired state**, and because applying the operator's declaration file again would drop it.
- **Issuing certificates for other Services in the gateway**: rejected because it adds to the gateway a duty unrelated to routing, and makes a cluster that needs only certificates run a gateway.
- **The gateway reading its certificates from Secret files**: rejected because every renewal would restart the gateway and cut every connection, and a host whose **Secret** does not exist yet would keep the whole gateway waiting. With HTTP-01 that is a deadlock, since the validation request arrives through the gateway.
- **Keeping ACME in the gateway as an option**: rejected because the same job would have two implementations and two configurations.

## Decision

1. **A separate Service.** `crates/roddare-certs` produces the `roddare-certs` binary and image. It is an ordinary **Container Service** that owns ACME, DNS providers, renewal and storage. ACME account and certificates live in a **Volume**, so it is a **Pinned Service**. The core knows nothing about certificates.
2. **Two ways out.**
   - **A Secret, for any program.** Its configuration lists `certificates` entries of `host` and `secret`. The certificate chain followed by the private key is written to that **Secret** as one PEM, and the **Service** using it mounts it as a file (#140). One value keeps the certificate and its key together. A renewal replaces the **Secret** and so restarts the **Services** that reference it, as any **Secret** does.
   - **An API, for programs that know it.** A caller asks for a certificate by host. A host asked for the first time is issued on demand, and is renewed for as long as it is asked for. The API returns private keys, so it requires a token shared through a **Secret**.
3. **It only replaces Secrets it created.** It records their names in its **Volume**. A **Secret** of that name made by someone else is left alone and reported in the log, because its value could not be recovered. Removing an entry stops renewal and does not delete the **Secret**, which would stop the **Services** using it.
4. **The gateway holds no ACME code.** `certificates_from` names the certificate **Service**. The gateway asks it for the certificate of every `tls: auto` route and swaps in new ones without restarting. `tls: { mode: manual }` and `tls: off` are unchanged.
5. **HTTP-01 is ordinary routing.** HTTP routes gain a `path` prefix and `host: "*"`, which matches every host and requires `tls: off`. The longest matching path wins, then the most specific host. An operator using HTTP-01 routes `/.well-known/acme-challenge/` to the certificate **Service**; the gateway gives that path no special treatment. Without a gateway, the certificate **Service** can take **Machine port** 80 itself. DNS-01 needs no route.

## Consequences

- The gateway needs no **Volume** and is no longer pinned, unless the operator keeps its configuration or manual certificates in one. The process facing the internet holds no DNS credentials.
- Automatic HTTPS takes two **Services** instead of one.
- A running gateway keeps serving the certificates it holds while the certificate **Service** is down. A gateway that starts in that time has no automatic certificates until it returns; a local cache is left for when this proves to be a problem.
- A **Service** whose **Secret** has not been written yet waits, so it never starts without its certificate.
- A program that uses a certificate from a **Secret** must accept the chain and the key in one PEM file. Go's `tls.LoadX509KeyPair`, which Hysteria uses, does.
- A backend that issues its own certificates can use HTTP-01 behind the gateway, by routing the challenge path of its own host to itself.
- There is no compatibility with the previous gateway configuration: an `acme` section is refused as an unknown field.
