//! The cluster's core nouns: what an operator declares and what the Keeper
//! observes. Pure domain vocabulary — no HTTP shapes, no views. The wire
//! protocols live with the application services that speak them
//! (`application/keeper.rs`, `application/coordinator.rs`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A label equality a Machine must satisfy to run a Service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelConstraint {
    pub key: String,
    pub value: String,
}

/// The transport a Machine port carries. TCP unless the operator says UDP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortProtocol {
    #[default]
    Tcp,
    Udp,
}

impl PortProtocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            PortProtocol::Tcp => "tcp",
            PortProtocol::Udp => "udp",
        }
    }
}

/// Which of the Machine's addresses a Machine port answers on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortBind {
    /// Every address of the Machine: its LAN address and its loopback.
    #[default]
    Any,
    /// The Machine's loopback address only: only the Machine itself reaches it.
    Loopback,
}

/// A port on the Machine that runs the Service, forwarded to its Instance.
///
/// The number is the Service's own port: the Instance listens on it and the
/// Machine answers on it, so the operator keeps one number in mind (PRD 0002).
/// A Machine port is a declaration of its Service, so it follows the Service
/// when it is placed or moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachinePort {
    /// The Service's port, and the number the Machine answers on. Never 0.
    pub port: u16,
    #[serde(default)]
    pub protocol: PortProtocol,
    #[serde(default)]
    pub bind: PortBind,
}

impl MachinePort {
    /// How the operator writes it: `3425`, `3425/udp`, `127.0.0.1:3430`.
    pub fn label(&self) -> String {
        let mut out = String::new();
        if self.bind == PortBind::Loopback {
            out.push_str("127.0.0.1:");
        }
        out.push_str(&self.port.to_string());
        if self.protocol == PortProtocol::Udp {
            out.push_str("/udp");
        }
        out
    }
}

impl std::fmt::Display for MachinePort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label())
    }
}

/// A Volume mounted into a Container Service, at a path inside its Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mount {
    /// The Volume's name. It must already be declared.
    pub volume: String,
    /// Where it appears inside the Instance: an absolute path.
    pub path: String,
}

impl Mount {
    /// How the operator writes it: `data:/config`.
    pub fn label(&self) -> String {
        format!("{}:{}", self.volume, self.path)
    }
}

/// A named body of data on one Machine's local disk, existing independently of
/// whatever uses it.
///
/// A Service that mounts it is a **Pinned Service**: it only ever runs on this
/// Volume's Machine, and the data outlives the Service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub name: String,
    /// The Machine whose disk holds the data.
    pub machine: String,
}

/// A Container Service as declared by the operator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceSpec {
    /// Unique across the cluster; also the container name suffix (`roddare-<name>`).
    pub name: String,
    /// Image from a public registry.
    pub image: String,
    /// Overrides the image's `Cmd`; the image's `Entrypoint` still precedes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Overrides the image's `User`: `uid`, `name`, `uid:gid` or `name:group`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Placement constraint: only this Machine may run the Service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
    /// Placement constraints: label equalities the Machine must have.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<LabelConstraint>,
    /// Machine ports: ports on the Machine running the Service, forwarded to
    /// its Instance, for clients outside the cluster (PRD 0002).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<MachinePort>,
    /// Volumes mounted into the Instance. A Service that mounts one is pinned to
    /// that Volume's Machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<Mount>,
}

impl ServiceSpec {
    /// Canonical JSON of this declaration alone (used by the Keeper, which only
    /// holds a `ServiceSpec`).
    pub fn spec_json(&self) -> String {
        serde_json::to_string(self).expect("ServiceSpec always serializes")
    }
}

/// A Service in the Desired state: its declaration plus where it is assigned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Service {
    pub spec: ServiceSpec,
    /// The Machine this Service is assigned to; `None` while it waits to be placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

/// A Machine in the Desired state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineRecord {
    pub name: String,
    /// Detected labels (`os`, `arch`) plus operator-set ones.
    pub labels: BTreeMap<String, String>,
    /// The Machine's slice of the cluster subnet space: its Instances live on
    /// `10.<subnet_index>.0/24` (ADR 0006). Assigned by the Coordinator when
    /// the Machine joins and kept for its lifetime, so a rejoining Keeper gets
    /// the same addresses back. `None` only before the first join completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subnet_index: Option<u8>,
}

/// One DNS entry: a Service name mapped to the address its Instance listens on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsEntry {
    /// The Service name (without the `.roddare` suffix).
    pub name: String,
    /// The Instance's bridge IP as a dotted-quad string. Cluster-unique because
    /// each Machine owns a disjoint /24 (ADR 0006), so this address routes from
    /// any other Machine in the cluster.
    pub ip: String,
}

/// Another Machine a Keeper must be able to route to: which subnet, and the LAN
/// address that subnet is reached through. Crosses the heartbeat boundary, so it
/// serialises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingPeer {
    /// The peer's subnet index; its Instances live on `10.<index>.0/24`.
    pub subnet_index: u8,
    /// The peer's LAN address, the next hop for that subnet.
    pub lan_ip: String,
}

/// What an Instance is doing right now, as seen by its Keeper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstancePhase {
    Pulling,
    Running,
    Exited,
}

/// One Instance's current state as the Keeper reports it; carried in the
/// heartbeat to the Coordinator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceReport {
    pub service: String,
    pub phase: InstancePhase,
    #[serde(default)]
    pub restart_count: u32,
    #[serde(default)]
    pub last_exit_code: Option<i64>,
    /// The Instance's bridge IP, reported once its network is wired up. This is
    /// what DNS entries are built from (ADR 0006); `None` while the Instance is
    /// still pulling or has no namespace yet.
    #[serde(default)]
    pub ip: Option<String>,
}
