//! The Keeper: joins the Coordinator under a Machine name, heartbeats to
//! receive its assignment, and reconciles that assignment against the
//! containers actually running on the Machine (ADR 0001, ADR 0002).
//!
//! This is the Keeper role's application service, symmetric with
//! [`super::coordinator`]: it owns concurrency and talks to the outside world
//! (the Coordinator over HTTP; the Machine's image store, network stack and
//! runc via [`crate::infra`]), while every decision lives in the domain — what
//! differs between assignment and reality in [`crate::domain::reconcile`],
//! when an exited Instance comes back in [`crate::domain::restart`].
//!
//! When the Coordinator is unreachable the Keeper changes nothing: running
//! Instances keep running and keep being restarted as before (ADR 0003).

use crate::domain::reconcile::{self, Decision};
use crate::domain::restart::{RestartAction, RestartTracker};
use crate::domain::{
    DnsEntry, InstancePhase, InstanceReport, MachinePort, RoutingPeer, ServiceSpec,
};
use crate::infra::{container, dns, network};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);
const RECONCILE_INTERVAL: Duration = Duration::from_secs(1);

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
}

#[derive(Default)]
struct KeeperState {
    /// Services assigned by the Coordinator, from the last heartbeat.
    assigned: Vec<ServiceSpec>,
    /// What each Instance is doing right now; sent at the next heartbeat.
    instances: HashMap<String, InstanceReport>,
    /// This Machine's subnet index and the peers to route to, both learned from
    /// the first heartbeat response (ADR 0006). `None` until one arrives: before
    /// that the Keeper does not know which subnet its Instances belong on.
    network: Option<MachineNetwork>,
}

/// The networking facts a Keeper learns from the Coordinator rather than
/// discovering locally: which slice of the cluster subnet space is ours, and
/// which Machines' slices are reachable through which LAN addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MachineNetwork {
    subnet_index: u8,
    peers: Vec<RoutingPeer>,
}

type SharedKeeperState = Arc<tokio::sync::Mutex<KeeperState>>;

