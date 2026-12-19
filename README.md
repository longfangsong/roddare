# roddare

A cluster manager for a handful of machines on one network, operated by a single trusted person or group. It sits between Docker Compose and Kubernetes: declarative and multi-machine, with as few concepts as possible.

See `CONTEXT.md` for the domain language and `docs/` for the PRD, ADRs and PoC scopes.

## Building

```sh
cargo build --release
```

The result is a single binary, `target/release/roddare`. Container Services run through [runc](https://github.com/opencontainers/runc), so Linux Machines need it installed and the Keeper needs root (it creates network namespaces, bridges and routes). macOS Machines run Native Services only.

## Trying it out

On the first Machine:

```sh
roddare init --name m1
```

On each additional Machine:

```sh
roddare join <coordinator addr> --name m2
```

`roddare init` and `roddare join` detach into a background process by default
on both Linux and macOS; their output goes to `<state-dir>/roddare.log` (by
default `/var/lib/roddare/roddare.log`). Pass `--foreground` to keep the process
in the foreground for debugging or to let another supervisor manage it.

Add `--install-service` to `init` or `join` to also register the process for
boot autostart with the platform service manager: systemd on Linux
(`roddare.service`) or launchd on macOS (`org.roddare`). Both platforms behave
the same way: the service re-runs the same role with the flags used, reads the
Access key from `/etc/roddare/access-key` through `--access-key-file` (so the
key is neither in the unit file nor on the command line), restarts on failure,
and writes its output to `<state-dir>/roddare.log`. The unit is enabled for
boot, not started — the process you just ran keeps serving:

```sh
systemctl status roddare          # Linux
systemctl start roddare           # Linux, once you stopped the manual run
sudo launchctl print system/org.roddare  # macOS
sudo launchctl bootstrap system /Library/LaunchDaemons/org.roddare.plist  # macOS
```

To install the service without running the process in the background, use
`roddare service install` with the same flags (`--name`, `--listen`, `--state`,
`--label`, `--coordinator`). Remove it with `roddare service uninstall`, which
stops and disables the service and removes the service and Access key files.

Then declare Services from anywhere that can reach the Coordinator:

```sh
roddare service run web --image nginx:alpine --port 8080
roddare service ls
roddare machine ls
roddare service rm web
```

`--port` opens a **Machine port** on the Machine running the Service: the port
answers at the Machine's address and forwards to the Instance, so a client
outside the cluster reaches it (`--port 127.0.0.1:3430` keeps it on the Machine
itself). See `docs/prd/0002-machine-ports.md`.

For the official ingress gateway (HTTP/HTTPS by domain, TLS/ACME, raw TCP/UDP),
see `docs/gateway.md` and `crates/roddare-gateway/config.example.yaml`.

The command line is only a client of the Coordinator's HTTP/JSON API, so everything it does is available programmatically from day one. Point clients at a remote cluster with `--coordinator <addr>` or `RODDARE_COORDINATOR`.

## Testing

- Unit tests: `cargo test`
- End-to-end verification runs against real Machines by hand; see the ADRs in `docs/adr/` for what each change was validated against. The gateway scenarios (`scripts/e2e/scenarios/gateway_*.py`) also need `cargo build --release -p roddare-gateway`.