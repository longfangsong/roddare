//! The vocabulary the Coordinator and the Keepers share: what an operator
//! declares, what a Keeper observes, and how Machines find each other. No HTTP
//! shapes, no views. The wire protocols live with the application services that
//! speak them (`application/keeper/`, `application/coordinator/`).

use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, Ipv6Addr};

pub use roddare_sdk::{
    DeclaredFile, EnvValue, LabelConstraint, MachinePort, Mount, PortBind, PortProtocol, SecretRef,
    ServiceSpec,
};

/// One DNS entry: a Service name mapped to the addresses its Instance listens
/// on. Dual-stack: every Instance has an IPv4 bridge address, and a dual-stack
/// Machine's Instance also has an IPv6 one (ADR 0013).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsEntry {
    /// The Service name (without the `.roddare` suffix).
    pub name: String,
    /// The Instance's IPv4 bridge address as a dotted-quad string.
    pub ipv4: String,
    /// The Instance's IPv6 bridge address, absent on an IPv4-only Machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<String>,
}

/// Another Machine a Keeper must be able to route to: which subnets, and the LAN
/// addresses those subnets are reached through. Crosses the heartbeat boundary,
/// so it serialises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingPeer {
    /// The peer's subnet index; its Instances live on `10.<index>.0/24` and
    /// `fe00:<index>::/64` (ADR 0006, ADR 0013).
    pub subnet_index: u8,
    /// The peer's IPv4 LAN address, the next hop for its IPv4 subnet.
    pub lan_ipv4: Ipv4Addr,
    /// The peer's IPv6 LAN address, the next hop for its IPv6 subnet; absent
    /// on an IPv4-only peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ipv6: Option<Ipv6Addr>,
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
    /// Why the Instance could not be created or started at the last attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_error: Option<String>,
    /// The Instance's IPv4 bridge address, reported once its network is wired
    /// up. This is what DNS entries are built from (ADR 0006); `None` while the
    /// Instance is still pulling or has no namespace yet.
    #[serde(default)]
    pub ipv4: Option<String>,
    /// The Instance's IPv6 bridge address; absent on an IPv4-only Machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<String>,
}
