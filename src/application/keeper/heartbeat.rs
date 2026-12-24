//! Talking to the Coordinator: joining, the heartbeat and what its answers teach
//! this Machine, and the wire shapes of both (ADR 0001 — Keepers initiate all
//! communication).

use super::{Assignment, CoordinatorClient, MachineNetwork, SharedReports, VolumeAssignment};
use crate::domain::{DnsEntry, InstanceReport, RoutingPeer, ServiceSpec};
use crate::infra::dns;
use crate::infra::private_file::write_private;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;

impl CoordinatorClient {
    /// Join the cluster under this Machine's name, or join again as the same one.
    pub(super) async fn join(&self) -> Result<()> {
        let cfg = &self.cfg;
        let mut labels = self.detected.clone();
        for (k, v) in &cfg.labels {
            labels.insert(k.clone(), v.clone());
        }
        let mut req = self
            .http
            .post(format!("{}/api/v1/join", cfg.coordinator))
            .json(&JoinRequest {
                name: cfg.machine.clone(),
                labels,
                lan_ipv4: self.lan_ipv4,
                lan_ipv6: self.lan_ipv6,
            });
        if let Some(key) = &cfg.access_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            anyhow::bail!(
                "join rejected: HTTP {} {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        Ok(())
    }

    /// Send one heartbeat and take in the answer. A failure is only logged: the
    /// next heartbeat says everything again.
    pub(super) async fn heartbeat(&self, reports: &SharedReports, inbox: &mut Inbox) {
        let cfg = &self.cfg;
        let (instances, deleted_volumes) = {
            let reports = reports.lock().unwrap();
            (
                reports.instances.values().cloned().collect(),
                reports.deleted_volumes.clone(),
            )
        };
        let body = HeartbeatRequest {
            labels: self.detected.clone(),
            instances,
            deleted_volumes,
            lan_ipv4: self.lan_ipv4,
            lan_ipv6: self.lan_ipv6,
        };
        let url = format!(
            "{}/api/v1/machines/{}/heartbeat",
            cfg.coordinator, cfg.machine
        );
        let mut resp = self.http.post(&url).json(&body).send().await;
        if let Ok(r) = &resp
            && r.status() == reqwest::StatusCode::UNAUTHORIZED
            && let Some(key) = &cfg.access_key
        {
            // A Machine whose LAN address changed looks external; re-authenticate
            // with its Access key, which also lets the Coordinator learn the new
            // address from the heartbeat body (ADR 0008).
            resp = self
                .http
                .post(&url)
                .bearer_auth(key)
                .json(&body)
                .send()
                .await;
        }
        match resp {
            Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                // The Coordinator lost its state; re-join as the same Machine.
                if let Err(e) = self.join().await {
                    eprintln!("roddare: could not re-join {}: {e:#}", cfg.coordinator);
                }
            }
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<HeartbeatResponse>().await {
                    Ok(mut assignment) => {
                        inbox.keep_unreported(&mut assignment);
                        if let Err(e) = inbox.save(&cfg.state_dir, &assignment) {
                            eprintln!("roddare: could not save the assignment: {e:#}");
                        }
                        inbox.accept(assignment);
                    }
                    Err(e) => eprintln!("roddare: bad heartbeat response: {e}"),
                }
            }
            Ok(resp) => eprintln!("roddare: heartbeat rejected: HTTP {}", resp.status()),
            Err(e) => eprintln!(
                "roddare: Coordinator unreachable ({e}); Instances on {} keep running",
                cfg.machine
            ),
        }
    }
}

/// The receiving end of the heartbeat: what the Coordinator's answers have taught
/// this Machine, and where the assignment is published for the reconciliation loop.
pub(super) struct Inbox {
    dns_entries: dns::Entries,
    /// Known before there is an assignment when it comes from the last run: where
    /// everything is still stands, while what to run is for the Coordinator to say.
    network: Option<MachineNetwork>,
    /// The assignment as last written to disk, to write it only when it changes.
    saved: String,
    assignment: watch::Sender<Option<Arc<Assignment>>>,
}

/// The assignment to follow. `None` until one arrives, which is not the same as one
/// that says to run nothing.
pub(super) type Assignments = watch::Receiver<Option<Arc<Assignment>>>;

impl Inbox {
    pub(super) fn new(dns_entries: dns::Entries) -> (Self, Assignments) {
        let (assignment, assignments) = watch::channel(None);
        let inbox = Self {
            dns_entries,
            network: None,
            saved: String::new(),
            assignment,
        };
        (inbox, assignments)
    }

