//! The observed state: what Keepers last reported about their Machine's
//! Instances, and the address each Machine is reached at.

use crate::domain::InstanceReport;
use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

/// A Machine whose heartbeat is older than this is `stale`: it is given no new
/// Service, and what its Instances are doing is unknown. The Services it already
/// has stay with it.
const STALE_AFTER: Duration = Duration::from_secs(10);

/// What Keepers report: each Machine's last heartbeat and its Instances'
/// current phases. In memory only; rebuilt from heartbeats after a
/// Coordinator restart (ADR 0003).
#[derive(Debug, Default)]
pub struct ObservedState {
    /// Read by the questions the `coordinator` module answers over both states (DNS
    /// entries, routing peers), so the field is visible to the parent module.
    pub(super) machines: HashMap<String, MachineObservation>,
}

#[derive(Debug, Default)]
pub(super) struct MachineObservation {
    /// On the monotonic clock: were the system clock set back, a Machine that has
    /// gone silent would count as live until the clock caught up.
    pub(super) last_heartbeat: Option<Instant>,
    pub(super) instances: HashMap<String, InstanceReport>,
    /// The Machine's IPv4 LAN address as reported by its Keeper. Peers route
    /// to this address to reach the Machine's IPv4 subnet (ADR 0006).
    pub(super) lan_ipv4: Option<Ipv4Addr>,
    /// The Machine's IPv6 LAN address, when the Machine has one (ADR 0013).
    pub(super) lan_ipv6: Option<Ipv6Addr>,
}

impl MachineObservation {
    /// Take the reported LAN addresses, keeping the known one where a family is
    /// absent or unusable.
    fn set_lan_addresses(&mut self, lan_ipv4: Option<String>, lan_ipv6: Option<String>) {
        let ipv4 = lan_ipv4.and_then(|a| a.parse::<Ipv4Addr>().ok());
        if let Some(ipv4) = ipv4.filter(|&a| is_lan_address(a.into())) {
            self.lan_ipv4 = Some(ipv4);
        }
        let ipv6 = lan_ipv6.and_then(|a| a.parse::<Ipv6Addr>().ok());
        if let Some(ipv6) = ipv6.filter(|&a| is_lan_address(a.into())) {
            self.lan_ipv6 = Some(ipv6);
        }
    }
}

/// Whether a reported address can be a LAN address: requests from it are trusted
/// as in-cluster (ADR 0008), so loopback and link-local never qualify.
fn is_lan_address(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(ip) => !(ip.is_loopback() || ip.is_link_local() || ip.is_unspecified()),
        IpAddr::V6(ip) => !(ip.is_loopback() || ip.is_unicast_link_local() || ip.is_unspecified()),
    }
}

impl ObservedState {
    /// Record one heartbeat: when it arrived, what the Instances are doing,
    /// and the Machine's LAN address.
    pub fn record_heartbeat(
        &mut self,
        machine: String,
        instances: Vec<InstanceReport>,
        lan_ipv4: Option<String>,
        lan_ipv6: Option<String>,
        now: Instant,
    ) {
        let observation = self.machines.entry(machine).or_default();
        observation.last_heartbeat = Some(now);
        observation.instances = instances
            .into_iter()
            .map(|r| (r.service.clone(), r))
            .collect();
        observation.set_lan_addresses(lan_ipv4, lan_ipv6);
    }

    /// Record a Machine's LAN addresses at join time, before its first heartbeat.
    pub fn record_lan_addresses(
        &mut self,
        machine: String,
        lan_ipv4: Option<String>,
        lan_ipv6: Option<String>,
    ) {
        let observation = self.machines.entry(machine).or_default();
        observation.set_lan_addresses(lan_ipv4, lan_ipv6);
    }

    /// Whether any joined Machine has reported this LAN address (either family).
    pub fn has_lan_address(&self, addr: IpAddr) -> bool {
        self.machines.values().any(|o| match addr {
            IpAddr::V4(ip) => o.lan_ipv4 == Some(ip),
            IpAddr::V6(ip) => o.lan_ipv6 == Some(ip),
        })
    }

    pub fn last_heartbeat(&self, machine: &str) -> Option<Instant> {
        self.machines.get(machine)?.last_heartbeat
    }

    /// The IPv4 LAN address one Machine's Keeper last reported.
    pub fn lan_ipv4_of(&self, machine: &str) -> Option<Ipv4Addr> {
        self.machines.get(machine)?.lan_ipv4
    }

    /// The IPv6 LAN address one Machine's Keeper last reported.
    pub fn lan_ipv6_of(&self, machine: &str) -> Option<Ipv6Addr> {
        self.machines.get(machine)?.lan_ipv6
    }

    /// The Instances one Machine's Keeper has reported, by Service name.
    pub fn instances_of(&self, machine: &str) -> &HashMap<String, InstanceReport> {
        static EMPTY: std::sync::LazyLock<HashMap<String, InstanceReport>> =
            std::sync::LazyLock::new(HashMap::new);
        self.machines.get(machine).map_or(&EMPTY, |o| &o.instances)
    }

    /// Whether one Machine is `stale`: its last heartbeat is older than
    /// [`STALE_AFTER`], or it has never been heard from.
    pub fn machine_is_stale(&self, machine: &str, now: Instant) -> bool {
        match self.last_heartbeat(machine) {
            Some(t) => now.duration_since(t) > STALE_AFTER,
            None => true,
        }
    }

    /// The Machines that are not stale.
    pub fn live_machines(&self, now: Instant) -> BTreeSet<String> {
        self.machines
            .keys()
            .filter(|machine| !self.machine_is_stale(machine, now))
            .cloned()
            .collect()
    }

    /// Seconds since one Machine's last heartbeat, for display.
    pub fn heartbeat_age_secs(&self, machine: &str, now: Instant) -> Option<u64> {
        self.last_heartbeat(machine)
            .map(|t| now.duration_since(t).as_secs())
    }
}
