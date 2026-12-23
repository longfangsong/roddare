//! Talking to the Coordinator: the heartbeat and join wire shapes, and the
//! loop that sends them (ADR 0001 — Keepers initiate all communication).

use super::{Config, KeeperState, MachineNetwork, SharedKeeperState, VolumeAssignment};
use crate::domain::{DnsEntry, InstanceReport, RoutingPeer, ServiceSpec};
use crate::infra::dns;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub(super) async fn heartbeat_once(
    http: &reqwest::Client,
    cfg: &Config,
    detected: &BTreeMap<String, String>,
    shared: &SharedKeeperState,
    lan_ipv4: Option<&str>,
    lan_ipv6: Option<&str>,
    dns_entries: &dns::Entries,
) {
    let (reports, deleted_volumes) = {
        let state = shared.lock().await;
        (
            state.instances.values().cloned().collect(),
            state.deleted_volumes.clone(),
        )
    };
    let body = HeartbeatRequest {
        labels: detected.clone(),
        instances: reports,
        deleted_volumes,
        lan_ipv4: lan_ipv4.map(str::to_string),
        lan_ipv6: lan_ipv6.map(str::to_string),
    };
    let url = format!(
        "{}/api/v1/machines/{}/heartbeat",
        cfg.coordinator, cfg.machine
    );
    let mut resp = http.post(&url).json(&body).send().await;
    if let Ok(r) = &resp
        && r.status() == reqwest::StatusCode::UNAUTHORIZED
        && let Some(key) = &cfg.access_key
    {
        // A Machine whose LAN address changed looks external; re-authenticate
        // with its Access key, which also lets the Coordinator learn the new
        // address from the heartbeat body (ADR 0008).
        resp = http.post(&url).bearer_auth(key).json(&body).send().await;
    }
    match resp {
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
            // The Coordinator lost its state; re-join as the same Machine.
            if let Err(e) = join(http, cfg, detected, lan_ipv4, lan_ipv6).await {
                eprintln!("roddare: could not re-join {}: {e:#}", cfg.coordinator);
            }
        }
        Ok(resp) if resp.status().is_success() => match resp.json::<HeartbeatResponse>().await {
            Ok(mut assignment) => {
                let mut state = shared.lock().await;
                keep_unreported(&state, dns_entries, &mut assignment);
                if let Err(e) = save_assignment(&cfg.state_dir, &assignment, &mut state) {
                    eprintln!("roddare: could not save the assignment: {e:#}");
                }
                accept_assignment(&mut state, dns_entries, assignment);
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

/// Fill in what the Coordinator does not know yet with what this Machine knows:
/// a restarted Coordinator learns addresses from heartbeats, and until a Machine
/// has sent one its Services and its subnet are missing, not gone.
fn keep_unreported(
    state: &KeeperState,
    dns_entries: &dns::Entries,
    assignment: &mut HeartbeatResponse,
) {
    let known = dns_entries.read().unwrap();
    for name in &assignment.unreported_services {
        if let Some(entry) = known.get(&name.to_lowercase()) {
            assignment.dns_entries.push(DnsEntry {
                name: name.clone(),
                ipv4: entry.ipv4.to_string(),
                ipv6: entry.ipv6.map(|ipv6| ipv6.to_string()),
            });
        }
    }
    if let Some(network) = &state.network {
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
pub(super) fn accept_assignment(
    state: &mut KeeperState,
    dns_entries: &dns::Entries,
    assignment: HeartbeatResponse,
) {
    state.assigned = assignment.services.clone();
    state.volumes = VolumeAssignment {
        declared: assignment.volumes.clone(),
        removed: assignment.removed_volumes.clone(),
    };
    learn_addresses(state, dns_entries, assignment);
    state.assignment_received = true;
}

/// Take from a heartbeat response where everything is, without what this Machine
/// is to run.
pub(super) fn learn_addresses(
    state: &mut KeeperState,
    dns_entries: &dns::Entries,
    assignment: HeartbeatResponse,
) {
    // Replace the responder's mapping in one go: it is sent in full every
    // heartbeat, so a missed response is harmless (ADR 0001). DNS names have no
    // case, so the mapping is keyed by the lowercase name.
    *dns_entries.write().unwrap() = assignment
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
    if let Some(index) = assignment.subnet_index {
        state.network = Some(MachineNetwork {
            subnet_index: index,
            peers: assignment.peers,
        });
    }
}

/// The last assignment, kept so a Machine that restarts while the Coordinator is
/// down still starts its Instances (ADR 0003).
const ASSIGNMENT_FILE: &str = "assignment.json";

/// Write the assignment to the state dir if it changed. Readable by root only:
/// Services carry resolved Secrets.
fn save_assignment(
    state_dir: &Path,
    assignment: &HeartbeatResponse,
    state: &mut KeeperState,
) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let json = serde_json::to_string(assignment)?;
    if json == state.saved_assignment {
        return Ok(());
    }
    std::fs::create_dir_all(state_dir)?;
    let tmp = state_dir.join(format!(".{ASSIGNMENT_FILE}.tmp"));
    // The mode only applies to a file this creates.
    std::fs::remove_file(&tmp).ok();
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?
        .write_all(json.as_bytes())?;
    std::fs::rename(&tmp, state_dir.join(ASSIGNMENT_FILE))?;
    state.saved_assignment = json;
    Ok(())
}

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

pub(super) async fn join(
    http: &reqwest::Client,
    cfg: &Config,
    detected: &BTreeMap<String, String>,
    lan_ipv4: Option<&str>,
    lan_ipv6: Option<&str>,
) -> Result<()> {
    let mut labels = detected.clone();
    for (k, v) in &cfg.labels {
        labels.insert(k.clone(), v.clone());
    }
    let mut req = http
        .post(format!("{}/api/v1/join", cfg.coordinator))
        .json(&JoinRequest {
            name: cfg.machine.clone(),
            labels,
            lan_ipv4: lan_ipv4.map(str::to_string),
            lan_ipv6: lan_ipv6.map(str::to_string),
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
    pub lan_ipv4: Option<String>,
    /// This Machine's IPv6 LAN address, when the Machine has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ipv6: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct JoinRequest {
    pub name: String,
    /// Detected and custom (`--label`) labels at join time.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// This Machine's IPv4 LAN address, so its heartbeats count as in-cluster.
    #[serde(default)]
    pub lan_ipv4: Option<String>,
    /// This Machine's IPv6 LAN address, when the Machine has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ipv6: Option<String>,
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
            lan_ipv4: format!("192.168.1.{subnet_index}"),
            lan_ipv6: None,
        }
    }

    #[test]
    fn a_restarted_coordinator_does_not_make_known_addresses_disappear() {
        let (mut state, dns) = (KeeperState::default(), dns::Entries::default());
        let mut before = assignment();
        before.dns_entries = vec![entry("Web", "10.2.0.2"), entry("gone", "10.3.0.2")];
        before.peers = vec![peer(2), peer(3), peer(4)];
        accept_assignment(&mut state, &dns, before);

        // m4 has reported again, m2 has not, and m3 is no longer in the cluster.
        let mut after = assignment();
        after.dns_entries = vec![entry("api", "10.4.0.2")];
        after.unreported_services = vec!["Web".to_string(), "never-seen".to_string()];
        after.peers = vec![peer(4)];
        after.unreported_subnets = vec![2];
        keep_unreported(&state, &dns, &mut after);
        accept_assignment(&mut state, &dns, after);

        assert!(state.assignment_received);
        let names: Vec<String> = dns.read().unwrap().keys().cloned().collect();
        assert_eq!(names, ["api", "web"]);
        assert_eq!(state.network.unwrap().peers, [peer(2), peer(4)]);
    }

    #[test]
    fn an_assignment_to_run_nothing_is_an_assignment() {
        let mut state = KeeperState::default();
        assert!(!state.assignment_received);
        accept_assignment(&mut state, &Default::default(), assignment());
        assert!(state.assignment_received);
        assert_eq!(state.network.unwrap().subnet_index, 1);
        assert_eq!(state.volumes.removed, ["old"]);
    }

    #[test]
    fn a_saved_assignment_comes_back_private_and_without_volume_removals() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("roddare-assignment-{}", std::process::id()));
        assert!(load_assignment(&dir).unwrap().is_none());

        let mut state = KeeperState::default();
        save_assignment(&dir, &assignment(), &mut state).unwrap();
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