    /// Fill in what the Coordinator does not know yet with what this Machine knows:
    /// a restarted Coordinator learns addresses from heartbeats, and until a Machine
    /// has sent one its Services and its subnet are missing, not gone.
    fn keep_unreported(&self, assignment: &mut HeartbeatResponse) {
        let known = self.dns_entries.read().unwrap();
        for name in &assignment.unreported_services {
            if let Some(entry) = known.get(&name.to_lowercase()) {
                assignment.dns_entries.push(DnsEntry {
                    name: name.clone(),
                    ipv4: entry.ipv4.to_string(),
                    ipv6: entry.ipv6.map(|ipv6| ipv6.to_string()),
                });
            }
        }
        if let Some(network) = &self.network {
            let unreported = network
                .peers
                .iter()
                .filter(|peer| assignment.unreported_subnets.contains(&peer.subnet_index));
            assignment.peers.extend(unreported.cloned());
            // Sorted as the Coordinator sorts them, so that filling one in does not
            // read as a change to the network.
            assignment.peers.sort_by_key(|peer| peer.subnet_index);
        }
    }

    /// Make a heartbeat response the assignment this Machine follows.
    pub(super) fn accept(&mut self, mut response: HeartbeatResponse) {
        let services = std::mem::take(&mut response.services);
        let volumes = VolumeAssignment {
            declared: std::mem::take(&mut response.volumes),
            removed: std::mem::take(&mut response.removed_volumes),
        };
        self.learn_addresses(response);
        self.assignment.send_replace(Some(Arc::new(Assignment {
            services,
            volumes,
            network: self.network.clone(),
        })));
    }

    /// Take from a heartbeat response where everything is, without what this Machine
    /// is to run.
    pub(super) fn learn_addresses(&mut self, response: HeartbeatResponse) {
        // Replace the responder's mapping in one go: it is sent in full every
        // heartbeat, so a missed response is harmless (ADR 0001). DNS names have no
        // case, so the mapping is keyed by the lowercase name.
        *self.dns_entries.write().unwrap() = response
            .dns_entries
            .into_iter()
            .filter_map(|e| {
                let ipv4 = e.ipv4.parse().ok()?;
                let ipv6 = e.ipv6.as_deref().and_then(|s| s.parse().ok());
                Some((e.name.to_lowercase(), dns::Entry { ipv4, ipv6 }))
            })
            .collect();
        // The peer list changes as Machines join and report IPs; the subnet index
        // only when the Coordinator was rebuilt and handed them out anew.
        if let Some(index) = response.subnet_index {
            self.network = Some(MachineNetwork {
                subnet_index: index,
                peers: response.peers,
            });
        }
    }

    /// Write the assignment to the state dir if it changed. Readable by root only:
    /// Services carry resolved Secrets.
    fn save(&mut self, state_dir: &Path, assignment: &HeartbeatResponse) -> Result<()> {
        let json = serde_json::to_string(assignment)?;
        if json == self.saved {
            return Ok(());
        }
        std::fs::create_dir_all(state_dir)?;
        write_private(&state_dir.join(ASSIGNMENT_FILE), json.as_bytes())?;
        self.saved = json;
        Ok(())
    }
}

/// The last assignment, kept so a Machine that restarts while the Coordinator is
/// down still starts its Instances (ADR 0003).
const ASSIGNMENT_FILE: &str = "assignment.json";

