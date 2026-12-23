//! The Coordinator's rules: what the cluster is asked to maintain, what Keepers
//! report, and which Machine runs which Service. No HTTP, no axum.
//!
//! - [`model`]: the records the Desired state holds;
//! - [`desired`]: the operator's declarations, the rules over them, and their
//!   persistence on disk;
//! - [`observed`]: what Keepers last reported — in memory only, rebuilt from
//!   heartbeats after a Coordinator restart (ADR 0003);
//! - [`placement`]: which Machine takes which Service, and why one waits;
//! - [`validation`]: what a declaration must look like to be taken;
//! - [`refusal`]: why the cluster refuses an operation.
//!
//! Questions that read both states together live at the bottom of this file:
//! they belong to neither state alone (which Machine a Service is assigned to
//! is in the Desired state; what its Keeper last reported is in the Observed
//! state), so neither type owns them.

mod desired;
mod model;
mod observed;
mod placement;
mod refusal;
mod validation;

pub use desired::{
    CoordinatorListener, DesiredState, hash_access_key, load, random_secret, save_atomic,
};
pub use model::{AccessKeyRecord, MachineRecord, Secret, Service, Volume};
pub use observed::ObservedState;
pub use placement::place_unassigned_services;
pub use refusal::Refusal;

use crate::domain::{DnsEntry, InstancePhase, RoutingPeer};
use placement::waiting_reason;
use std::time::SystemTime;

/// What one Service is doing right now, as the cluster sees it.
#[derive(Debug, Clone, PartialEq)]
pub enum ServiceStatus {
    /// No Machine can take it yet; carries why.
    Waiting {
        reason: String,
    },
    /// Its Machine is stale, so what its Instance is doing cannot be told.
    Unknown,
    /// Assigned, but its Keeper has not reported on it yet.
    Starting,
    Pulling,
    Running,
    Restarting {
        last_exit_code: Option<i64>,
    },
}

/// What one Service is doing right now, from the Desired state and what its
/// Keeper reports. A placed Service whose Keeper has not reported yet is
/// `Starting`; an unplaced one waits with a reason. What a stale Machine reported
/// last says nothing about now.
pub fn service_status(
    desired: &DesiredState,
    observed: &ObservedState,
    name: &str,
    now: SystemTime,
) -> Option<ServiceStatus> {
    let svc = desired.services.get(name)?;
    Some(match &svc.machine {
        None => ServiceStatus::Waiting {
            reason: waiting_reason(&svc.spec, desired, &observed.live_machines(now)),
        },
        Some(m) if observed.machine_is_stale(m, now) => ServiceStatus::Unknown,
        Some(m) => match observed.instances_of(m).get(name) {
            None => ServiceStatus::Starting,
            Some(report) => match report.phase {
                InstancePhase::Pulling => ServiceStatus::Pulling,
                InstancePhase::Running => ServiceStatus::Running,
                InstancePhase::Exited => ServiceStatus::Restarting {
                    last_exit_code: report.last_exit_code,
                },
            },
        },
    })
}

/// How many restarts its Keeper has performed for one Service.
pub fn restart_count(desired: &DesiredState, observed: &ObservedState, name: &str) -> Option<u32> {
    let svc = desired.services.get(name)?;
    let machine = svc.machine.as_ref()?;
    observed
        .instances_of(machine)
        .get(name)
        .map(|r| r.restart_count)
}

/// A human-readable explanation of why an Instance exited, for `service show`.
pub fn exit_reason(code: i64) -> String {
    if (129..=192).contains(&code) {
        let signal = code - 128;
        return match signal_name(signal) {
            Some(name) => format!("killed by signal {signal} ({name})"),
            None => format!("killed by signal {signal}"),
        };
    }
    format!("exited with code {code}")
}

fn signal_name(signal: i64) -> Option<&'static str> {
    Some(match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGUSR1",
        11 => "SIGSEGV",
        12 => "SIGUSR2",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        16 => "SIGSTKFLT",
        17 => "SIGCHLD",
        18 => "SIGCONT",
        19 => "SIGSTOP",
        20 => "SIGTSTP",
        21 => "SIGTTIN",
        22 => "SIGTTOU",
        23 => "SIGURG",
        24 => "SIGXCPU",
        25 => "SIGXFSZ",
        26 => "SIGVTALRM",
        27 => "SIGPROF",
        28 => "SIGWINCH",
        29 => "SIGIO",
        30 => "SIGPWR",
        31 => "SIGSYS",
        _ => return None,
    })
}

/// Why one Service's Instance is not running or was restarted: the error that
/// kept it from starting, or else how the last one exited.
pub fn last_exit_reason(
    desired: &DesiredState,
    observed: &ObservedState,
    name: &str,
) -> Option<String> {
    let svc = desired.services.get(name)?;
    let report = observed.instances_of(svc.machine.as_ref()?).get(name)?;
    report
        .start_error
        .as_ref()
        .map(|e| format!("could not start: {e}"))
        .or_else(|| report.last_exit_code.map(exit_reason))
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
                lan_ipv4: observed.lan_ipv4_of(&m.name)?.to_string(),
                lan_ipv6: observed.lan_ipv6_of(&m.name).map(|a| a.to_string()),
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
            let machine_name = svc.machine.as_deref()?;
            let obs = observed.machines.get(machine_name)?;
            // Only resolve services whose Instance is actually running.
            let report = obs.instances.get(&svc.spec.name)?;
            if report.phase != InstancePhase::Running {
                return None;
            }
            Some(DnsEntry {
                name: svc.spec.name.clone(),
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
            svc.machine
                .as_deref()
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

#[cfg(test)]
mod tests;
