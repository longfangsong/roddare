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
    DeclaredFile, EnvValue, FileContent, LabelConstraint, MachinePort, Mount, PortBind,
    PortProtocol, SecretRef, ServiceSpec,
};
use roddare_sdk::Client as ApiClient;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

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

    /// PEM certificate to trust when the Coordinator's external listener uses
    /// TLS.
    #[arg(long, global = true, env = "RODDARE_COORDINATOR_CERT")]
    coordinator_cert: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
// The subcommands carry the declaration flags; the other variants are one name
// each.
#[allow(clippy::large_enum_variant)]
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
    /// Submit a declaration file: create what is new, replace what it declares.
    Apply {
        /// The declaration file to submit (YAML or JSON).
        #[arg(short = 'f', long = "file")]
        file: PathBuf,
        /// Report what would be added and changed without applying it.
        #[arg(long)]
        dry_run: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove everything a declaration file names.
    Delete {
        /// The declaration file naming what to remove.
        #[arg(short = 'f', long = "file")]
        file: PathBuf,
    },
    /// Export the whole Desired state as a declaration file.
    Export {
        /// Write to this file instead of standard output.
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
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
    /// Manage Secrets: named sensitive values referenced by Services.
    Secret {
        #[command(subcommand)]
        cmd: SecretCmd,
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
        /// Also bring up the IPv6 bridge gateway fe00:<index>::1.
        #[arg(long)]
        ipv6: bool,
    },
    /// Allocate a namespace + address for one Service and print them as JSON.
    InstanceUp {
        /// Service name; also names its namespace and veth.
        service: String,
        /// This Machine's subnet index.
        #[arg(long)]
        subnet_index: u8,
        /// Also assign an IPv6 address on fe00:<index>::/64.
        #[arg(long)]
        ipv6: bool,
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
        /// Environment variable (K=V), repeatable. A value of `secret:NAME`
        /// references a Secret instead of writing the value inline.
        #[arg(long = "env")]
        env: Vec<String>,
        /// Environment variable whose value comes from a Secret, as NAME=SECRET.
        /// Repeatable.
        #[arg(long = "env-secret", visible_alias = "secret-env")]
        env_secrets: Vec<String>,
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
        /// Declared File whose content comes from a Secret, as PATH=SECRET:
        /// PATH is absolute inside the Instance and SECRET's value is mounted
        /// read-only. Repeatable.
        #[arg(long = "file-secret")]
        file_secrets: Vec<String>,
        /// Host device node under /dev to expose at the same path in the
        /// Instance, read-write. Repeatable.
        #[arg(long = "device")]
        devices: Vec<String>,
        /// Add a Linux capability to the container, e.g. SYS_ADMIN or
        /// CAP_NET_ADMIN. Repeatable.
        #[arg(long = "cap-add")]
        cap_add: Vec<String>,
        /// Size of the Instance's /dev/shm tmpfs, e.g. 2g or 512m. Defaults to
        /// 64MB.
        #[arg(long = "shm-size")]
        shm_size: Option<String>,
        /// Resource limit NAME=VALUE (e.g. memlock=-1), with soft and hard set
        /// to VALUE; -1 means unlimited. Repeatable.
        #[arg(long = "ulimit")]
        ulimits: Vec<String>,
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
    /// Show a Service's logs (stdout and stderr).
    #[command(alias = "log")]
    Logs {
        /// Unique Service name.
        name: String,
        /// Show the previous Instance's logs instead of the current one.
        #[arg(short = 'p', long)]
        previous: bool,
        /// Only show the last N lines.
        #[arg(long)]
        tail: Option<usize>,
        /// Keep following new output.
        #[arg(short = 'f', long)]
        follow: bool,
    },
    /// Remove a Service.
    Rm { name: String },
    /// Run a command inside a Service's Instance.
    Exec {
        /// Unique Service name.
        name: String,
        /// Keep stdin open and forward it to the command.
        #[arg(short = 'i', long = "interactive")]
        interactive: bool,
        /// Allocate a pseudo-TTY for the command.
        #[arg(short = 't', long = "tty")]
        tty: bool,
        /// Command to run, after `--`.
        #[arg(last = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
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
enum SecretCmd {
    /// Create or replace a Secret's value.
    Set {
        name: String,
        /// Secret value; if omitted, read from stdin.
        #[arg(value_name = "VALUE")]
        value: Option<String>,
        /// Secret value as an option instead of a positional argument.
        #[arg(long = "value", value_name = "VALUE", conflicts_with = "value")]
        value_option: Option<String>,
    },
    /// Create a new Secret; fails if it already exists.
    Create {
        name: String,
        #[arg(value_name = "VALUE")]
        value: Option<String>,
        #[arg(long = "value", value_name = "VALUE", conflicts_with = "value")]
        value_option: Option<String>,
    },
    /// Replace an existing Secret's value.
    Update {
        name: String,
        #[arg(value_name = "VALUE")]
        value: Option<String>,
        #[arg(long = "value", value_name = "VALUE", conflicts_with = "value")]
        value_option: Option<String>,
    },
    /// List Secrets by name and their referencing Services.
    Ls {
        /// Print the raw API response as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Show one Secret's name and referencing Services (never its value).
    Show {
        name: String,
        /// Print the raw API response as JSON instead of a readable listing.
        #[arg(long)]
        json: bool,
    },
    /// Remove a Secret.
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

#[tokio::main]
async fn main() -> Result<()> {
    // Both rustls providers are compiled in by our dependencies; pick one
    // explicitly so HTTPS clients and the optional TLS listener agree.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cli = Cli::parse();
    let api = build_api_client(
        &cli.coordinator,
        cli.access_key.as_deref(),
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
        } => {
            cmd_init(
                name,
                listen,
                state,
                parse_key_values(&labels)?,
                cli.coordinator_cert.clone(),
                tls_cert,
                tls_key,
            )
            .await
        }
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
                access_key: cli
                    .access_key
                    .clone()
                    .or_else(|| local_access_key(&coordinator_addr)),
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
        Cmd::Apply {
            file,
            dry_run,
            json,
        } => client::apply_declarations(&api, &file, dry_run, json).await,
        Cmd::Delete { file } => client::delete_declarations(&api, &file).await,
        Cmd::Export { output } => client::export_desired_state(&api, output.as_deref()).await,
        Cmd::Service { cmd } => match cmd {
            ServiceCmd::Run {
                name,
                image,
                env,
                env_secrets,
                user,
                on,
                constraints,
                ports,
                volumes,
                files,
                file_secrets,
                devices,
                cap_add,
                shm_size,
                ulimits,
                command,
            } => {
                let mut parsed_env = parse_env(&env)?;
                for (key, secret) in parse_secret_env(&env_secrets)? {
                    parsed_env.insert(key, secret);
                }
                let mut declared_files = parse_declared_files(&files)?;
                declared_files.extend(parse_file_secrets(&file_secrets)?);
                let spec = ServiceSpec {
                    name,
                    image,
                    command: if command.is_empty() {
                        None
                    } else {
                        Some(command)
                    },
                    env: parsed_env,
                    user,
                    on,
                    constraints: parse_constraints(&constraints)?,
                    ports: parse_machine_ports(&ports)?,
                    mounts: parse_mounts(&volumes)?,
                    files: declared_files,
                    devices,
                    cap_add,
                    shm_size,
                    ulimits: parse_ulimits(&ulimits)?,
                };
                client::upsert_service(&api, &spec).await
            }
            ServiceCmd::Ls { json } => client::list_services(&api, json).await,
            ServiceCmd::Show { name, json } => client::show_service(&api, &name, json).await,
            ServiceCmd::Logs {
                name,
                previous,
                tail,
                follow,
            } => client::show_logs(&api, &name, previous, tail, follow).await,
            ServiceCmd::Rm { name } => client::remove_service(&api, &name).await,
            ServiceCmd::Exec {
                name,
                interactive,
                tty,
                command,
            } => {
                if command.is_empty() {
                    bail!("service exec needs a command after `--`");
                }
                if interactive || tty {
                    client::exec_service_stream(&api, &name, &command, interactive, tty).await
                } else {
                    client::exec_service(&api, &name, &command).await
                }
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
        Cmd::Secret { cmd } => match cmd {
            SecretCmd::Set {
                name,
                value,
                value_option,
            } => {
                let value = read_secret_value(value, value_option)?;
                client::set_secret(&api, &name, &value).await
            }
            SecretCmd::Create {
                name,
                value,
                value_option,
            } => {
                let value = read_secret_value(value, value_option)?;
                client::create_secret(&api, &name, &value).await
            }
            SecretCmd::Update {
                name,
                value,
                value_option,
            } => {
                let value = read_secret_value(value, value_option)?;
                client::update_secret(&api, &name, &value).await
            }
            SecretCmd::Ls { json } => client::list_secrets(&api, json).await,
            SecretCmd::Show { name, json } => client::show_secret(&api, &name, json).await,
            SecretCmd::Rm { name } => client::remove_secret(&api, &name).await,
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
            NetworkCmd::BridgeUp { subnet_index, ipv6 } => {
                infra::network::ensure_bridge(subnet_index, ipv6)?;
                println!(
                    "bridge {} up ({}{})",
                    infra::network::BRIDGE_NAME,
                    infra::network::gateway_ipv4_for(subnet_index),
                    if ipv6 {
                        format!(", {}", infra::network::gateway_ipv6_for(subnet_index))
                    } else {
                        String::new()
                    }
                );
                Ok(())
            }
            NetworkCmd::InstanceUp {
                service,
                subnet_index,
                ipv6,
                state_dir,
            } => {
                let net = infra::network::setup_instance(&service, &state_dir, subnet_index, ipv6)?;
                println!("{}", serde_json::to_string(&net)?);
                Ok(())
            }
            NetworkCmd::InstanceDown { service, state_dir } => {
                infra::network::teardown_instance(&service, &state_dir)?;
                println!("instance '{service}' network removed");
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
    coordinator_cert: Option<PathBuf>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
) -> Result<()> {
    let listen: SocketAddr = listen
        .parse()
        .with_context(|| format!("invalid listen address {listen}"))?;
    let keeper_cert = coordinator_cert.or(tls_cert.clone());
    let tls = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => Some((cert, key)),
        (None, None) => None,
        _ => bail!("--tls-cert and --tls-key must be given together"),
    };
    // The Keeper of the first Machine talks to the local Coordinator.
    let local = application::coordinator::start(application::coordinator::Config {
        machine: name.clone(),
        listen,
        state_path,
        tls,
    })
    .await?;
    let keeper = application::keeper::run(application::keeper::Config {
        machine: name,
        coordinator: local.url,
        labels,
        state_dir: default_state_dir(),
        access_key: Some(local.access_key),
        coordinator_cert: keeper_cert,
    });
    // SIGTERM/SIGINT shut the process down cleanly. Instances keep running
    // (ADR 0003); a restarted Coordinator adopts them from its state dir.
    tokio::select! {
        res = keeper => res,
        _ = shutdown_signal() => Ok(()),
    }
}

/// Build the SDK client used by the command line.
fn build_api_client(
    coordinator: &str,
    access_key: Option<&str>,
    cert_path: Option<&Path>,
) -> Result<ApiClient> {
    let mut client = ApiClient::at(&normalize_url(coordinator));
    let key = access_key
        .map(str::to_string)
        .or_else(|| local_access_key(coordinator));
    if let Some(key) = key {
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

/// The Access key for a command that was not given one: a key file named by
/// `RODDARE_ACCESS_KEY_FILE`, or, when the Coordinator is on this Machine, the
/// key the Coordinator created and saved on disk (ADR 0008).
fn local_access_key(coordinator: &str) -> Option<String> {
    if let Some(path) = std::env::var_os("RODDARE_ACCESS_KEY_FILE").filter(|p| !p.is_empty())
        && let Some(key) = infra::access_key_file::read(Path::new(&path))
    {
        return Some(key);
    }
    if !is_local_coordinator(coordinator) {
        return None;
    }
    infra::access_key_file::local_paths()
        .into_iter()
        .find_map(|path| infra::access_key_file::read(&path))
}

/// Whether the Coordinator address points at this Machine itself.
fn is_local_coordinator(coordinator: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(&normalize_url(coordinator)) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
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

/// Parse `--env` items: `K=V` is a literal value, `K=secret:NAME` references a
/// Secret, and a JSON object value (`{"secret":"NAME"}`) also references one. Any
/// other JSON is a literal, but one that has more beside `secret` could be meant
/// either way and is refused.
fn parse_env(items: &[String]) -> Result<BTreeMap<String, EnvValue>> {
    let mut map = BTreeMap::new();
    for item in items {
        let (k, v) = item
            .split_once('=')
            .with_context(|| format!("expected k=v, got {item:?}"))?;
        if k.is_empty() {
            bail!("key must not be empty in {item:?}");
        }
        let value = if let Some(secret) = v.strip_prefix("secret:") {
            EnvValue::Secret(SecretRef {
                secret: secret.to_string(),
            })
        } else if v.starts_with('{')
            && let Ok(value) = serde_json::from_str::<EnvValue>(v)
        {
            let object: serde_json::Map<String, serde_json::Value> = serde_json::from_str(v)?;
            if let Some(field) = object.keys().find(|field| *field != "secret") {
                bail!("{k}: a reference to a Secret has no field {field:?}");
            }
            value
        } else {
            EnvValue::Literal(v.to_string())
        };
        map.insert(k.to_string(), value);
    }
    Ok(map)
}

/// Parse `--env-secret` items: `NAME=SECRET`, yielding a Secret reference.
fn parse_secret_env(items: &[String]) -> Result<BTreeMap<String, EnvValue>> {
    let mut map = BTreeMap::new();
    for item in items {
        let (k, secret) = item
            .split_once('=')
            .with_context(|| format!("expected NAME=SECRET, got {item:?}"))?;
        if k.is_empty() || secret.is_empty() {
            bail!("expected NAME=SECRET, got {item:?}");
        }
        map.insert(
            k.to_string(),
            EnvValue::Secret(SecretRef {
                secret: secret.to_string(),
            }),
        );
    }
    Ok(map)
}

/// Read a Secret value from the positional argument, `--value`, or stdin.
fn read_secret_value(value: Option<String>, value_option: Option<String>) -> Result<String> {
    if let Some(value) = value.or(value_option) {
        return Ok(value);
    }
    use std::io::Read;
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("reading Secret value from stdin")?;
    Ok(input.trim_end_matches(['\r', '\n']).to_string())
}

/// Parse `k=v` items into a map. Used for `--label`.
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
        let (bind, number) = if let Some(number) = rest.strip_prefix("127.0.0.1:") {
            (PortBind::Loopback, number)
        } else if rest.contains(':') {
            bail!(
                "port {item:?}: bind address is not supported; use 127.0.0.1 (the Machine alone) or omit it"
            )
        } else {
            (PortBind::Any, rest)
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
                content: FileContent::Inline(content),
            })
        })
        .collect()
}

/// Parse `--file-secret` items: `PATH=SECRET`, where PATH is absolute inside the
/// Instance and SECRET names the Secret whose value becomes the file's content.
fn parse_file_secrets(items: &[String]) -> Result<Vec<DeclaredFile>> {
    items
        .iter()
        .map(|item| {
            let Some((path, secret)) = item.split_once('=') else {
                bail!("invalid Declared File {item:?}: expected PATH=SECRET");
            };
            if path.is_empty() || secret.is_empty() {
                bail!("invalid Declared File {item:?}: expected PATH=SECRET");
            }
            Ok(DeclaredFile {
                path: path.to_string(),
                content: FileContent::Secret(SecretRef {
                    secret: secret.to_string(),
                }),
            })
        })
        .collect()
}

/// Parse `--ulimit` items: `NAME=VALUE`, where VALUE is -1 (unlimited) or a
/// non-negative number. Soft and hard limits are set to the same value.
fn parse_ulimits(items: &[String]) -> Result<BTreeMap<String, i64>> {
    let mut limits = BTreeMap::new();
    for item in items {
        let (name, value) = item
            .split_once('=')
            .with_context(|| format!("expected NAME=VALUE ulimit, got {item:?}"))?;
        if name.is_empty() || value.is_empty() {
            bail!("invalid ulimit {item:?}: expected NAME=VALUE");
        }
        let value: i64 = value
            .parse()
            .with_context(|| format!("ulimit value in {item:?}"))?;
        limits.insert(name.to_string(), value);
    }
    Ok(limits)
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
    fn only_loopback_coordinator_addresses_are_local() {
        for local in [
            "127.0.0.1:7777",
            "http://127.0.0.1:7777",
            "http://localhost:7777",
            "http://localhost.:7777",
            "http://[::1]:7777",
            "http://0.0.0.0:7777",
        ] {
            assert!(is_local_coordinator(local), "{local}");
        }
        for remote in [
            "192.168.1.10:7777",
            "http://example.com:7777",
            "http://[::2]:7777",
        ] {
            assert!(!is_local_coordinator(remote), "{remote}");
        }
    }

    #[test]
    fn an_env_reference_with_more_beside_the_secret_is_refused() {
        let env = |value: &str| parse_env(&[format!("A={value}")]).map(|mut env| env.remove("A"));
        let secret = EnvValue::Secret(SecretRef {
            secret: "pw".to_string(),
        });
        assert_eq!(env(r#"{"secret":"pw"}"#).unwrap(), Some(secret));
        let json = r#"{"level":"debug"}"#;
        assert_eq!(env(json).unwrap(), Some(json.into()));
        let refused = env(r#"{"secret":"pw","key":"a"}"#).unwrap_err();
        assert!(refused.to_string().contains("key"), "{refused}");
    }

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
        for bad in [
            "192.168.1.20:3425",
            "[::1]:3425",
            "3425/sctp",
            "http",
            "70000",
        ] {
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
                content: FileContent::Inline("listen: 8080\n".into()),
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

        let secrets = parse_file_secrets(&["/certs/hy.pem=hy-cert".to_string()]).unwrap();
        assert_eq!(
            secrets,
            vec![DeclaredFile {
                path: "/certs/hy.pem".into(),
                content: FileContent::Secret(SecretRef {
                    secret: "hy-cert".into(),
                }),
            }]
        );
        assert_eq!(secrets[0].label(), "/certs/hy.pem (secret:hy-cert)");
        for bad in ["certs/hy.pem", "=/etc/x", "/etc/x="] {
            assert!(
                parse_file_secrets(&[bad.to_string()]).is_err(),
                "{bad} should be rejected"
            );
        }
    }

    #[test]
    fn exec_parses_combined_interactive_and_tty_flags() {
        let cli =
            Cli::try_parse_from(["roddare", "service", "exec", "-it", "web", "--", "sh"]).unwrap();
        match cli.cmd {
            Cmd::Service {
                cmd:
                    ServiceCmd::Exec {
                        name,
                        interactive,
                        tty,
                        command,
                    },
            } => {
                assert_eq!(name, "web");
                assert!(interactive);
                assert!(tty);
                assert_eq!(command, vec!["sh"]);
            }
            _ => panic!("expected service exec"),
        }
    }

    #[test]
    fn device_flags_parse_from_the_command_line() {
        let cli = Cli::try_parse_from([
            "roddare",
            "service",
            "run",
            "web",
            "--image",
            "alpine",
            "--device",
            "/dev/video0",
            "--device",
            "/dev/video1",
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Service {
                cmd: ServiceCmd::Run { devices, .. },
            } => assert_eq!(devices, vec!["/dev/video0", "/dev/video1"]),
            _ => panic!("expected service run"),
        }
    }

    #[test]
    fn cap_add_flags_parse_from_the_command_line() {
        let cli = Cli::try_parse_from([
            "roddare",
            "service",
            "run",
            "web",
            "--image",
            "alpine",
            "--cap-add",
            "SYS_ADMIN",
            "--cap-add",
            "CAP_NET_ADMIN",
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Service {
                cmd: ServiceCmd::Run { cap_add, .. },
            } => assert_eq!(cap_add, vec!["SYS_ADMIN", "CAP_NET_ADMIN"]),
            _ => panic!("expected service run"),
        }
    }

    #[test]
    fn shm_size_and_ulimit_flags_parse_from_the_command_line() {
        let cli = Cli::try_parse_from([
            "roddare",
            "service",
            "run",
            "train",
            "--image",
            "pytorch/pytorch",
            "--shm-size",
            "2g",
            "--ulimit",
            "memlock=-1",
            "--ulimit",
            "nofile=65536",
        ])
        .unwrap();
        match cli.cmd {
            Cmd::Service {
                cmd: ServiceCmd::Run {
                    shm_size, ulimits, ..
                },
            } => {
                assert_eq!(shm_size.as_deref(), Some("2g"));
                let parsed = parse_ulimits(&ulimits).unwrap();
                assert_eq!(parsed.get("memlock"), Some(&-1));
                assert_eq!(parsed.get("nofile"), Some(&65536));
            }
            _ => panic!("expected service run"),
        }
        for bad in ["memlock", "=1", "memlock=", "memlock=x"] {
            assert!(parse_ulimits(&[bad.to_string()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn urls_are_normalized() {
        assert_eq!(normalize_url("10.0.0.1:7777"), "http://10.0.0.1:7777");
        assert_eq!(normalize_url("http://host:1"), "http://host:1");
    }
}
