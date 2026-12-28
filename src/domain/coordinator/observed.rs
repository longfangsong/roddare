//! The observed state: what Keepers last reported about their Machine's
//! Instances, and the address each Machine is reached at.

use crate::domain::{InstancePhase, InstanceReport};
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
    machines: HashMap<String, MachineObservation>,
}

#[derive(Debug, Default)]
struct MachineObservation {
    /// On the monotonic clock: were the system clock set back, a Machine that has
    /// gone silent would count as live until the clock caught up.
    last_heartbeat: Option<Instant>,
    instances: HashMap<String, InstanceReport>,
    /// The Machine's IPv4 LAN address as reported by its Keeper. Peers route
    /// to this address to reach the Machine's IPv4 subnet (ADR 0006).
    lan_ipv4: Option<Ipv4Addr>,
    /// The Machine's IPv6 LAN address, when the Machine has one (ADR 0013).
    lan_ipv6: Option<Ipv6Addr>,
}

impl MachineObservation {
    /// Take the reported LAN addresses, keeping the known one where a family is
    /// absent or cannot be a LAN address.
    fn update_lan_addresses(&mut self, lan_ipv4: Option<Ipv4Addr>, lan_ipv6: Option<Ipv6Addr>) {
        if let Some(ipv4) = lan_ipv4.filter(|&a| is_lan_address(a.into())) {
            self.lan_ipv4 = Some(ipv4);
        }
        if let Some(ipv6) = lan_ipv6.filter(|&a| is_lan_address(a.into())) {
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
        lan_ipv4: Option<Ipv4Addr>,
        lan_ipv6: Option<Ipv6Addr>,
        now: Instant,
    ) {
        let observation = self.machines.entry(machine).or_default();
        observation.last_heartbeat = Some(now);
        observation.instances = instances
            .into_iter()
            .map(|r| (r.service.clone(), r))
            .collect();
        observation.update_lan_addresses(lan_ipv4, lan_ipv6);
    }

    /// Record a Machine's LAN addresses at join time, before its first heartbeat.
    pub fn record_lan_addresses(
        &mut self,
        machine: String,
        lan_ipv4: Option<Ipv4Addr>,
        lan_ipv6: Option<Ipv6Addr>,
    ) {
        let observation = self.machines.entry(machine).or_default();
        observation.update_lan_addresses(lan_ipv4, lan_ipv6);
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

    /// The Service whose running Instance has `addr` as one of its bridge
    /// addresses. This is how a request from inside the cluster names its
    /// Service without carrying a name it could forge.
    pub fn service_at(&self, addr: IpAddr) -> Option<&str> {
        let text = addr.to_string();
        self.machines.values().find_map(|machine| {
            machine.instances.values().find_map(|report| {
                if report.phase != InstancePhase::Running {
                    return None;
                }
                let matches = report.ipv4.as_deref() == Some(text.as_str())
                    || report.ipv6.as_deref() == Some(text.as_str());
                matches.then_some(report.service.as_str())
            })
        })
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
