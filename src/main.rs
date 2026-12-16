//! roddare: a cluster manager for a handful of machines on one network.
//!
//! One binary, two roles: the Coordinator (once per cluster) and the Keeper
//! (once per Machine). `roddare init` runs both for the first Machine;
//! `roddare join` runs only a Keeper.

mod application;
mod client;
mod domain;
mod infra;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use domain::{LabelConstraint, MachinePort, Mount, PortBind, PortProtocol, ServiceSpec};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "roddare",
    about = "A cluster manager for a handful of machines"
)]
struct Cli {
    /// Coordinator address used by client commands.
    #[arg(
        long,
        global = true,
        env = "RODDARE_COORDINATOR",
        default_value = "http://127.0.0.1:7777"
    )]
    coordinator: String,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create the cluster on the first Machine and run its Keeper.
    Init {
        /// Name of this Machine.
        #[arg(long)]
        name: String,
        /// Address the Coordinator listens on.
        #[arg(long, default_value = "127.0.0.1:7777")]
        listen: String,
        /// Desired state file.
        #[arg(long, default_value = "desired-state.json")]
        state: PathBuf,
        /// Custom label for this Machine (k=v), repeatable.
        #[arg(long = "label", short = 'l')]
        labels: Vec<String>,
    },
    /// Add a Machine to an existing cluster and run its Keeper.
    Join {
        /// Coordinator address, e.g. 192.168.1.10:7777.
        coordinator_addr: String,
        /// Name of this Machine.
        #[arg(long)]
        name: String,
        /// Custom label for this Machine (k=v), repeatable.
        #[arg(long = "label", short = 'l')]
        labels: Vec<String>,
    },
    /// Declare and inspect Services.
    Service {
        #[command(subcommand)]
        cmd: ServiceCmd,
    },
    /// Inspect Machines.
    Machine {
        #[command(subcommand)]
        cmd: MachineCmd,
    },
    /// Declare and inspect Volumes: named data on one Machine's disk.
    Volume {
        #[command(subcommand)]
        cmd: VolumeCmd,
    },
    /// Manage the local image store (runs on this Machine, no Coordinator).
    Image {
        #[command(subcommand)]
        cmd: ImageCmd,
    },
    /// Manage this Machine's Instance network (runs as root, no Coordinator).
    Network {
        #[command(subcommand)]
        cmd: NetworkCmd,
    },
    /// Run one container directly via runc (verification aid; the Keeper does
    /// this internally as part of reconciliation).
    Container {
        #[command(subcommand)]
        cmd: ContainerCmd,
    },
}

