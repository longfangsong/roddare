//! How Services and Machines reach each other, as each Keeper is told: DNS entries
//! and routes, from where the Desired state put things and the addresses Keepers
//! reported.

use super::{DesiredState, ObservedState};
use crate::domain::{DnsEntry, InstancePhase, RoutingPeer};
use std::net::IpAddr;

/// Whether `addr` is the LAN address of a joined Machine: the one its Keeper
/// reported, or the one remembered from before the Coordinator started until it
/// reports again.
pub fn is_machine_lan_address(
    desired: &DesiredState,
    observed: &ObservedState,
    addr: IpAddr,
) -> bool {
    desired.machines.values().any(|m| match addr {
        IpAddr::V4(ip) => observed.lan_ipv4_of(&m.name).or(m.lan_ipv4) == Some(ip),
        IpAddr::V6(ip) => observed.lan_ipv6_of(&m.name).or(m.lan_ipv6) == Some(ip),
    })
}

/// The other Machines `for_machine` must route to, each with the LAN address
/// that is the next hop for its subnet (ADR 0006). A Machine without a subnet
/// index yet, or that has not reported a LAN address, cannot be a route target
/// and is left out. Sorted by subnet index so the same cluster state always
/// yields the same list — the Keeper compares lists to decide whether to touch
/// the routing table at all.
pub fn routing_peers(
    desired: &DesiredState,
    observed: &ObservedState,
    for_machine: &str,
) -> Vec<RoutingPeer> {
    let mut peers: Vec<RoutingPeer> = desired
        .machines
        .values()
        .filter_map(|m| {
            if m.name == for_machine {
                return None;
            }
            Some(RoutingPeer {
                subnet_index: m.subnet_index?,
                lan_ipv4: observed.lan_ipv4_of(&m.name)?,
                lan_ipv6: observed.lan_ipv6_of(&m.name),
            })
        })
        .collect();
    peers.sort_by_key(|p| p.subnet_index);
    peers
}

/// Generate the full cluster-wide DNS mapping: every Service whose Instance is
/// Running and has reported a bridge IP. Returns entries sorted by name for
/// determinism.
///
/// The address is the Instance's own bridge IP, not its Machine's LAN address:
/// a container listens only inside its namespace, so the Machine address would
/// hand callers something nothing accepts (ADR 0006).
pub fn dns_entries(desired: &DesiredState, observed: &ObservedState) -> Vec<DnsEntry> {
    let mut entries: Vec<DnsEntry> = desired
        .services
        .values()
        .filter_map(|svc| {
            let machine = svc.machine()?;
            // Only resolve services whose Instance is actually running.
            let report = observed.instances_of(machine).get(svc.name())?;
            if report.phase != InstancePhase::Running {
                return None;
            }
            Some(DnsEntry {
                name: svc.name().to_string(),
                ipv4: report.ipv4.clone()?,
                ipv6: report.ipv6.clone(),
            })
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// The Services whose addresses are not in [`dns_entries`] only because their
/// Machine has not sent a heartbeat since this Coordinator started. A Keeper
/// keeps the address it already knows for these: absent is not gone.
pub fn unreported_services(desired: &DesiredState, observed: &ObservedState) -> Vec<String> {
    desired
        .services
        .iter()
        .filter(|(_, svc)| {
            svc.machine()
                .is_some_and(|m| observed.last_heartbeat(m).is_none())
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// The subnets missing from [`routing_peers`] only because their Machine has not
/// reported its LAN address since this Coordinator started.
pub fn unreported_subnets(
    desired: &DesiredState,
    observed: &ObservedState,
    for_machine: &str,
) -> Vec<u8> {
    desired
        .machines
        .values()
        .filter(|m| m.name != for_machine && observed.lan_ipv4_of(&m.name).is_none())
        .filter_map(|m| m.subnet_index)
        .collect()
}