/// Runs forever: joins, then heartbeats and reconciles until the process dies.
pub async fn run(cfg: Config) -> Result<()> {
    // Labels detected from the Machine itself. There is no daemon to ask any
    // more; `os` comes from the kernel type via uname.
    let mut detected: BTreeMap<String, String> = BTreeMap::new();
    detected.insert("os".to_string(), "linux".to_string());
    detected.insert("arch".to_string(), detect_arch());

    let http = reqwest::Client::new();
    join(&http, &cfg, &detected).await?;

    // Detect this Machine's LAN address so peers can route to its subnet (ADR
    // 0006). We connect a UDP socket to a non-routable address to learn which
    // local interface the network stack would use; no packet is actually sent.
    let lan_ip = detect_lan_ip().await.unwrap_or_else(|| {
        eprintln!(
            "roddare: WARNING: could not detect LAN address; peers cannot route to this Machine"
        );
        String::from("127.0.0.1")
    });

    eprintln!(
        "roddare: Keeper for Machine '{}' joined {} (labels: {}, lan_ip: {})",
        cfg.machine,
        cfg.coordinator,
        format_labels(&detected),
        lan_ip
    );

    let shared: SharedKeeperState = Arc::new(tokio::sync::Mutex::new(KeeperState::default()));
    // The cluster DNS mapping, written by the heartbeat task and read by the DNS
    // responder. Separate from `shared` because the responder needs a
    // synchronous read inside its packet handler.
    let dns_entries: dns::Entries = Default::default();

    // Heartbeat task. It runs independently of reconciliation so a slow image
    // pull does not make the Machine look stale.
    {
        let http = http.clone();
        let cfg = Config {
            machine: cfg.machine.clone(),
            coordinator: cfg.coordinator.clone(),
            labels: BTreeMap::new(),
            state_dir: cfg.state_dir.clone(),
        };
        let detected = detected.clone();
        let shared = shared.clone();
        let lan_ip = lan_ip.clone();
        let dns_entries = dns_entries.clone();
        tokio::spawn(async move {
            loop {
                heartbeat_once(&http, &cfg, &detected, &shared, &lan_ip, &dns_entries).await;
                tokio::time::sleep(HEARTBEAT_INTERVAL).await;
            }
        });
    }

    // Reconciliation loop (ADR 0002): close the gap between assignment and reality.
    // Wait for the first heartbeat to complete before reconciling, so we don't
    // mistake "no assignment yet" for "everything is unassigned" and remove
    // containers that are actually ours. A Machine with zero assigned Services
    // legitimately has an empty assignment; the flag below distinguishes
    // "haven't heard yet" from "heard: run nothing".
    let keeper = Keeper {
        machine: cfg.machine.clone(),
        state_dir: cfg.state_dir.clone(),
    };
    // The bridge cannot come up before the first heartbeat: the Coordinator is
    // what assigns this Machine its subnet index (ADR 0006). Reconciliation
    // applies the network as soon as that arrives, and again whenever the peer
    // list changes.
    let mut trackers: HashMap<String, RestartTracker> = HashMap::new();
    let mut first_heartbeat_done = false;
    // What the host's routing table and NAT rules were last built from. Reconcile
    // only touches them when this differs from what the Coordinator now says, so
    // a steady cluster runs no iptables commands at all.
    let mut applied_network: Option<MachineNetwork> = None;
    // The Machine ports currently forwarded, by Service: (Instance IP, ports).
    // Reconciling them only when this differs keeps a steady cluster off
    // iptables entirely (PRD 0002).
    let mut applied_ports: Option<BTreeMap<String, (String, Vec<MachinePort>)>> = None;
    let mut dns_started = false;
    loop {
        if !first_heartbeat_done {
            let heard = {
                let state = shared.lock().await;
                !state.assigned.is_empty() || !state.instances.is_empty()
            };
            if !heard {
                // Could still be the initial state; check again next tick.
                tokio::time::sleep(RECONCILE_INTERVAL).await;
                continue;
            }
            first_heartbeat_done = true;
        }
        if let Err(e) = keeper.apply_network(&shared, &mut applied_network).await {
            eprintln!("roddare: network error on {}: {e:#}", keeper.machine);
        }
        // The responder binds the bridge gateway, which only exists once
        // `apply_network` has brought the bridge up, so it starts after — and
        // only once, since the subnet index is stable for the Machine's life.
        if !dns_started {
            let index = shared.lock().await.network.as_ref().map(|n| n.subnet_index);
            if let Some(index) = index {
                let bind: IpAddr = network::gateway_for(index)
                    .parse()
                    .context("bridge gateway address is not an IP")?;
                let entries = dns_entries.clone();
                tokio::spawn(async move {
                    if let Err(e) = dns::serve(bind, entries).await {
                        eprintln!("roddare: DNS responder on {bind}:53 stopped: {e:#}");
                    }
                });
                dns_started = true;
            }
        }
        if let Err(e) = keeper
            .reconcile(&shared, &mut trackers, &mut applied_ports)
            .await
        {
            eprintln!("roddare: reconcile error on {}: {e:#}", keeper.machine);
        }
        tokio::time::sleep(RECONCILE_INTERVAL).await;
    }
}

async fn heartbeat_once(
    http: &reqwest::Client,
    cfg: &Config,
    detected: &BTreeMap<String, String>,
    shared: &SharedKeeperState,
    lan_ip: &str,
    dns_entries: &dns::Entries,
) {
    let reports = shared.lock().await.instances.values().cloned().collect();
    let body = HeartbeatRequest {
        labels: detected.clone(),
        instances: reports,
        lan_ip: Some(lan_ip.to_string()),
    };
    let url = format!(
        "{}/api/v1/machines/{}/heartbeat",
        cfg.coordinator, cfg.machine
    );
    match http.post(&url).json(&body).send().await {
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
            // The Coordinator lost its state; re-join as the same Machine.
            let _ = join(http, cfg, detected).await;
        }
        Ok(resp) if resp.status().is_success() => match resp.json::<HeartbeatResponse>().await {
            Ok(HeartbeatResponse {
                services,
                dns_entries: entries,
                subnet_index,
                peers,
            }) => {
                // Replace the responder's mapping in one go: it is sent in full
                // every heartbeat, so a missed response is harmless (ADR 0001).
                *dns_entries.write().unwrap() =
                    entries.into_iter().map(|e| (e.name, e.ip)).collect();
                let mut state = shared.lock().await;
                state.assigned = services;
                // The subnet index arrives with every heartbeat but is assigned
                // once at join, so this only ever fills in the first time; the
                // peer list does change as Machines join and report IPs.
                if let Some(index) = subnet_index {
                    state.network = Some(MachineNetwork {
                        subnet_index: index,
                        peers,
                    });
                }
            }
            Err(e) => eprintln!("roddare: bad heartbeat response: {e}"),
        },
        Ok(resp) => eprintln!("roddare: heartbeat rejected: HTTP {}", resp.status()),
        Err(e) => eprintln!(
            "roddare: Coordinator unreachable ({e}); Instances on {} keep running",
            cfg.machine
        ),
    }
}

