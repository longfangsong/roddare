//! The Keeper: joins the Coordinator under a Machine name, heartbeats to
//! receive its assignment, and reconciles that assignment against the
//! containers actually running on the Machine (ADR 0001, ADR 0002).
//!
//! This is the Keeper role's application service, symmetric with
//! [`super::coordinator`]: it owns concurrency and talks to the outside world
//! (the Coordinator over HTTP; the Machine's image store, network stack and
//! runc via [`crate::infra`]), while every decision lives in the domain — what
//! differs between assignment and reality in [`crate::domain::keeper::instance_diff`],
//! when an exited Instance comes back in [`crate::domain::keeper::restart`].
//!
//! When the Coordinator is unreachable the Keeper changes nothing: running
//! Instances keep running and keep being restarted as before (ADR 0003).
//!
//! Split by the question each file answers:
//!
//! - [`heartbeat`]: how the Keeper talks to the Coordinator — the wire shapes
//!   of the heartbeat and the join, and the loop that sends them;
//! - [`stream`]: the long-lived bidirectional stream for on-demand operations
//!   such as `exec`;
//! - [`reconcile`]: one reconciliation pass — the domain's decisions, and the
//!   restart policy for an Instance that exits;
//! - [`instance`]: one Instance on this Machine — create, remove, and the spec
//!   stamps a restarted Keeper adopts them from;
//! - [`host_network`]: the Machine's own networking — bridge, routes, NAT and
//!   the Machine ports forwarded to Instances.

mod heartbeat;
mod host_network;
mod instance;
mod reconcile;
mod stream;

pub use heartbeat::{HeartbeatRequest, HeartbeatResponse, JoinRequest};
pub use stream::{CoordinatorMessage, ExecOutputStream, KeeperMessage};

use crate::domain::keeper::restart::RestartTracker;
use crate::domain::{InstanceReport, RoutingPeer, ServiceSpec};
use crate::infra::utils::create_private_dir;
use crate::infra::{dns, machine_facts, network};
use anyhow::{Context, Result};
use heartbeat::{Inbox, format_labels, load_assignment};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Config {
    pub machine: String,
    /// Coordinator base URL, e.g. `http://127.0.0.1:7777`.
    pub coordinator: String,
    /// Custom labels given at join time (`--label k=v`).
    pub labels: BTreeMap<String, String>,
    /// Where this Machine keeps roddare's local state: the image store and
    /// per-Instance records (network allocations, spec stamps). Defaults to
    /// `/var/lib/roddare`; overridable for tests and unusual layouts.
    pub state_dir: PathBuf,
    /// The Access key used to join (and to re-authenticate if the Machine's
    /// LAN address changes). Heartbeats normally go without it (ADR 0008).
    pub access_key: Option<String>,
    /// Optional PEM certificate for an HTTPS Coordinator listener.
    pub coordinator_cert: Option<PathBuf>,
}

/// How this Machine talks to its Coordinator, and what it says about itself when it
/// does. None of it changes while the Keeper runs.
struct CoordinatorClient {
    http: reqwest::Client,
    cfg: Config,
    /// Labels detected from the Machine itself (`os`, `arch`).
    detected: BTreeMap<String, String>,
    lan_ipv4: Option<Ipv4Addr>,
    lan_ipv6: Option<Ipv6Addr>,
}

impl CoordinatorClient {
    /// Trusts an operator-provided certificate if one was configured.
    fn new(
        cfg: Config,
        detected: BTreeMap<String, String>,
        lan_ipv4: Option<Ipv4Addr>,
        lan_ipv6: Option<Ipv6Addr>,
    ) -> Result<Self> {
        // A Coordinator host that is down answers nothing at all; do not wait out the
        // kernel's own connect timeout, which is minutes.
        let mut builder = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT);
        if let Some(path) = &cfg.coordinator_cert {
            let pem = std::fs::read(path)
                .with_context(|| format!("reading Coordinator certificate {}", path.display()))?;
            let cert = reqwest::Certificate::from_pem(&pem)
                .with_context(|| format!("parsing Coordinator certificate {}", path.display()))?;
            builder = builder.add_root_certificate(cert);
        }
        Ok(Self {
            http: builder.build().context("building HTTP client")?,
            cfg,
            detected,
            lan_ipv4,
            lan_ipv6,
        })
    }
}

/// What the Coordinator last told this Machine to run and hold. A pass follows one
/// of these from beginning to end, however many arrive in the meantime.
#[derive(Debug, Clone, Default, PartialEq)]
struct Assignment {
    services: Vec<ServiceSpec>,
    volumes: VolumeAssignment,
    /// `None` if the Coordinator has not handed out a subnet: the Keeper then does
    /// not know where its Instances belong (ADR 0006).
    network: Option<MachineNetwork>,
}