#[derive(Subcommand)]
enum ContainerCmd {
    /// Create, start and check one container; prints its state.
    Run {
        /// Service name (also the runc id).
        service: String,
        /// Extracted rootfs directory.
        #[arg(long)]
        rootfs: PathBuf,
        /// Network namespace path, e.g. /run/netns/roddare-web.
        #[arg(long)]
        netns_path: PathBuf,
        /// DNS server address for the container's resolv.conf.
        #[arg(long, default_value = "10.200.0.1")]
        dns_server: String,
        /// Command to run, after `--`.
        #[arg(last = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Observe one container's state (running / exited / missing).
    State { service: String },
    /// Remove one container and its bundle.
    Rm { service: String },
}

#[derive(Subcommand)]
enum ImageCmd {
    /// Pull an image into the local store and print its rootfs path.
    Pull {
        /// Image reference, e.g. docker.io/library/alpine:latest.
        reference: String,
        /// Store directory for pulled images.
        #[arg(long, default_value = "/var/lib/roddare/images")]
        store: PathBuf,
    },
}

#[derive(Subcommand)]
enum NetworkCmd {
    /// Bring up the Machine bridge on its assigned subnet (idempotent).
    BridgeUp {
        /// This Machine's subnet index; its Instances live on 10.<index>.0/24.
        #[arg(long)]
        subnet_index: u8,
    },
    /// Allocate a namespace + address for one Service and print them as JSON.
    InstanceUp {
        /// Service name; also names its namespace and veth.
        service: String,
        /// This Machine's subnet index.
        #[arg(long)]
        subnet_index: u8,
        /// State directory holding allocation records.
        #[arg(long, default_value = "/var/lib/roddare")]
        state_dir: PathBuf,
    },
    /// Tear down one Instance's network and free its address.
    InstanceDown {
        service: String,
        #[arg(long, default_value = "/var/lib/roddare")]
        state_dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// Declare a Container Service; on an existing name, updates it.
    Run {
        /// Unique Service name.
        name: String,
        /// Image from a public registry.
        #[arg(long)]
        image: String,
        /// Environment variable (K=V), repeatable.
        #[arg(long = "env")]
        env: Vec<String>,
        /// User to run the container as (uid, name, uid:gid or name:group);
        /// overrides the image's USER.
        #[arg(long)]
        user: Option<String>,
        /// Placement constraint: only this Machine may run the Service.
        #[arg(long)]
        on: Option<String>,
        /// Placement constraint: label equality (k=v), repeatable.
        #[arg(long = "constraint")]
        constraints: Vec<String>,
        /// Machine port to open on the Machine running the Service:
        /// PORT[/tcp|udp], or 127.0.0.1:PORT[/proto] for the Machine alone.
        /// Repeatable.
        #[arg(long = "port")]
        ports: Vec<String>,
        /// Volume to mount into the Instance, as NAME:PATH. Repeatable. The
        /// Service then only ever runs on that Volume's Machine.
        #[arg(long = "volume")]
        volumes: Vec<String>,
        /// Command for the container, after `--`. Replaces the image's Cmd;
        /// the image's Entrypoint still comes first.
        #[arg(last = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// List Services.
    Ls {
        /// Print the raw API response as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Show one Service in full: its declaration, Machine and status.
    Show {
        /// Unique Service name.
        name: String,
        /// Print the raw API response as JSON instead of a readable listing.
        #[arg(long)]
        json: bool,
    },
    /// Remove a Service.
    Rm { name: String },
}

#[derive(Subcommand)]
enum MachineCmd {
    /// List Machines.
    Ls {
        /// Print the raw API response as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Add or remove custom labels (k=v to add, k- to remove), repeatable.
    Label {
        machine: String,
        #[arg(required = true)]
        changes: Vec<String>,
    },
}

#[derive(Subcommand)]
enum VolumeCmd {
    /// Declare a named Volume on a Machine; its data lives on that Machine.
    Create {
        /// Unique Volume name.
        name: String,
        /// The Machine whose disk holds the data.
        #[arg(long)]
        on: String,
    },
    /// List Volumes with their Machine and the Services using them.
    Ls {
        /// Print the raw API response as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Delete a Volume and its data. Refused while a Service mounts it.
    Rm { name: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Init {
            name,
            listen,
            state,
            labels,
        } => cmd_init(name, listen, state, parse_key_values(&labels)?).await,
        Cmd::Join {
            coordinator_addr,
            name,
            labels,
        } => {
            let cfg = application::keeper::Config {
                machine: name,
                coordinator: normalize_url(&coordinator_addr),
                labels: parse_key_values(&labels)?,
                state_dir: default_state_dir(),
            };
            // SIGTERM/SIGINT shut the Keeper down cleanly; its Instances keep
            // running (ADR 0003) and a restarted Keeper adopts them from its
            // state dir.
            let keeper = application::keeper::run(cfg);
            tokio::select! {
                res = keeper => res,
                _ = shutdown_signal() => Ok(()),
            }
        }
        Cmd::Service { cmd } => match cmd {
            ServiceCmd::Run {
                name,
                image,
                env,
                user,
                on,
                constraints,
                ports,
                volumes,
                command,
            } => {
                let spec = ServiceSpec {
                    name,
                    image,
                    command: if command.is_empty() {
                        None
                    } else {
                        Some(command)
                    },
                    env: parse_key_values(&env)?,
                    user,
                    on,
                    constraints: parse_constraints(&constraints)?,
                    ports: parse_machine_ports(&ports)?,
                    mounts: parse_mounts(&volumes)?,
                };
                client::service_run(&cli.coordinator, &spec).await
            }
            ServiceCmd::Ls { json } => client::service_ls(&cli.coordinator, json).await,
            ServiceCmd::Show { name, json } => {
                client::service_show(&cli.coordinator, &name, json).await
            }
            ServiceCmd::Rm { name } => client::service_rm(&cli.coordinator, &name).await,
        },
        Cmd::Machine { cmd } => match cmd {
            MachineCmd::Ls { json } => client::machine_ls(&cli.coordinator, json).await,
            MachineCmd::Label { machine, changes } => {
                let (add, remove) = parse_label_changes(&changes)?;
                client::machine_label(&cli.coordinator, &machine, add, remove).await
            }
        },
        Cmd::Volume { cmd } => match cmd {
            VolumeCmd::Create { name, on } => {
                client::volume_create(&cli.coordinator, &name, &on).await
            }
            VolumeCmd::Ls { json } => client::volume_ls(&cli.coordinator, json).await,
            VolumeCmd::Rm { name } => client::volume_rm(&cli.coordinator, &name).await,
        },
        Cmd::Image { cmd } => match cmd {
            ImageCmd::Pull { reference, store } => {
                let image = infra::image::pull(&reference, &store).await?;
                println!("{}", image.rootfs.display());
                Ok(())
            }
        },
        Cmd::Network { cmd } => match cmd {
            NetworkCmd::BridgeUp { subnet_index } => {
                infra::network::ensure_bridge(subnet_index)?;
                println!(
                    "bridge {} up ({})",
                    infra::network::BRIDGE_NAME,
                    infra::network::gateway_for(subnet_index)
                );
                Ok(())
            }
            NetworkCmd::InstanceUp {
                service,
                subnet_index,
                state_dir,
            } => {
                let net = infra::network::setup_instance(&service, &state_dir, subnet_index)?;
                println!("{}", serde_json::to_string(&net)?);
                Ok(())
            }
            NetworkCmd::InstanceDown { service, state_dir } => {
                infra::network::teardown_instance(&service, &state_dir)?;
                println!("instance '{service}' network removed");
                Ok(())
            }
        },
        Cmd::Container { cmd } => match cmd {
            ContainerCmd::Run {
                service,
                rootfs,
                netns_path,
                dns_server,
                command,
            } => {
                let env = [("PATH".to_string(), infra::image::DEFAULT_PATH.to_string())];
                let overlay_dir = default_state_dir()
                    .join("instances")
                    .join(&service)
                    .join("overlay");
                let spec = infra::container::ContainerSpec {
                    service: &service,
                    rootfs: &rootfs,
                    args: if command.is_empty() {
                        None
                    } else {
                        Some(&command)
                    },
                    env: &env,
                    user: (0, 0),
                    cwd: "/",
                    netns_path: &netns_path,
                    dns_server: &dns_server,
                    ip: "127.0.0.1",
                    overlay_dir: &overlay_dir,
                    mounts: &[],
                };
                infra::container::create_and_start(&spec)?;
                println!("{:?}", infra::container::state(&service)?);
                Ok(())
            }
            ContainerCmd::State { service } => {
                println!("{:?}", infra::container::state(&service)?);
                Ok(())
            }
            ContainerCmd::Rm { service } => {
                infra::container::remove(&service)?;
                println!("container '{service}' removed");
                Ok(())
            }
        },
    }
}

/// Start the Coordinator and a Keeper for the first Machine in one process.
async fn cmd_init(
    name: String,
    listen: String,
    state_path: PathBuf,
    labels: BTreeMap<String, String>,
) -> Result<()> {
    let desired = domain::load(&state_path).await?;
    let coord = Arc::new(application::coordinator::CoordinatorAppService::new(
        state_path.clone(),
        desired,
    ));
    // Place anything left unassigned by a previous run.
    coord.place_unassigned_services().await?;

    let app = application::coordinator::router(coord);
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    eprintln!(
        "roddare: Coordinator listening on http://{listen}, state file {}",
        state_path.display()
    );

    // The Keeper of the first Machine talks to the local Coordinator. A
    // wildcard listen address still means 127.0.0.1 for this connection.
    let port = listen
        .rsplit_once(':')
        .with_context(|| format!("invalid listen address {listen}"))?
        .1;
    let keeper_url = format!("http://127.0.0.1:{port}");

    let server = async {
        axum::serve(listener, app)
            .await
            .context("Coordinator server error")
    };
    let keeper = application::keeper::run(application::keeper::Config {
        machine: name,
        coordinator: keeper_url,
        labels,
        state_dir: default_state_dir(),
    });
    // SIGTERM/SIGINT shut the process down cleanly. Instances keep running
    // (ADR 0003); a restarted Coordinator adopts them from its state dir.
    tokio::select! {
        res = server => res,
        res = keeper => res,
        _ = shutdown_signal() => Ok(()),
    }
}

/// Resolves when the process is asked to stop: Ctrl-C, or SIGTERM on Unix.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).expect("register SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.expect("listen for Ctrl-C");
    }
    eprintln!("roddare: shutting down on signal; Instances keep running");
}

/// Where this Machine keeps roddare's local state (image store, per-Instance
/// records). Overridable with `RODDARE_STATE_DIR` for tests and unusual layouts.
fn default_state_dir() -> PathBuf {
    std::env::var("RODDARE_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/var/lib/roddare"))
}

fn normalize_url(addr: &str) -> String {
    if addr.contains("://") {
        addr.to_string()
    } else {
        format!("http://{addr}")
    }
}

/// Parse `k=v` items into a map. Used for `--label`, `--env`.
fn parse_key_values(items: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in items {
        let (k, v) = item
            .split_once('=')
            .with_context(|| format!("expected k=v, got {item:?}"))?;
        if k.is_empty() {
            bail!("key must not be empty in {item:?}");
        }
        map.insert(k.to_string(), v.to_string());
    }
    Ok(map)
}

/// Parse `--port` items: `PORT[/tcp|udp]`, optionally prefixed with the
/// Machine's loopback address (`127.0.0.1:PORT[/proto]`) to keep the port on
/// the Machine itself. The number is the Service's own port (PRD 0002).
fn parse_machine_ports(items: &[String]) -> Result<Vec<MachinePort>> {
    let mut ports = Vec::new();
    for item in items {
        let (rest, protocol) = match item.rsplit_once('/') {
            Some((rest, "tcp")) => (rest, PortProtocol::Tcp),
            Some((rest, "udp")) => (rest, PortProtocol::Udp),
            Some((_, other)) => bail!("unknown protocol {other:?} in port {item:?}"),
            None => (item.as_str(), PortProtocol::Tcp),
        };
        let (bind, number) = match rest.split_once(':') {
            Some(("127.0.0.1", number)) => (PortBind::Loopback, number),
            Some((addr, _)) => bail!(
                "port {item:?}: bind address {addr:?} is not supported; use 127.0.0.1 (the Machine alone) or omit it"
            ),
            None => (PortBind::Any, rest),
        };
        let port: u16 = number
            .parse()
            .with_context(|| format!("port number in {item:?}"))?;
        ports.push(MachinePort {
            port,
            protocol,
            bind,
        });
    }
    Ok(ports)
}

/// Parse `--volume` items: `NAME:PATH`, where PATH is absolute.
fn parse_mounts(items: &[String]) -> Result<Vec<Mount>> {
    items
        .iter()
        .map(|item| {
            let (volume, path) = item
                .split_once(':')
                .with_context(|| format!("expected NAME:PATH, got {item:?}"))?;
            if volume.is_empty() || path.is_empty() {
                bail!("invalid volume mount {item:?}: expected NAME:PATH");
            }
            Ok(Mount {
                volume: volume.to_string(),
                path: path.to_string(),
            })
        })
        .collect()
}

fn parse_constraints(items: &[String]) -> Result<Vec<LabelConstraint>> {
    items
        .iter()
        .map(|item| {
            let (key, value) = item
                .split_once('=')
                .with_context(|| format!("expected k=v constraint, got {item:?}"))?;
            if key.is_empty() {
                bail!("constraint key must not be empty in {item:?}");
            }
            Ok(LabelConstraint {
                key: key.to_string(),
                value: value.to_string(),
            })
        })
        .collect()
}

/// Parse `machine label` changes: `k=v` adds, `k-` removes.
fn parse_label_changes(items: &[String]) -> Result<(BTreeMap<String, String>, Vec<String>)> {
    let mut add = BTreeMap::new();
    let mut remove = Vec::new();
    for item in items {
        if let Some(key) = item.strip_suffix('-') {
            if key.is_empty() || key.contains('=') {
                bail!("invalid label change {item:?}: expected k=v or k-");
            }
            remove.push(key.to_string());
        } else {
            let (k, v) = item
                .split_once('=')
                .with_context(|| format!("expected k=v or k-, got {item:?}"))?;
            if k.is_empty() {
                bail!("label key must not be empty in {item:?}");
            }
            add.insert(k.to_string(), v.to_string());
        }
    }
    Ok((add, remove))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_changes_parse_adds_and_removes() {
        let items: Vec<String> = ["gpu=true", "disk-", "=bad", "x=y-"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // The first two are valid; the rest must be rejected.
        let (add, remove) = parse_label_changes(&items[..2]).unwrap();
        assert_eq!(add.get("gpu").map(String::as_str), Some("true"));
        assert_eq!(remove, vec!["disk".to_string()]);
        assert!(parse_label_changes(&items[2..3]).is_err());
        assert!(parse_label_changes(&items[3..]).is_err());
    }

    #[test]
    fn machine_ports_parse_from_the_command_line() {
        let parsed = parse_machine_ports(&[
            "3425".to_string(),
            "3425/udp".to_string(),
            "127.0.0.1:3430".to_string(),
            "127.0.0.1:3430/udp".to_string(),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                MachinePort {
                    port: 3425,
                    protocol: PortProtocol::Tcp,
                    bind: PortBind::Any
                },
                MachinePort {
                    port: 3425,
                    protocol: PortProtocol::Udp,
                    bind: PortBind::Any
                },
                MachinePort {
                    port: 3430,
                    protocol: PortProtocol::Tcp,
                    bind: PortBind::Loopback
                },
                MachinePort {
                    port: 3430,
                    protocol: PortProtocol::Udp,
                    bind: PortBind::Loopback
                },
            ]
        );
        for bad in ["192.168.1.20:3425", "3425/sctp", "http", "70000"] {
            assert!(
                parse_machine_ports(&[bad.to_string()]).is_err(),
                "{bad} should be rejected"
            );
        }
    }

    #[test]
    fn volume_mounts_parse_from_the_command_line() {
        let parsed = parse_mounts(&["data:/config".to_string()]).unwrap();
        assert_eq!(
            parsed,
            vec![Mount {
                volume: "data".into(),
                path: "/config".into(),
            }]
        );
        assert_eq!(parsed[0].label(), "data:/config");
        for bad in ["data", ":/config", "data:"] {
            assert!(
                parse_mounts(&[bad.to_string()]).is_err(),
                "{bad} should be rejected"
            );
        }
    }

    #[test]
    fn urls_are_normalized() {
        assert_eq!(normalize_url("10.0.0.1:7777"), "http://10.0.0.1:7777");
        assert_eq!(normalize_url("http://host:1"), "http://host:1");
    }
}