async fn join(
    http: &reqwest::Client,
    cfg: &Config,
    detected: &BTreeMap<String, String>,
) -> Result<()> {
    let mut labels = detected.clone();
    for (k, v) in &cfg.labels {
        labels.insert(k.clone(), v.clone());
    }
    let resp = http
        .post(format!("{}/api/v1/join", cfg.coordinator))
        .json(&JoinRequest {
            name: cfg.machine.clone(),
            labels,
        })
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!(
            "join rejected: HTTP {} {}",
            resp.status(),
            resp.text().await.unwrap_or_default()
        );
    }
    Ok(())
}

fn format_labels(labels: &BTreeMap<String, String>) -> String {
    labels
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

// ---- Heartbeat protocol (Keeper -> Coordinator) ---------------------------
// The wire shapes between the two application services; they carry domain
// types (ServiceSpec, InstanceReport) across the boundary.

#[derive(Debug, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    /// Labels detected from the kernel (`os`, `arch`). Operator-set
    /// labels are not sent here, so they survive across heartbeats.
    pub labels: BTreeMap<String, String>,
    pub instances: Vec<InstanceReport>,
    /// This Machine's LAN address, as detected by its Keeper.
    #[serde(default, alias = "ip")]
    pub lan_ip: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JoinRequest {
    pub name: String,
    /// Detected and custom (`--label`) labels at join time.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    /// Every Service assigned to the Machine, in full (ADR 0001).
    pub services: Vec<ServiceSpec>,
    /// The cluster-wide DNS mapping: every running Service → its Instance's
    /// bridge IP. Sent in full on every heartbeat so a missed response is
    /// harmless.
    #[serde(default)]
    pub dns_entries: Vec<DnsEntry>,
    /// This Machine's subnet index, assigned when it joined (ADR 0006). Absent
    /// only if the Coordinator could not hand out one.
    #[serde(default)]
    pub subnet_index: Option<u8>,
    /// The other Machines whose subnets must be routed to, and the LAN address
    /// each is reached through. Sent in full so a Machine that joins or changes
    /// its LAN IP is picked up without any push from the Coordinator.
    #[serde(default)]
    pub peers: Vec<RoutingPeer>,
}

// ---- Reconciliation --------------------------------------------------------

struct Keeper {
    machine: String,
    state_dir: PathBuf,
}

impl Keeper {
    /// Bring the host's networking in line with what the Coordinator reports:
    /// this Machine's bridge on its assigned subnet, a route to every peer's
    /// subnet, and NAT that leaves cluster traffic alone (ADR 0006).
    ///
    /// Runs before reconciliation so an Instance is never created onto a bridge
    /// that does not exist yet or a route that is missing. Does nothing until the
    /// first heartbeat has supplied a subnet index — the Coordinator, not the
    /// Machine, decides which slice of the subnet space is ours.
    async fn apply_network(
        &self,
        shared: &SharedKeeperState,
        applied: &mut Option<MachineNetwork>,
    ) -> Result<()> {
        let current = shared.lock().await.network.clone();
        let Some(network) = current else {
            return Ok(());
        };
        if applied.as_ref() == Some(&network) {
            return Ok(());
        }

        network::ensure_bridge(network.subnet_index)
            .with_context(|| format!("bringing up bridge on subnet {}", network.subnet_index))?;
        for peer in &network.peers {
            network::ensure_route(peer).with_context(|| {
                format!(
                    "routing {} via {}",
                    network::subnet_cidr(peer.subnet_index),
                    peer.lan_ip
                )
            })?;
        }
        network::ensure_nat(network.subnet_index, &network.peers)
            .with_context(|| format!("configuring NAT for subnet {}", network.subnet_index))?;
        network::ensure_dns_reachable(network.subnet_index).with_context(|| {
            format!(
                "allowing Instances to reach the DNS responder on subnet {}",
                network.subnet_index
            )
        })?;

        eprintln!(
            "roddare: {} networking applied (subnet {}, {} peer(s))",
            self.machine,
            network.subnet_index,
            network.peers.len()
        );
        *applied = Some(network);
        Ok(())
    }

    /// One reconciliation pass (ADR 0002): ask the domain what differs between
    /// assignment and reality, then execute those decisions against runc.
    async fn reconcile(
        &self,
        shared: &SharedKeeperState,
        trackers: &mut HashMap<String, RestartTracker>,
        applied_ports: &mut Option<BTreeMap<String, (String, Vec<MachinePort>)>>,
    ) -> Result<()> {
        let assigned = shared.lock().await.assigned.clone();

        // What we observe: every Service this Machine has a record for, with
        // the spec JSON stamped when its Instance was created. The records live
        // in the state dir, so a restarted Keeper adopts existing Instances
        // instead of recreating them (ADR 0003) — same principle as the old
        // Docker label scan, different source of truth.
        let observed = self.observed_specs()?;

        // The decision (domain), then its execution.
        let decisions = reconcile::decide(&assigned, &observed);
        for (svc_name, decision) in &decisions {
            match decision {
                Decision::Remove => {
                    eprintln!(
                        "roddare: removing Instance of '{svc_name}' from {}",
                        self.machine
                    );
                    self.remove_instance(svc_name)?;
                    trackers.remove(svc_name);
                }
                Decision::Replace(spec) => {
                    // The Service changed: replace the Instance (story 20).
                    eprintln!(
                        "roddare: replacing Instance of '{svc_name}' on {}",
                        self.machine
                    );
                    let _ = self.remove_instance(svc_name);
                    trackers.remove(svc_name);
                    self.create_instance(spec, shared, trackers).await?;
                }
                Decision::Create(spec) => {
                    self.create_instance(spec, shared, trackers).await?;
                }
                // Keep: act on its state below.
                Decision::Keep => {
                    self.tend_running_instance(svc_name, shared, trackers)
                        .await?;
                }
            }
        }

        // Drop reports of Services no longer assigned.
        shared
            .lock()
            .await
            .instances
            .retain(|name, _| observed.contains_key(name.as_str()));

        // Machine ports follow the Instances that now exist: an Instance that
        // was just created has an address and its ports open; one that was
        // removed has neither.
        if let Err(e) = self.apply_machine_ports(&assigned, applied_ports) {
            eprintln!("roddare: Machine port error on {}: {e:#}", self.machine);
        }
        Ok(())
    }

    /// Bring the Machine's Machine-port forwarding in line with the assignment.
    ///
    /// Only a Service that declares Machine ports *and* has an address (its
    /// Instance's network exists) is forwarded: while an image is pulling, or
    /// after its Instance is removed, nothing answers on the Machine — which is
    /// what makes a closed port read as connection refused rather than as a
    /// black hole (PRD 0002).
    fn apply_machine_ports(
        &self,
        assigned: &[ServiceSpec],
        applied: &mut Option<BTreeMap<String, (String, Vec<MachinePort>)>>,
    ) -> Result<()> {
        let desired: BTreeMap<String, (String, Vec<MachinePort>)> = assigned
            .iter()
            .filter(|spec| !spec.ports.is_empty())
            .filter_map(|spec| {
                let ip = network::instance_ip(&spec.name, &self.state_dir)?;
                Some((spec.name.clone(), (ip, spec.ports.clone())))
            })
            .collect();
        if applied.as_ref() == Some(&desired) {
            return Ok(());
        }
        if let Some(previous) = applied.as_ref() {
            for (service, (ip, ports)) in previous {
                network::remove_machine_ports(service, ip, ports);
            }
        }
        for (service, (ip, ports)) in &desired {
            network::ensure_machine_ports(service, ip, ports).with_context(|| {
                format!(
                    "opening the Machine ports of '{service}' on {}",
                    self.machine
                )
            })?;
        }
        let count: usize = desired.values().map(|(_, ports)| ports.len()).sum();
        if count > 0 {
            eprintln!(
                "roddare: {} Machine port(s) forwarded on {}",
                count, self.machine
            );
        }
        *applied = Some(desired);
        Ok(())
    }

    /// Every Service with a record in this Machine's state dir, mapped to the
    /// spec JSON stamped on its Instance. A missing stamp counts as an empty
    /// string, so the domain replaces rather than keeps (reconcile.rs docs).
    fn observed_specs(&self) -> Result<BTreeMap<String, String>> {
        let mut observed = BTreeMap::new();
        let dir = self.state_dir.join("instances");
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(observed),
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            // Only directories named as Services count; skip stray files.
            if !entry.path().is_dir() {
                continue;
            }
            let stamp = std::fs::read_to_string(entry.path().join("spec.json")).unwrap_or_default();
            observed.insert(name, stamp);
        }
        Ok(observed)
    }

    /// Report and tend one Instance that matches its assignment: restart it if
    /// the back-off allows (domain: [`RestartTracker`]), otherwise leave runc to
    /// it. State comes from `runc list`, so this works across Keeper restarts.
    async fn tend_running_instance(
        &self,
        svc_name: &str,
        shared: &SharedKeeperState,
        trackers: &mut HashMap<String, RestartTracker>,
    ) -> Result<()> {
        match container::state(svc_name)? {
            container::ContainerState::Running => {
                let tracker = trackers.entry(svc_name.to_string()).or_default();
                let action = tracker.observe_running(Instant::now());
                if action == RestartAction::Stable {
                    eprintln!(
                        "roddare: Instance of '{svc_name}' on {} running stably; back-off reset",
                        self.machine
                    );
                }
                self.report(
                    shared,
                    svc_name,
                    InstancePhase::Running,
                    tracker.attempts(),
                    None,
                )
                .await;
            }
            container::ContainerState::Exited => {
                // runc does not persist exit codes (see infra::container docs),
                // so the report carries none; restart accounting still works.
                let attempts = {
                    let tracker = trackers.entry(svc_name.to_string()).or_default();
                    match tracker.observe_exited(Instant::now()) {
                        RestartAction::Restart => {
                            eprintln!(
                                "roddare: restarting Instance of '{svc_name}' on {} (attempt {})",
                                self.machine,
                                tracker.attempts() + 1
                            );
                            // runc has no in-place restart of a stopped container's
                            // init process; remove and create anew. The network
                            // namespace and address are reused, so callers' DNS
                            // entries do not flap.
                            tracker.record_restart();
                            let attempts = tracker.attempts();
                            let spec = self.assigned_spec(svc_name, shared).await;
                            if let Some(spec) = spec {
                                container::remove(svc_name)?;
                                // create_instance takes &mut trackers; the
                                // entry borrow above must end first.
                                self.create_instance(&spec, shared, trackers).await?;
                            }
                            attempts
                        }
                        RestartAction::WaitingBackoff { .. } => {
                            trackers.get(svc_name).map(|t| t.attempts()).unwrap_or(0)
                        }
                        RestartAction::Stable | RestartAction::RunningUnstable => {
                            unreachable!("observe_exited never reports running actions")
                        }
                    }
                };
                self.report(shared, svc_name, InstancePhase::Exited, attempts, None)
                    .await;
            }
            container::ContainerState::Missing => {
                // The record says we own this Service but runc has no trace of
                // it (state wiped, or a crash between create and stamp). Treat
                // as exited so the back-off policy decides when to rebuild.
                let tracker = trackers.entry(svc_name.to_string()).or_default();
                self.report(
                    shared,
                    svc_name,
                    InstancePhase::Exited,
                    tracker.attempts(),
                    None,
                )
                .await;
            }
        }
        Ok(())
    }

    /// This Machine's subnet index, as the Coordinator assigned it. `Err` until
    /// the first heartbeat response arrives: the index is not discoverable
    /// locally, so nothing may be wired up before then (ADR 0006).
    async fn subnet_index(&self, shared: &SharedKeeperState) -> Result<u8> {
        shared
            .lock()
            .await
            .network
            .as_ref()
            .map(|n| n.subnet_index)
            .context("no subnet index from the Coordinator yet")
    }

    /// The assigned spec for one Service, if the last heartbeat still assigns it.
    async fn assigned_spec(
        &self,
        svc_name: &str,
        shared: &SharedKeeperState,
    ) -> Option<ServiceSpec> {
        shared
            .lock()
            .await
            .assigned
            .iter()
            .find(|s| s.name == svc_name)
            .cloned()
    }

    /// Pull the image if needed, wire up the Instance's network namespace,
    /// then create and start the container via runc. Stamps the spec into the
    /// state dir so the next reconciliation (or a restarted Keeper) can adopt
    /// this Instance instead of recreating it (ADR 0003).
    async fn create_instance(
        &self,
        spec: &ServiceSpec,
        shared: &SharedKeeperState,
        trackers: &mut HashMap<String, RestartTracker>,
    ) -> Result<()> {
        let store = self.state_dir.join("images");

        // Pull is a no-op when the digest is already in the store (image.rs),
        // so calling it unconditionally keeps this simple; report Pulling only
        // when extraction actually happens, which image.rs signals by taking
        // longer than the resolve-and-skip path. Simpler still: always report
        // Pulling before the call — a skipped pull is instant and the phase is
        // overwritten on the next observation.
        self.report(shared, &spec.name, InstancePhase::Pulling, 0, None)
            .await;
        eprintln!(
            "roddare: ensuring image {} for '{}/{}'",
            spec.image, self.machine, spec.name
        );
        let rootfs = crate::infra::image::pull(&spec.image, &store).await?;

        // Network namespace + address on this Machine's subnet. Reused across
        // restarts of the same Service (network.rs keeps allocations stable), so
        // DNS entries do not flap when an Instance is rebuilt.
        let subnet_index = self.subnet_index(shared).await.with_context(|| {
            format!(
                "cannot wire up '{}/{}': the Coordinator has not assigned this Machine a subnet yet",
                self.machine, spec.name
            )
        })?;
        let net = network::setup_instance(&spec.name, &self.state_dir, subnet_index)?;
        let netns_path = PathBuf::from("/run/netns").join(&net.netns);

        eprintln!(
            "roddare: creating Instance '{}' on {} ({})",
            spec.name, self.machine, net.ip
        );
        let env: Vec<(String, String)> = spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let container_spec = container::ContainerSpec {
            service: &spec.name,
            rootfs: &rootfs,
            command: spec.command.as_deref(),
            env: &env,
            netns_path: &netns_path,
            // The in-Machine DNS proxy replaces this once it exists; until then
            // the bridge gateway is a placeholder that resolves nothing.
            dns_server: &network::gateway_for(subnet_index),
        };
        container::create_and_start(&container_spec)?;

        // Stamp the spec so reconcile sees this Instance as matching next time.
        let instance_dir = self.state_dir.join("instances").join(&spec.name);
        std::fs::create_dir_all(&instance_dir)
            .with_context(|| format!("creating {}", instance_dir.display()))?;
        std::fs::write(instance_dir.join("spec.json"), spec.spec_json())
            .with_context(|| format!("stamping spec in {}", instance_dir.display()))?;

        let tracker = trackers.entry(spec.name.clone()).or_default();
        tracker.record_created();
        Ok(())
    }

    /// Remove one Instance: its container, its bundle, and its network
    /// namespace + allocation. The image store is untouched (shared).
    fn remove_instance(&self, svc_name: &str) -> Result<()> {
        container::remove(svc_name)?;
        network::teardown_instance(svc_name, &self.state_dir)?;
        let instance_dir = self.state_dir.join("instances").join(svc_name);
        if instance_dir.exists() {
            std::fs::remove_dir_all(&instance_dir)
                .with_context(|| format!("removing {}", instance_dir.display()))?;
        }
        Ok(())
    }

    /// Record what one Instance is doing, for the next heartbeat. The bridge IP
    /// is looked up rather than passed in: it lives in the network allocation
    /// file, which is the same source `setup_instance` draws from, so a report
    /// can never disagree with the address actually wired up (ADR 0006).
    async fn report(
        &self,
        shared: &SharedKeeperState,
        service: &str,
        phase: InstancePhase,
        restart_count: u32,
        last_exit_code: Option<i64>,
    ) {
        let ip = network::instance_ip(service, &self.state_dir);
        let mut s = shared.lock().await;
        s.instances.insert(
            service.to_string(),
            InstanceReport {
                service: service.to_string(),
                phase,
                restart_count,
                last_exit_code,
                ip,
            },
        );
    }
}

// ---- Machine facts ----------------------------------------------------------

/// This Machine's CPU architecture, as `uname -m` reports it. The old code got
/// this from the Docker daemon; with no daemon there is nothing to ask but the
/// kernel.
fn detect_arch() -> String {
    std::process::Command::new("uname")
        .arg("-m")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        // No normalisation (x86_64 vs amd64): placement constraints compare
        // label values for equality, and both sides come from this same path.
        .unwrap_or_else(|| "unknown".to_string())
}

// ---- LAN address detection ------------------------------------------------

/// Detect this Machine's LAN address by connecting a UDP socket to a
/// non-routable address. No packet is sent; the OS picks the source interface.
async fn detect_lan_ip() -> Option<String> {
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
    socket.connect("8.8.8.8:80").await.ok()?;
    let addr = socket.local_addr().ok()?;
    Some(addr.ip().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_arch_returns_something() {
        // Whatever the host reports, it must not be empty or panic; placement
        // only compares these values for equality.
        let arch = detect_arch();
        assert!(!arch.is_empty());
        assert_ne!(
            arch, "unknown",
            "uname -m should work on any supported Machine"
        );
    }
}