/// What the Keeper has to tell the Coordinator, sent with the next heartbeat.
#[derive(Default)]
struct Reports {
    /// What each Instance is doing right now.
    instances: HashMap<String, InstanceReport>,
    /// The removed Volumes whose data is gone.
    deleted_volumes: Vec<String>,
}

/// Written by the reconciliation loop and read by the heartbeat task.
type SharedReports = Arc<Mutex<Reports>>;

/// What the Coordinator says about the Volumes on this Machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct VolumeAssignment {
    /// Volumes whose data lives here.
    declared: Vec<String>,
    /// Volumes the operator removed, whose data is to be deleted.
    removed: Vec<String>,
}

/// The networking facts a Keeper learns from the Coordinator rather than
/// discovering locally: which slice of the cluster subnet space is ours, and
/// which Machines' slices are reachable through which LAN addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MachineNetwork {
    subnet_index: u8,
    peers: Vec<RoutingPeer>,
}

/// The Machine ports the host forwards, and what the rules depend on besides.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PortForwarding {
    services: BTreeMap<String, network::PortForward>,
    /// The subnets whose bridge gateways are on this host.
    gateways: Vec<u8>,
}

/// One Machine's Keeper: what it knows about the Machine and what it has done there
/// so far. Only the reconciliation loop has it, so none of this is locked.
struct Keeper {
    machine: String,
    state_dir: PathBuf,
    /// This Machine's reported IPv4 LAN address, used to recognise peers on the
    /// same host (the two-Machine e2e cluster).
    lan_ipv4: Option<String>,
    /// Whether this Machine has an IPv6 LAN address (ADR 0013). An IPv4-only
    /// Machine degrades cleanly: no IPv6 bridge address, routes, ports or AAAA.
    ipv6: bool,
    /// How the Instance of each assigned Service has been faring.
    trackers: HashMap<String, RestartTracker>,
    applied: Applied,
    reports: SharedReports,
}

/// What the Machine was last brought in line with. Each part is only touched again
/// when the assignment differs from this, so a steady cluster does no work.
#[derive(Default)]
struct Applied {
    /// What the host's routing table and NAT rules were built from.
    network: Option<MachineNetwork>,
    /// The Machine ports forwarded.
    ports: Option<PortForwarding>,
    /// The Volumes that have a directory, or had theirs deleted.
    volumes: Option<VolumeAssignment>,
}

impl Keeper {
    fn new(
        machine: String,
        state_dir: PathBuf,
        lan_ipv4: Option<String>,
        ipv6: bool,
        reports: SharedReports,
    ) -> Self {
        Self {
            machine,
            state_dir,
            lan_ipv4,
            ipv6,
            trackers: HashMap::new(),
            applied: Applied::default(),
            reports,
        }
    }
}

