//! What the Coordinator and the Keepers say to each other: the join, the heartbeat
//! and the messages of the long-lived stream (ADR 0001 — Keepers initiate all
//! communication). Both roles use these shapes and neither owns them; they carry
//! domain types (ServiceSpec, InstanceReport) across the boundary.

use crate::domain::{DnsEntry, Forwarding, InstanceReport, RoutingPeer, ServiceSpec};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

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
    /// The forwarding plans of this Machine's Services: each one's own Machine
    /// ports that carry traffic straight to another Service. Sent in full every
    /// heartbeat, like the assignment.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub forwardings: BTreeMap<String, Vec<Forwarding>>,
}

/// Messages the Coordinator sends down a Keeper's stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoordinatorMessage {
    Hello,
    ExecStart {
        id: u64,
        service: String,
        command: Vec<String>,
        #[serde(default)]
        tty: bool,
        #[serde(default)]
        interactive: bool,
    },
    ExecStdin {
        id: u64,
        /// Base64-encoded bytes to write to the command's stdin.
        data: String,
    },
    ExecCloseStdin {
        id: u64,
    },
    ExecCancel {
        id: u64,
    },
    LogsRequest {
        id: u64,
        service: String,
        #[serde(default)]
        previous: bool,
    },
}

/// Which output stream a chunk of an exec came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecOutputStream {
    Stdout,
    Stderr,
}

/// Messages a Keeper sends up its stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KeeperMessage {
    Hello,
    ExecOutput {
        id: u64,
        stream: ExecOutputStream,
        /// Base64-encoded output bytes.
        data: String,
    },
    ExecFinished {
        id: u64,
        exit_code: i32,
    },
    ExecFailed {
        id: u64,
        message: String,
    },
    LogsResult {
        id: u64,
        logs: String,
    },
    LogsFailed {
        id: u64,
        message: String,
    },
}
