//! The cluster's core nouns: what an operator declares and what the Keeper
//! observes. Pure domain vocabulary — no HTTP shapes, no views. The wire
//! protocols live with the application services that speak them
//! (`application/keeper.rs`, `application/coordinator.rs`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use roddare_sdk::{
    DeclaredFile, EnvValue, LabelConstraint, MachinePort, Mount, PortBind, PortProtocol, SecretRef,
    ServiceSpec,
};

/// An Access key as stored in the Desired state: its name and the SHA-256 hash
/// of its secret. The secret itself is shown once at creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessKeyRecord {
    pub name: String,
    pub hash: String,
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

/// A sensitive value managed apart from Service declarations and referenced by
/// name. The value is stored by the Coordinator so it can reach Keepers, but is
/// never returned by an API endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Secret {
    pub name: String,
    pub value: String,
}

/// A named group of Services and Volumes declared together and submitted as
/// a whole. Membership is stored here so removing a Stack takes exactly what
/// it declared with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stack {
    pub name: String,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub volumes: Vec<String>,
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