/// Runs forever: joins, then heartbeats and reconciles until the process dies.
/// A Coordinator that cannot be reached or refuses the join is retried; the
/// Instances meanwhile follow the last assignment this Machine received.
pub async fn run(cfg: Config) -> Result<()> {
    // Labels detected from the Machine itself.
    let mut detected: BTreeMap<String, String> = BTreeMap::new();
    detected.insert("os".to_string(), std::env::consts::OS.to_string());
    detected.insert("arch".to_string(), machine_facts::detect_arch());

    // Detect this Machine's LAN addresses so peers can route to its subnets (ADR
    // 0006, ADR 0013) and the Coordinator recognises its heartbeats as
    // in-cluster (ADR 0008). IPv4 uses a UDP route probe; IPv6 enumerates
    // stable non-temporary addresses and prefers a ULA. Both are detected once
    // at startup: the operator guarantees stable LAN addresses, and drift
    // handling is backlog.
    let lan_ipv4 = machine_facts::detect_lan_ipv4().await;
    if lan_ipv4.is_none() {
        eprintln!(
            "roddare: WARNING: could not detect LAN address; peers cannot route to this Machine"
        );
    }
    let lan_ipv6 = machine_facts::detect_lan_ipv6();
    let client = Arc::new(CoordinatorClient::new(cfg, detected, lan_ipv4, lan_ipv6)?);
    let cfg = &client.cfg;

    let reports = SharedReports::default();
    // The cluster DNS mapping, written by the heartbeat task and read by the DNS
    // responder.
    let dns_entries: dns::Entries = Default::default();
    let (mut inbox, assignments) = Inbox::new(dns_entries.clone());

    // Holds each Instance's stamp, with the Secrets in its environment, and its
    // Declared Files. Those keep the usual mode, because the user a container runs
    // as must be able to read them.
    create_private_dir(&cfg.state_dir.join("instances"))?;

    let last_assignment = load_assignment(&cfg.state_dir).unwrap_or_else(|e| {
        eprintln!("roddare: cannot use the last assignment: {e:#}");
        None
    });
    let mut joined = client.join().await;
    match &joined {
        Ok(()) => {
            eprintln!(
                "roddare: Keeper for Machine '{}' joined {} (labels: {}, lan_ipv4: {}, lan_ipv6: {})",
                cfg.machine,
                cfg.coordinator,
                format_labels(&client.detected),
                lan_ipv4.map_or("-".to_string(), |a| a.to_string()),
                lan_ipv6.map_or("-".to_string(), |a| a.to_string())
            );
            // The Coordinator is about to say what to run. If it has just started
            // too, it does not know yet where everything is.
            if let Some(assignment) = last_assignment {
                inbox.learn_addresses(assignment);
            }
        }
        Err(e) => {
            eprintln!(
                "roddare: could not join {}: {e:#}; retrying",
                cfg.coordinator
            );
            // The Instances this Machine ran last are what it should run until
            // the Coordinator says otherwise (ADR 0003).
            if let Some(assignment) = last_assignment {
                eprintln!("roddare: following the last assignment received");
                inbox.accept(assignment);
            }
        }
    }

    // Heartbeat task. It runs independently of reconciliation so a slow image
    // pull does not make the Machine look stale.
    {
        let client = client.clone();
        let reports = reports.clone();
        tokio::spawn(async move {
            while joined.is_err() {
                tokio::time::sleep(HEARTBEAT_INTERVAL).await;
                joined = client.join().await;
                match &joined {
                    Ok(()) => eprintln!("roddare: joined {}", client.cfg.coordinator),
                    Err(e) => eprintln!(
                        "roddare: could not join {}: {e:#}; retrying",
                        client.cfg.coordinator
                    ),
                }
            }
            loop {
                client.heartbeat(&reports, &mut inbox).await;
                tokio::time::sleep(HEARTBEAT_INTERVAL).await;
            }
        });
    }

    // Long-lived bidirectional stream for commands the Coordinator sends on
    // demand (exec). Reconnect forever if it drops; heartbeats keep the
    // Machine's assignment and observed state flowing independently.
    {
        let client = client.clone();
        tokio::spawn(async move {
            loop {
                if let Err(e) = client.run_stream().await {
                    eprintln!(
                        "roddare: stream to Coordinator for Machine '{}' closed: {e:#}",
                        client.cfg.machine
                    );
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    // Reconciliation loop (ADR 0002): close the gap between assignment and reality.
    // Nothing is reconciled before an assignment is known: "not heard yet" is not
    // "everything is unassigned", which would remove Instances that are ours.
    let mut keeper = Keeper::new(
        cfg.machine.clone(),
        cfg.state_dir.clone(),
        lan_ipv4.map(|a| a.to_string()),
        lan_ipv6.is_some(),
        reports,
    );
    let mut responder: Option<DnsResponder> = None;
    loop {
        let assignment = assignments.borrow().clone();
        if let Some(assignment) = assignment {
            keeper.apply_network(&assignment);
            // The responder binds the bridge gateway, which only exists once
            // `apply_network` has brought the bridge up, and moves with it.
            if let Some(network) = &assignment.network
                && responder
                    .as_ref()
                    .is_none_or(|r| r.subnet_index != network.subnet_index)
            {
                responder = Some(DnsResponder::start(
                    network.subnet_index,
                    lan_ipv6.is_some(),
                    &dns_entries,
                )?);
            }
            keeper.apply_volumes(&assignment.volumes);
            keeper.reconcile(&assignment).await;
        }
        tokio::time::sleep(RECONCILE_INTERVAL).await;
    }
}

/// The DNS responder on this Machine's bridge gateways, one task per address.
struct DnsResponder {
    subnet_index: u8,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl DnsResponder {
    fn start(subnet_index: u8, ipv6: bool, entries: &dns::Entries) -> Result<Self> {
        /// How long to wait before binding again: the address may not be on the
        /// bridge yet, or still be held by a responder that is stopping.
        const RETRY_INTERVAL: Duration = Duration::from_secs(3);

        let mut binds: Vec<IpAddr> = vec![
            network::gateway_ipv4_for(subnet_index)
                .parse()
                .context("bridge gateway address is not an IP")?,
        ];
        if ipv6 {
            binds.push(
                network::gateway_ipv6_for(subnet_index)
                    .parse()
                    .context("IPv6 bridge gateway address is not an IP")?,
            );
        }
        let tasks = binds
            .into_iter()
            .map(|bind| {
                let entries = entries.clone();
                tokio::spawn(async move {
                    loop {
                        if let Err(e) = dns::serve(bind, entries.clone()).await {
                            eprintln!("roddare: DNS responder on {bind}:53 stopped: {e:#}");
                        }
                        tokio::time::sleep(RETRY_INTERVAL).await;
                    }
                })
            })
            .collect();
        Ok(DnsResponder {
            subnet_index,
            tasks,
        })
    }
}

impl Drop for DnsResponder {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}
