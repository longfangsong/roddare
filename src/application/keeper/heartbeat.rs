//! Talking to the Coordinator: the heartbeat and join wire shapes, and the
//! loop that sends them (ADR 0001 — Keepers initiate all communication).

use super::{Config, MachineNetwork, SharedKeeperState, VolumeAssignment};
use crate::domain::{DnsEntry, InstanceReport, RoutingPeer, ServiceSpec};
use crate::infra::dns;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(super) async fn heartbeat_once(
    http: &reqwest::Client,
    cfg: &Config,
    detected: &BTreeMap<String, String>,
    shared: &SharedKeeperState,
    lan_ipv4: &str,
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
        lan_ipv4: Some(lan_ipv4.to_string()),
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
            let _ = join(http, cfg, detected, lan_ipv4, lan_ipv6).await;
        }
        Ok(resp) if resp.status().is_success() => match resp.json::<HeartbeatResponse>().await {
            Ok(HeartbeatResponse {
                services,
                dns_entries: entries,
                subnet_index,
                peers,
                volumes,
                removed_volumes,
            }) => {
                // Replace the responder's mapping in one go: it is sent in full
                // every heartbeat, so a missed response is harmless (ADR 0001).
                *dns_entries.write().unwrap() = entries
                    .into_iter()
                    .filter_map(|e| {
                        let ipv4 = e.ipv4.parse().ok()?;
                        let ipv6 = e.ipv6.as_deref().and_then(|s| s.parse().ok());
                        Some((e.name, dns::Entry { ipv4, ipv6 }))
                    })
                    .collect();
                let mut state = shared.lock().await;
                state.assigned = services;
                state.volumes = VolumeAssignment {
                    declared: volumes,
                    removed: removed_volumes,
                };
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

pub(super) async fn join(
    http: &reqwest::Client,
    cfg: &Config,
    detected: &BTreeMap<String, String>,
    lan_ipv4: &str,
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
            lan_ipv4: Some(lan_ipv4.to_string()),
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
}
