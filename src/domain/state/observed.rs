//! The observed state: what Keepers last reported about their Machine's
//! Instances, and the address each Machine is reached at.

use crate::domain::InstanceReport;
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

/// A Machine whose heartbeat is older than this is shown as `stale`. Nothing
/// else happens: failure handling is out of scope for the PoC.
const STALE_AFTER: Duration = Duration::from_secs(10);

/// What Keepers report: each Machine's last heartbeat and its Instances'
/// current phases. In memory only; rebuilt from heartbeats after a
/// Coordinator restart (ADR 0003).
#[derive(Debug, Default)]
pub struct ObservedState {
    /// Read by the questions the `state` module answers over both states (DNS
    /// entries, routing peers), so the field is visible to the parent module.
    pub(super) machines: HashMap<String, MachineObservation>,
}

#[derive(Debug, Default)]
pub(super) struct MachineObservation {
    pub(super) last_heartbeat: Option<SystemTime>,
    pub(super) instances: HashMap<String, InstanceReport>,
    /// The Machine's LAN address as reported by its Keeper. Peers route to
    /// this address to reach the Machine's subnet (ADR 0006).
    pub(super) lan_ip: Option<String>,
}

impl ObservedState {
    /// Record one heartbeat: when it arrived, what the Instances are doing,
    /// and the Machine's LAN address.
    pub fn record_heartbeat(
        &mut self,
        machine: String,
        instances: Vec<InstanceReport>,
        lan_ip: Option<String>,
        now: SystemTime,
    ) {
        let observation = self.machines.entry(machine).or_default();
        observation.last_heartbeat = Some(now);
        observation.instances = instances
            .into_iter()
            .map(|r| (r.service.clone(), r))
            .collect();
        if lan_ip.is_some() {
            observation.lan_ip = lan_ip;
        }
    }

    /// Record a Machine's LAN address at join time, before its first heartbeat.
    pub fn record_lan_ip(&mut self, machine: String, lan_ip: String) {
        self.machines.entry(machine).or_default().lan_ip = Some(lan_ip);
    }

    /// Whether any joined Machine has reported this LAN address.
    pub fn has_lan_ip(&self, ip: &str) -> bool {
        self.machines
            .values()
            .any(|o| o.lan_ip.as_deref() == Some(ip))
    }

    pub fn last_heartbeat(&self, machine: &str) -> Option<SystemTime> {
        self.machines.get(machine)?.last_heartbeat
    }

    /// The LAN address one Machine's Keeper last reported.
    pub fn lan_ip_of(&self, machine: &str) -> Option<&str> {
        self.machines.get(machine)?.lan_ip.as_deref()
    }

    /// The Instances one Machine's Keeper has reported, by Service name.
    pub fn instances_of(&self, machine: &str) -> &HashMap<String, InstanceReport> {
        static EMPTY: std::sync::LazyLock<HashMap<String, InstanceReport>> =
            std::sync::LazyLock::new(HashMap::new);
        self.machines.get(machine).map_or(&EMPTY, |o| &o.instances)
    }

    /// Whether one Machine is `stale`: its last heartbeat is older than
    /// [`STALE_AFTER`], or it has never been heard from.
    pub fn machine_is_stale(&self, machine: &str, now: SystemTime) -> bool {
        match self.last_heartbeat(machine) {
            Some(t) => now.duration_since(t).unwrap_or_default() > STALE_AFTER,
            None => true,
        }
    }

    /// Seconds since one Machine's last heartbeat, for display.
    pub fn heartbeat_age_secs(&self, machine: &str, now: SystemTime) -> Option<u64> {
        self.last_heartbeat(machine)
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs())
    }
}
