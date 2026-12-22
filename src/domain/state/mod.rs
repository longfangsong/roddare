//! The Desired state and the Observed state: what the cluster is asked to
//! maintain, what Keepers report, how it persists, and the rules over it
//! (validation, placement, labels).
//!
//! Pure domain logic — no HTTP, no axum. The two states live in their own
//! files:
//!
//! - [`desired`]: the operator's declarations, the rules over them, and their
//!   persistence on disk;
//! - [`observed`]: what Keepers last reported — in memory only, rebuilt from
//!   heartbeats after a Coordinator restart (ADR 0003);
//! - [`placement`]: which Machine takes which Service, and why one waits.
//!
//! Questions that read both states together live at the bottom of this file:
//! they belong to neither state alone (which Machine a Service is assigned to
//! is in the Desired state; what its Keeper last reported is in the Observed
//! state), so neither type owns them.

mod desired;
mod observed;
mod placement;

pub use desired::{DesiredState, LabelChangeError, load, save_atomic};
pub use observed::ObservedState;
pub use placement::place_unassigned_services;

use crate::domain::{DnsEntry, InstancePhase, RoutingPeer};
use placement::waiting_reason;

/// What one Service is doing right now, as the cluster sees it.
#[derive(Debug, Clone, PartialEq)]
pub enum ServiceStatus {
    /// No Machine can take it yet; carries why.
    Waiting {
        reason: String,
    },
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
/// `Starting`; an unplaced one waits with a reason.
pub fn service_status(
    desired: &DesiredState,
    observed: &ObservedState,
    name: &str,
) -> Option<ServiceStatus> {
    let svc = desired.services.get(name)?;
    Some(match &svc.machine {
        None => ServiceStatus::Waiting {
            reason: waiting_reason(&svc.spec, desired),
        },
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

/// The exit code of the last Instance of one Service that exited, if known.
pub fn last_exit_code(desired: &DesiredState, observed: &ObservedState, name: &str) -> Option<i64> {
    let svc = desired.services.get(name)?;
    let machine = svc.machine.as_ref()?;
    observed
        .instances_of(machine)
        .get(name)
        .and_then(|r| r.last_exit_code)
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

/// Readable exit reason of the last Instance of one Service that exited.
pub fn last_exit_reason(
    desired: &DesiredState,
    observed: &ObservedState,
    name: &str,
) -> Option<String> {
    last_exit_code(desired, observed, name).map(exit_reason)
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
                lan_ipv6: observed.lan_ipv6_of(&m.name).map(str::to_string),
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

#[cfg(test)]
mod tests;