/// The assignment saved last, if there is one. Volume removals are left out: the
/// operator may have declared a Volume again since, so only the Coordinator's
/// own answer may delete data.
pub(super) fn load_assignment(state_dir: &Path) -> Result<Option<HeartbeatResponse>> {
    let path = state_dir.join(ASSIGNMENT_FILE);
    let json = match std::fs::read(&path) {
        Ok(json) => json,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut assignment: HeartbeatResponse =
        serde_json::from_slice(&json).with_context(|| format!("parsing {}", path.display()))?;
    assignment.removed_volumes.clear();
    Ok(Some(assignment))
}

pub(super) fn format_labels(labels: &BTreeMap<String, String>) -> String {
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
    /// The removed Volumes whose data this Machine no longer has, so the
    /// Coordinator can stop asking for their deletion.
    #[serde(default)]
    pub deleted_volumes: Vec<String>,
    /// This Machine's IPv4 LAN address, as detected by its Keeper.
    #[serde(default)]
    pub lan_ipv4: Option<Ipv4Addr>,
    /// This Machine's IPv6 LAN address, when the Machine has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ipv6: Option<Ipv6Addr>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JoinRequest {
    pub name: String,
    /// Detected and custom (`--label`) labels at join time.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// This Machine's IPv4 LAN address, so its heartbeats count as in-cluster.
    #[serde(default)]
    pub lan_ipv4: Option<Ipv4Addr>,
    /// This Machine's IPv6 LAN address, when the Machine has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ipv6: Option<Ipv6Addr>,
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
    /// The Volumes whose data lives on this Machine: the Keeper keeps a
    /// directory for each of them under its volume store. Sent in full every
    /// heartbeat, like the assignment.
    #[serde(default)]
    pub volumes: Vec<String>,
    /// The Volumes the operator removed from this Machine: the Keeper deletes
    /// their data. Repeated until the Keeper confirms, so a missed response or
    /// a Machine that was down is harmless.
    #[serde(default)]
    pub removed_volumes: Vec<String>,
    /// The Services missing from `dns_entries` only because their Machine has not
    /// been heard from since the Coordinator started: their last known addresses
    /// still stand.
    #[serde(default)]
    pub unreported_services: Vec<String>,
    /// The subnets missing from `peers` for the same reason.
    #[serde(default)]
    pub unreported_subnets: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assignment() -> HeartbeatResponse {
        HeartbeatResponse {
            services: Vec::new(),
            dns_entries: Vec::new(),
            subnet_index: Some(1),
            peers: Vec::new(),
            volumes: vec!["data".to_string()],
            removed_volumes: vec!["old".to_string()],
            unreported_services: Vec::new(),
            unreported_subnets: Vec::new(),
        }
    }

    fn entry(name: &str, ipv4: &str) -> DnsEntry {
        DnsEntry {
            name: name.to_string(),
            ipv4: ipv4.to_string(),
            ipv6: None,
        }
    }

    fn peer(subnet_index: u8) -> RoutingPeer {
        RoutingPeer {
            subnet_index,
            lan_ipv4: Ipv4Addr::new(192, 168, 1, subnet_index),
            lan_ipv6: None,
        }
    }

    #[test]
    fn a_restarted_coordinator_does_not_make_known_addresses_disappear() {
        let dns = dns::Entries::default();
        let (mut inbox, assignments) = Inbox::new(dns.clone());
        let mut before = assignment();
        before.dns_entries = vec![entry("Web", "10.2.0.2"), entry("gone", "10.3.0.2")];
        before.peers = vec![peer(2), peer(3), peer(4)];
        inbox.accept(before);

        // m4 has reported again, m2 has not, and m3 is no longer in the cluster.
        let mut after = assignment();
        after.dns_entries = vec![entry("api", "10.4.0.2")];
        after.unreported_services = vec!["Web".to_string(), "never-seen".to_string()];
        after.peers = vec![peer(4)];
        after.unreported_subnets = vec![2];
        inbox.keep_unreported(&mut after);
        inbox.accept(after);

        let names: Vec<String> = dns.read().unwrap().keys().cloned().collect();
        assert_eq!(names, ["api", "web"]);
        let followed = assignments.borrow().clone().unwrap();
        assert_eq!(followed.network.as_ref().unwrap().peers, [peer(2), peer(4)]);
    }

    #[test]
    fn an_assignment_to_run_nothing_is_an_assignment() {
        let (mut inbox, assignments) = Inbox::new(Default::default());
        // Where everything is says nothing about what to run.
        inbox.learn_addresses(assignment());
        assert!(assignments.borrow().is_none());

        inbox.accept(assignment());
        let followed = assignments.borrow().clone().unwrap();
        assert!(followed.services.is_empty());
        assert_eq!(followed.network.as_ref().unwrap().subnet_index, 1);
        assert_eq!(followed.volumes.removed, ["old"]);
    }

    #[test]
    fn a_saved_assignment_comes_back_private_and_without_volume_removals() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("roddare-assignment-{}", std::process::id()));
        assert!(load_assignment(&dir).unwrap().is_none());

        let (mut inbox, _assignments) = Inbox::new(Default::default());
        inbox.save(&dir, &assignment()).unwrap();
        let mode = std::fs::metadata(dir.join(ASSIGNMENT_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let loaded = load_assignment(&dir).unwrap().unwrap();
        assert_eq!(loaded.volumes, ["data"]);
        assert!(loaded.removed_volumes.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
