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

On Linux, add `--install-service` to `init` or `join` to also write and enable
a systemd unit (`roddare.service`) that re-runs the same role at boot with the
flags used, writes the Access key to `/etc/roddare/access-key` (loaded through
`EnvironmentFile`, not the command line), restarts on failure, and logs to the
journal. The unit runs the process with `--foreground`:

```sh
systemctl status roddare
journalctl -u roddare -f
```

To install the unit without running the process in the background, use
`roddare service install` with the same flags (`--name`, `--listen`, `--state`,
`--label`, `--coordinator`). Remove it with `roddare service uninstall`, which
disables the unit and removes the unit and Access key files. systemd is
Linux-only; on macOS the default background process handles normal runs, but
boot autostart still needs launchd.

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