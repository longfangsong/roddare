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
use domain::{
    DeclaredFile, LabelConstraint, MachinePort, Mount, PortBind, PortProtocol, ServiceSpec,
};
use roddare_sdk::{COORDINATOR_PORT, Client as ApiClient};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_COORDINATOR: &str = "http://127.0.0.1:7777";

#[cfg(unix)]
static READY_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Tell the waiting parent that the daemon has finished starting (Coordinator
/// listeners bound and Keeper joined). A no-op in the foreground.
#[cfg(unix)]
pub(crate) fn notify_ready() {
    let fd = READY_FD.swap(-1, std::sync::atomic::Ordering::SeqCst);
    if fd >= 0 {
        unsafe {
            let byte = [1u8];
            let _ = libc::write(fd, byte.as_ptr().cast(), 1);
            libc::close(fd);
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn notify_ready() {}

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

    /// Access key for operating the cluster from outside (or for a Keeper to
    /// join). In-cluster Services need none.
    #[arg(long, global = true, env = "RODDARE_ACCESS_KEY")]
    access_key: Option<String>,

    /// File holding `RODDARE_ACCESS_KEY`, read when `--access-key` is not
    /// given and passed to the installed service.
    #[arg(long, global = true, env = "RODDARE_ACCESS_KEY_FILE")]
    access_key_file: Option<PathBuf>,

    /// PEM certificate to trust when the Coordinator's external listener uses
    /// TLS.
    #[arg(long, global = true, env = "RODDARE_COORDINATOR_CERT")]
    coordinator_cert: Option<PathBuf>,

    /// Run init/join in the foreground instead of detaching to the background.
    #[arg(long, global = true)]
    foreground: bool,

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
        /// PEM certificate for optional TLS on the external listener.
        #[arg(long)]
        tls_cert: Option<PathBuf>,
        /// PEM private key for optional TLS on the external listener.
        #[arg(long)]
        tls_key: Option<PathBuf>,
        /// Install and enable the boot service so the Coordinator and Keeper
        /// start at boot.
        #[arg(long)]
        install_service: bool,
    },
    /// Add a Machine to an existing cluster and run its Keeper.
    Join {
        /// Coordinator address, e.g. 192.168.1.10:7777. Defaults to
        /// `--coordinator`.
        coordinator_addr: Option<String>,
        /// Name of this Machine.
        #[arg(long)]
        name: String,
        /// Custom label for this Machine (k=v), repeatable.
        #[arg(long = "label", short = 'l')]
        labels: Vec<String>,
        /// Install and enable the boot service so the Keeper starts at boot.
        #[arg(long)]
        install_service: bool,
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
    /// Manage Access keys: named credentials for operating the cluster from
    /// outside.
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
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
// `Run` carries every declaration flag; the other variants are one name each.
#[allow(clippy::large_enum_variant)]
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
        /// Declared File to write into the Instance, as PATH=LOCAL_FILE: PATH is
        /// absolute inside the Instance, LOCAL_FILE's content is read now and
        /// sent inline. Repeatable. The file is read-only in the Instance.
        #[arg(long = "file")]
        files: Vec<String>,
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
    /// Install and enable the boot service (systemd or launchd) so this
    /// Machine runs roddare at boot.
    Install {
        /// Coordinator address for a Keeper (same as `join`).
        coordinator_addr: Option<String>,
        /// Name of this Machine.
        #[arg(long)]
        name: String,
        /// Address the Coordinator listens on (Coordinator role).
        #[arg(long)]
        listen: Option<String>,
        /// Desired state file (Coordinator role).
        #[arg(long)]
        state: Option<PathBuf>,
        /// Custom label for this Machine (k=v), repeatable.
        #[arg(long = "label", short = 'l')]
        labels: Vec<String>,
        /// PEM certificate for optional TLS on the external listener.
        #[arg(long)]
        tls_cert: Option<PathBuf>,
        /// PEM private key for optional TLS on the external listener.
        #[arg(long)]
        tls_key: Option<PathBuf>,
        /// Role to install: coordinator or keeper (inferred when omitted).
        #[arg(long)]
        role: Option<String>,
    },
    /// Remove the installed boot service for this Machine.
    Uninstall,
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

#[derive(Subcommand)]
enum KeyCmd {
    /// Create a named Access key; prints the key once.
    Create { name: String },
    /// List Access keys by name.
    Ls {
        /// Print the raw API response as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Revoke an Access key.
    Revoke { name: String },
}

fn main() -> Result<()> {
    // Both rustls providers are compiled in by our dependencies; pick one
    // explicitly so HTTPS clients and the optional TLS listener agree.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cli = Cli::parse();

    // `init` and `join` run as background daemons by default on both Linux and
    // macOS. The systemd unit (optional, Linux only) passes `--foreground` so
    // systemd itself supervises the process.
    let mut preset_init_key = None;
    if !cli.foreground && matches!(&cli.cmd, Cmd::Init { .. } | Cmd::Join { .. }) {
        if let Cmd::Init { state, .. } = &cli.cmd {
            let key = prepare_initial_access_key(state)?;
            if let Some(key) = &key {
                println!("Access key 'default': {key}");
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
            preset_init_key = key;
        }
        match daemonize()? {
            Daemonize::Parent => return Ok(()),
            Daemonize::Child => {}
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building Tokio runtime")?;
    runtime.block_on(async_main(cli, preset_init_key))
}

async fn async_main(cli: Cli, preset_init_key: Option<String>) -> Result<()> {
    let access_key = effective_access_key(&cli);
    let access_key_file = unit_access_key_file(&cli)?;
    let api = build_api_client(
        &cli.coordinator,
        access_key.as_deref(),
        cli.coordinator_cert.as_deref(),
    )?;
    match cli.cmd {
        Cmd::Init {
            name,
            listen,
            state,
            labels,
            tls_cert,
            tls_key,
            install_service,
        } => {
            cmd_init(
                name,
                listen,
                state,
                parse_key_values(&labels)?,
                access_key.clone(),
                cli.coordinator_cert.clone(),
                tls_cert,
                tls_key,
                install_service,
                preset_init_key,
                access_key_file.clone(),
            )
            .await
        }
        Cmd::Join {
            coordinator_addr,
            name,
            labels,
            install_service,
        } => {
            let coordinator = normalize_url(
                coordinator_addr
                    .as_deref()
                    .unwrap_or(cli.coordinator.as_str()),
            );
            let labels = parse_key_values(&labels)?;
            if install_service {
                let unit = build_keeper_unit(
                    &coordinator,
                    &name,
                    &labels,
                    cli.coordinator_cert.as_deref(),
                    &access_key_file,
                )?;
                install_unit(&unit, &access_key_file, access_key.as_deref())?;
            }
            let cfg = application::keeper::Config {
                machine: name,
                coordinator,
                labels,
                state_dir: default_state_dir(),
                access_key,
                coordinator_cert: cli.coordinator_cert.clone(),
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
                files,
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
                    files: parse_declared_files(&files)?,
                };
                client::upsert_service(&api, &spec).await
            }
            ServiceCmd::Ls { json } => client::list_services(&api, json).await,
            ServiceCmd::Show { name, json } => client::show_service(&api, &name, json).await,
            ServiceCmd::Rm { name } => client::remove_service(&api, &name).await,
            ServiceCmd::Install {
                coordinator_addr,
                name,
                listen,
                state,
                labels,
                tls_cert,
                tls_key,
                role,
            } => {
                let labels = parse_key_values(&labels)?;
                let coordinator_given = coordinator_addr.is_some()
                    || cli.coordinator != DEFAULT_COORDINATOR
                    || std::env::args().any(|a| a == "--coordinator");
                let role = match role.as_deref() {
                    Some("coordinator") | Some("init") => "coordinator",
                    Some("keeper") | Some("join") => "keeper",
                    Some(other) => {
                        bail!("unknown role {other:?}; expected coordinator or keeper")
                    }
                    None if listen.is_some()
                        || state.is_some()
                        || tls_cert.is_some()
                        || tls_key.is_some() =>
                    {
                        "coordinator"
                    }
                    None if coordinator_given => "keeper",
                    None => "coordinator",
                };
                let unit = if role == "coordinator" {
                    build_init_unit(
                        &name,
                        listen.as_deref().unwrap_or("127.0.0.1:7777"),
                        state
                            .as_deref()
                            .unwrap_or_else(|| Path::new("desired-state.json")),
                        &labels,
                        cli.coordinator_cert.as_deref(),
                        tls_cert.as_deref(),
                        tls_key.as_deref(),
                        &access_key_file,
                    )?
                } else {
                    let coordinator = normalize_url(
                        coordinator_addr
                            .as_deref()
                            .unwrap_or(cli.coordinator.as_str()),
                    );
                    build_keeper_unit(
                        &coordinator,
                        &name,
                        &labels,
                        cli.coordinator_cert.as_deref(),
                        &access_key_file,
                    )?
                };
                install_unit(&unit, &access_key_file, access_key.as_deref())
            }
            ServiceCmd::Uninstall => {
                infra::service::uninstall()?;
                println!("service unit removed");
                Ok(())
            }
        },
        Cmd::Machine { cmd } => match cmd {
            MachineCmd::Ls { json } => client::list_machines(&api, json).await,
            MachineCmd::Label { machine, changes } => {
                let (add, remove) = parse_label_changes(&changes)?;
                client::label_machine(&api, &machine, add, remove).await
            }
        },
        Cmd::Volume { cmd } => match cmd {
            VolumeCmd::Create { name, on } => client::create_volume(&api, &name, &on).await,
            VolumeCmd::Ls { json } => client::list_volumes(&api, json).await,
            VolumeCmd::Rm { name } => client::remove_volume(&api, &name).await,
        },
        Cmd::Key { cmd } => match cmd {
            KeyCmd::Create { name } => client::create_key(&api, &name).await,
            KeyCmd::Ls { json } => client::list_keys(&api, json).await,
            KeyCmd::Revoke { name } => client::revoke_key(&api, &name).await,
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
#[allow(clippy::too_many_arguments)]
async fn cmd_init(
    name: String,
    listen: String,
    state_path: PathBuf,
    labels: BTreeMap<String, String>,
    access_key: Option<String>,
    coordinator_cert: Option<PathBuf>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    install_service: bool,
    preset_key: Option<String>,
    access_key_file: PathBuf,
) -> Result<()> {
    let mut desired = domain::load(&state_path).await?;
    let initial_key = if desired.access_keys.is_empty() {
        let key = desired
            .create_access_key("default".to_string())
            .map_err(anyhow::Error::msg)?;
        domain::save_atomic(&state_path, &desired).await?;
        println!("Access key 'default': {key}");
        Some(key)
    } else {
        None
    };
    let keeper_key = access_key.or(preset_key).or(initial_key);

    if install_service {
        let key_file = access_key_file;
        let unit = build_init_unit(
            &name,
            &listen,
            &state_path,
            &labels,
            coordinator_cert.as_deref(),
            tls_cert.as_deref(),
            tls_key.as_deref(),
            &key_file,
        )?;
        install_unit(&unit, &key_file, keeper_key.as_deref())?;
    }

    let coord = Arc::new(application::coordinator::CoordinatorAppService::new(
        state_path.clone(),
        desired,
        name.clone(),
    ));
    // Place anything left unassigned by a previous run.
    coord.place_unassigned_services().await?;

    let app = application::coordinator::router(coord.clone());
    let tls_cert_for_keeper = tls_cert.clone();
    let tls = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => Some((cert, key)),
        (None, None) => None,
        _ => bail!("--tls-cert and --tls-key must be given together"),
    };
    let tls_enabled = tls.is_some();

    let external_addr: SocketAddr = listen
        .parse()
        .with_context(|| format!("invalid listen address {listen}"))?;
    let wildcard_same_port =
        external_addr.ip().is_unspecified() && external_addr.port() == COORDINATOR_PORT;

    if wildcard_same_port {
        // The internal listener owns the bridge gateway on port 7777, so the
        // external wildcard binds loopback now and the Machine's LAN address
        // once the Keeper reports it (ADR 0008).
        let loopback = SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            external_addr.port(),
        );
        let listener = tokio::net::TcpListener::bind(loopback)
            .await
            .with_context(|| format!("binding {loopback}"))?;
        let router = app.clone();
        let tls_clone = tls.clone();
        tokio::spawn(async move {
            if let Err(e) = serve_external(router, listener, tls_clone).await {
                eprintln!("roddare: external Coordinator listener stopped: {e:#}");
            }
        });
        let router = app.clone();
        let coord = coord.clone();
        let tls_clone = tls.clone();
        tokio::spawn(async move {
            loop {
                if let Some(ip) = coord.own_lan_ip().await
                    && let Ok(ip) = ip.parse::<std::net::Ipv4Addr>()
                    && ip != std::net::Ipv4Addr::LOCALHOST
                {
                    let addr = SocketAddr::new(std::net::IpAddr::V4(ip), COORDINATOR_PORT);
                    if let Ok(listener) = tokio::net::TcpListener::bind(addr).await {
                        if let Err(e) =
                            serve_external(router.clone(), listener, tls_clone.clone()).await
                        {
                            eprintln!("roddare: external LAN listener stopped: {e:#}");
                        }
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    } else {
        let listener = tokio::net::TcpListener::bind(external_addr)
            .await
            .with_context(|| format!("binding {listen}"))?;
        let router = app.clone();
        tokio::spawn(async move {
            if let Err(e) = serve_external(router, listener, tls).await {
                eprintln!("roddare: external Coordinator listener stopped: {e:#}");
            }
        });
    }

    // Internal listener: always on this Machine's bridge gateway, once its
    // subnet index is known and the bridge exists (ADR 0008).
    {
        let router = app.clone();
        let coord = coord.clone();
        tokio::spawn(async move {
            loop {
                if let Some(index) = coord.own_subnet_index().await {
                    let addr: SocketAddr = format!("10.{index}.0.1:{COORDINATOR_PORT}")
                        .parse()
                        .expect("bridge gateway address");
                    if let Ok(listener) = tokio::net::TcpListener::bind(addr).await {
                        eprintln!("roddare: Coordinator internal listener on http://{addr}");
                        let make = router
                            .clone()
                            .into_make_service_with_connect_info::<SocketAddr>();
                        if let Err(e) = axum::serve(listener, make).await {
                            eprintln!("roddare: internal Coordinator listener stopped: {e:#}");
                        }
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }

    eprintln!(
        "roddare: Coordinator listening on {}, state file {}",
        listen,
        state_path.display()
    );

    // The Keeper of the first Machine talks to the local Coordinator. A
    // wildcard listen address still means 127.0.0.1 for this connection.
    let port = external_addr.port();
    let scheme = if tls_enabled { "https" } else { "http" };
    let keeper_url = format!("{scheme}://127.0.0.1:{port}");

    let keeper_cert = coordinator_cert.or(tls_cert_for_keeper);
    let keeper = application::keeper::run(application::keeper::Config {
        machine: name,
        coordinator: keeper_url,
        labels,
        state_dir: default_state_dir(),
        access_key: keeper_key,
        coordinator_cert: keeper_cert,
    });
    // SIGTERM/SIGINT shut the process down cleanly. Instances keep running
    // (ADR 0003); a restarted Coordinator adopts them from its state dir.
    tokio::select! {
        res = keeper => res,
        _ = shutdown_signal() => Ok(()),
    }
}

/// Generate and persist the initial Access key before detaching, so the
/// operator still sees it on stdout even though the daemon's own output goes
/// to its log file. The child loads the saved state and uses the key passed
/// through memory (and, for `--install-service`, the key file).
fn prepare_initial_access_key(state_path: &Path) -> Result<Option<String>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building Tokio runtime")?;
    runtime.block_on(async {
        let mut desired = domain::load(state_path).await?;
        if desired.access_keys.is_empty() {
            let key = desired
                .create_access_key("default".to_string())
                .map_err(anyhow::Error::msg)?;
            domain::save_atomic(state_path, &desired).await?;
            Ok(Some(key))
        } else {
            Ok(None)
        }
    })
}

enum Daemonize {
    Parent,
    Child,
}

/// Detach `init`/`join` into the background. The parent waits until the child
/// reports that it is ready (or exits with an error), then returns; the child
/// starts a new session and sends its output to `<state-dir>/roddare.log` so
/// it keeps running after the terminal closes.
#[cfg(unix)]
fn daemonize() -> Result<Daemonize> {
    use std::os::unix::io::AsRawFd;

    let log_path = daemon_log_path()?;

    let mut ready_pipe = [0i32; 2];
    if unsafe { libc::pipe(ready_pipe.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error()).context("creating daemon readiness pipe");
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        unsafe {
            libc::close(ready_pipe[0]);
            libc::close(ready_pipe[1]);
        }
        return Err(std::io::Error::last_os_error()).context("forking roddare daemon");
    }
    if pid > 0 {
        unsafe { libc::close(ready_pipe[1]) };
        let mut byte = 0u8;
        let n = loop {
            let n = unsafe { libc::read(ready_pipe[0], (&mut byte as *mut u8).cast(), 1) };
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break n;
        };
        unsafe { libc::close(ready_pipe[0]) };
        if n > 0 {
            return Ok(Daemonize::Parent);
        }
        let mut status = 0i32;
        unsafe { libc::waitpid(pid, &mut status, 0) };
        bail!("roddare daemon failed to start; see {}", log_path.display());
    }

    unsafe { libc::close(ready_pipe[0]) };
    READY_FD.store(ready_pipe[1], std::sync::atomic::Ordering::SeqCst);
    if unsafe { libc::setsid() } < 0 {
        return Err(std::io::Error::last_os_error()).context("detaching roddare daemon");
    }
    let devnull = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
        .context("opening /dev/null")?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening log file {}", log_path.display()))?;
    unsafe {
        libc::dup2(devnull.as_raw_fd(), libc::STDIN_FILENO);
        libc::dup2(log.as_raw_fd(), libc::STDOUT_FILENO);
        libc::dup2(log.as_raw_fd(), libc::STDERR_FILENO);
    }
    Ok(Daemonize::Child)
}

#[cfg(unix)]
fn daemon_log_path() -> Result<PathBuf> {
    let mut last_error = None;
    for dir in [default_state_dir(), std::env::temp_dir()] {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            last_error = Some(anyhow::anyhow!(
                "creating log directory {}: {e}",
                dir.display()
            ));
            continue;
        }
        let path = dir.join("roddare.log");
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(e) => {
                last_error = Some(anyhow::anyhow!("opening log file {}: {e}", path.display()));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no writable log directory")))
}

#[cfg(not(unix))]
fn daemonize() -> Result<Daemonize> {
    Ok(Daemonize::Child)
}

/// The Access key this process runs with: `--access-key`, or the key file the
/// installed service also reads.
fn effective_access_key(cli: &Cli) -> Option<String> {
    cli.access_key.clone().or_else(|| {
        let path = cli
            .access_key_file
            .clone()
            .unwrap_or_else(infra::service::default_access_key_file);
        infra::service::read_access_key_file(&path).ok()
    })
}

/// The Access key file the service will read, made absolute because a service
/// does not start in the operator's working directory.
fn unit_access_key_file(cli: &Cli) -> Result<PathBuf> {
    let path = cli
        .access_key_file
        .clone()
        .unwrap_or_else(infra::service::default_access_key_file);
    absolute_path(&path)
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path)
        .with_context(|| format!("resolving absolute path for {}", path.display()))
}

fn display_absolute(path: &Path) -> Result<String> {
    Ok(absolute_path(path)?.display().to_string())
}

fn unit_environment() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if let Ok(dir) = std::env::var("RODDARE_STATE_DIR")
        && let Ok(path) = absolute_path(Path::new(&dir))
    {
        env.insert("RODDARE_STATE_DIR".to_string(), path.display().to_string());
    }
    env
}

fn push_global_unit_args(
    args: &mut Vec<String>,
    coordinator_cert: Option<&Path>,
    access_key_file: &Path,
) -> Result<()> {
    // The service manager supervises the foreground process, so it must not
    // fork itself.
    args.push("--foreground".to_string());
    args.push("--access-key-file".to_string());
    args.push(display_absolute(access_key_file)?);
    if let Some(cert) = coordinator_cert {
        args.push("--coordinator-cert".to_string());
        args.push(display_absolute(cert)?);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_init_unit(
    name: &str,
    listen: &str,
    state_path: &Path,
    labels: &BTreeMap<String, String>,
    coordinator_cert: Option<&Path>,
    tls_cert: Option<&Path>,
    tls_key: Option<&Path>,
    access_key_file: &Path,
) -> Result<infra::service::Unit> {
    let mut args = Vec::new();
    push_global_unit_args(&mut args, coordinator_cert, access_key_file)?;
    args.push("init".to_string());
    args.push("--name".to_string());
    args.push(name.to_string());
    args.push("--listen".to_string());
    args.push(listen.to_string());
    args.push("--state".to_string());
    args.push(display_absolute(state_path)?);
    for (key, value) in labels {
        args.push("--label".to_string());
        args.push(format!("{key}={value}"));
    }
    if let Some(cert) = tls_cert {
        args.push("--tls-cert".to_string());
        args.push(display_absolute(cert)?);
    }
    if let Some(key) = tls_key {
        args.push("--tls-key".to_string());
        args.push(display_absolute(key)?);
    }
    Ok(infra::service::Unit {
        description: format!("roddare Coordinator and Keeper for {name}"),
        executable: std::env::current_exe().context("locating the roddare executable")?,
        args,
        environment: unit_environment(),
        log_file: default_state_dir().join("roddare.log"),
    })
}

fn build_keeper_unit(
    coordinator: &str,
    name: &str,
    labels: &BTreeMap<String, String>,
    coordinator_cert: Option<&Path>,
    access_key_file: &Path,
) -> Result<infra::service::Unit> {
    let mut args = vec!["--coordinator".to_string(), coordinator.to_string()];
    push_global_unit_args(&mut args, coordinator_cert, access_key_file)?;
    args.push("join".to_string());
    args.push("--name".to_string());
    args.push(name.to_string());
    for (key, value) in labels {
        args.push("--label".to_string());
        args.push(format!("{key}={value}"));
    }
    Ok(infra::service::Unit {
        description: format!("roddare Keeper for {name}"),
        executable: std::env::current_exe().context("locating the roddare executable")?,
        args,
        environment: unit_environment(),
        log_file: default_state_dir().join("roddare.log"),
    })
}

fn install_unit(
    unit: &infra::service::Unit,
    key_file: &Path,
    access_key: Option<&str>,
) -> Result<()> {
    infra::service::install(unit, access_key.map(|key| (key_file, key)))?;
    Ok(())
}

/// Serve the external listener, with TLS when the operator supplied a
/// certificate and key.
async fn serve_external(
    router: axum::Router,
    listener: tokio::net::TcpListener,
    tls: Option<(PathBuf, PathBuf)>,
) -> Result<()> {
    let make = router.into_make_service_with_connect_info::<SocketAddr>();
    match tls {
        Some((cert, key)) => {
            use axum::serve::ListenerExt;
            let listener = infra::tls::TlsListener::new(listener, &cert, &key)?;
            let listener = listener.tap_io(|_| {});
            axum::serve(listener, make)
                .await
                .context("external TLS Coordinator server error")
        }
        None => axum::serve(listener, make)
            .await
            .context("external Coordinator server error"),
    }
}

/// Build the SDK client used by the command line.
fn build_api_client(
    coordinator: &str,
    access_key: Option<&str>,
    cert_path: Option<&Path>,
) -> Result<ApiClient> {
    let mut client = ApiClient::at(&normalize_url(coordinator));
    if let Some(key) = access_key {
        client = client.access_key(key);
    }
    if let Some(path) = cert_path {
        let pem = std::fs::read(path)
            .with_context(|| format!("reading Coordinator certificate {}", path.display()))?;
        client = client
            .certificate_pem(&pem)
            .map_err(|e| anyhow::anyhow!(e))?;
    }
    Ok(client)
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

/// Parse `--file` items: `PATH=LOCAL_FILE`, where PATH is absolute inside the
/// Instance and LOCAL_FILE's content is read now and sent inline (PRD 0006).
fn parse_declared_files(items: &[String]) -> Result<Vec<DeclaredFile>> {
    items
        .iter()
        .map(|item| {
            let Some((path, local)) = item.split_once('=') else {
                bail!("invalid Declared File {item:?}: expected PATH=LOCAL_FILE");
            };
            if path.is_empty() || local.is_empty() {
                bail!("invalid Declared File {item:?}: expected PATH=LOCAL_FILE");
            }
            let content = std::fs::read_to_string(local)
                .with_context(|| format!("reading {local} for Declared File {path}"))?;
            Ok(DeclaredFile {
                path: path.to_string(),
                content,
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
    fn declared_files_parse_from_the_command_line() {
        let local =
            std::env::temp_dir().join(format!("roddare-cli-file-{}.yaml", std::process::id()));
        std::fs::write(&local, "listen: 8080\n").unwrap();
        let item = format!("/etc/app/config.yaml={}", local.display());
        let parsed = parse_declared_files(&[item]).unwrap();
        assert_eq!(
            parsed,
            vec![DeclaredFile {
                path: "/etc/app/config.yaml".into(),
                content: "listen: 8080\n".into(),
            }]
        );
        assert_eq!(parsed[0].label(), "/etc/app/config.yaml");
        let _ = std::fs::remove_file(&local);

        for bad in ["config.yaml", "=/etc/x", "/etc/x="] {
            assert!(
                parse_declared_files(&[bad.to_string()]).is_err(),
                "{bad} should be rejected"
            );
        }
        // A missing local file is an error, not an empty Declared File.
        assert!(parse_declared_files(&["/etc/x=/no/such/file".to_string()]).is_err());
    }

    #[test]
    fn urls_are_normalized() {
        assert_eq!(normalize_url("10.0.0.1:7777"), "http://10.0.0.1:7777");
        assert_eq!(normalize_url("http://host:1"), "http://host:1");
    }

    #[test]
    fn init_and_join_daemonize_unless_foreground_is_given() {
        let init = Cli::try_parse_from(["roddare", "init", "--name", "m1"]).unwrap();
        assert!(!init.foreground);
        let join = Cli::try_parse_from(["roddare", "join", "--name", "m2"]).unwrap();
        assert!(!join.foreground);

        let init_fg =
            Cli::try_parse_from(["roddare", "init", "--name", "m1", "--foreground"]).unwrap();
        assert!(init_fg.foreground);
        let join_fg =
            Cli::try_parse_from(["roddare", "--foreground", "join", "--name", "m2"]).unwrap();
        assert!(join_fg.foreground);
    }

    #[test]
    fn service_units_supervise_foreground_processes() {
        let labels = BTreeMap::from([("gpu".to_string(), "true".to_string())]);
        let key_file = Path::new("/etc/roddare/access-key");
        let keeper =
            build_keeper_unit("http://10.0.0.1:7777", "m2", &labels, None, key_file).unwrap();
        assert!(keeper.args.contains(&"--foreground".to_string()));
        assert!(keeper.args.contains(&"--coordinator".to_string()));
        assert!(keeper.args.contains(&"--name".to_string()));
        assert!(keeper.args.contains(&"--label".to_string()));

        let init = build_init_unit(
            "m1",
            "127.0.0.1:7777",
            Path::new("/tmp/desired-state.json"),
            &labels,
            None,
            None,
            None,
            key_file,
        )
        .unwrap();
        assert!(init.args.contains(&"--foreground".to_string()));
        assert!(init.args.contains(&"--access-key-file".to_string()));
        assert!(init.args.contains(&"--listen".to_string()));
        assert!(init.args.contains(&"--state".to_string()));
    }
}
