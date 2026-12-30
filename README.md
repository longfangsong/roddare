# roddare

A cluster manager for a handful of machines on one network, operated by a single trusted person or group. It sits between Docker Compose and Kubernetes: declarative and multi-machine, with as few concepts as possible.

See `CONTEXT.md` for the domain language and `docs/` for the PRD, ADRs and PoC scopes.

## Building

```sh
cargo build --release
```

The result is a single binary, `target/release/roddare`. Container Services run through [runc](https://github.com/opencontainers/runc), so Linux Machines need it installed and the Keeper needs root (it creates network namespaces, bridges and routes). macOS Machines run Native Services only.

## Installing a Machine

The install script downloads and verifies the matching release, installs
`/usr/local/bin/roddare`, creates `/var/lib/roddare`, and runs roddare as a
service that starts at boot: `roddare.service` under systemd on Linux,
`org.roddare` under launchd on macOS. On Linux it also installs the runtime
dependencies (`runc`, `nftables`, `iproute2`):

```sh
curl -fsSL https://github.com/longfangsong/roddare/raw/main/scripts/install.sh | sudo sh -s -- init --name m1
curl -fsSL https://github.com/longfangsong/roddare/raw/main/scripts/install.sh | sudo sh -s -- join 192.168.0.100:7777 --name m2
```

On first `init` the script prints the Access key and saves it to
`/etc/roddare/access-key`; the service reads it from there, never from its
command line. Pass the key when joining with `RODDARE_ACCESS_KEY=...` or
`--access-key ...`. Pin a release with `RODDARE_VERSION=v0.0.1`; otherwise the
latest release is installed.

The service restarts on failure and logs to the journal on Linux or
`/var/lib/roddare/roddare.log` on macOS:

```sh
systemctl status roddare           # Linux
journalctl -u roddare -f           # Linux
sudo launchctl print system/org.roddare  # macOS
tail -f /var/lib/roddare/roddare.log      # macOS
```

`sudo sh -s -- uninstall` stops and disables the service and removes the
service file and the Access key file.

To install only the `roddare` CLI into PATH, without installing runtime
dependencies or setting up or starting a service, run:

```sh
curl -fsSL https://github.com/longfangsong/roddare/raw/main/scripts/install.sh | sh -s -- cli
```

## Trying it out

On the first Machine:

```sh
roddare init --name m1
```

On each additional Machine:

```sh
roddare join <coordinator addr> --name m2
```

Then declare Services from anywhere that can reach the Coordinator:

```sh
roddare service run web --image nginx:alpine --port 8080
roddare service run privileged --image alpine --cap-add SYS_ADMIN
roddare service ls
roddare machine ls
roddare service show web
roddare service logs web
roddare service logs web --previous --tail 100
roddare service exec web -- magpie gateway-key add Laptop
roddare service exec -it web -- sh
roddare service rm web
```

Or keep them in a declaration file, one YAML document per Service or Volume
(`kind: service` / `kind: volume`), and submit it whole:

```sh
roddare apply -f app.yml --dry-run
roddare apply -f app.yml
roddare export -o app.yml
roddare delete -f app.yml
```

A file is a batch, not a thing the cluster remembers: `apply` creates and
replaces and removes nothing, `delete` is the explicit act (ADR 0011).

`--port` opens a **Machine port** on the Machine running the Service: the port
answers at the Machine's address and forwards to the Instance, so a client
outside the cluster reaches it (`--port 127.0.0.1:3430` keeps it on the Machine
itself). See `docs/prd/0002-machine-ports.md`.

For the official ingress gateway (HTTP/HTTPS by domain, TLS termination, raw
TCP/UDP), see `docs/gateway.md` and `crates/roddare-gateway/config.example.yaml`.
Its certificates come from the certificate Service, which also hands them to a
Service that terminates TLS itself: see `docs/certs.md` and
`crates/roddare-certs/config.example.yaml`.

The command line is only a client of the Coordinator's HTTP/JSON API, so everything it does is available programmatically from day one. Point clients at a remote cluster with `--coordinator <addr>` or `RODDARE_COORDINATOR`; on the Coordinator's own Machine, the CLI reads the Access key the Coordinator saved automatically.

## Testing

- Unit tests: `cargo test --workspace`
- End-to-end scenarios: `scripts/e2e-docker.sh` runs every scenario in the directories of `scripts/e2e/scenarios/`, each in a Docker container of its own, so it needs no root and leaves the host's network alone. Build first with `cargo build --release --workspace`; name scenarios, or one of those directories, to run only those. The images it pulls are kept, already unpacked, in the Docker volume `roddare-e2e-images`; remove that volume after changing how images are unpacked.
- On a Machine set aside for it, `sudo scripts/e2e.py` runs the same scenarios directly on the host. It needs `runc`, `nftables` and `iproute2`, and must not share the host with an installed roddare.