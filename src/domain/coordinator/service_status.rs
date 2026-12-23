//! What a Service is doing right now: where the Desired state put it, and what the
//! Keeper there last reported.

use super::placement::waiting_reason;
use super::{DesiredState, ObservedState, ReservedPort, Service};
use crate::domain::{InstancePhase, InstanceReport};
use std::time::Instant;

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
    /// Exited, and to be started again; [`last_exit_reason`] says why.
    Restarting,
}

/// What one Service is doing right now, from the Desired state and what its
/// Keeper reports. A placed Service whose Keeper has not reported yet is
/// `Starting`; an unplaced one waits with a reason. What a stale Machine reported
/// last says nothing about now.
pub fn service_status(
    service: &Service,
    desired: &DesiredState,
    observed: &ObservedState,
    reserved: &ReservedPort,
    now: Instant,
) -> ServiceStatus {
    match &service.machine {
        None => ServiceStatus::Waiting {
            reason: waiting_reason(
                &service.spec,
                desired,
                &observed.live_machines(now),
                reserved,
            ),
        },
        Some(m) if observed.machine_is_stale(m, now) => ServiceStatus::Unknown,
        Some(m) => match observed.instances_of(m).get(&service.spec.name) {
            None => ServiceStatus::Starting,
            Some(report) => match report.phase {
                InstancePhase::Pulling => ServiceStatus::Pulling,
                InstancePhase::Running => ServiceStatus::Running,
                InstancePhase::Exited => ServiceStatus::Restarting,
            },
        },
    }
}

/// How many restarts its Keeper has performed for one Service.
pub fn restart_count(service: &Service, observed: &ObservedState) -> Option<u32> {
    last_report(service, observed).map(|r| r.restart_count)
}

/// What the Keeper of the Service's Machine last reported about its Instance.
fn last_report<'a>(service: &Service, observed: &'a ObservedState) -> Option<&'a InstanceReport> {
    observed
        .instances_of(service.machine.as_ref()?)
        .get(&service.spec.name)
}

/// A human-readable explanation of why an Instance exited, for `service show`.
pub(super) fn exit_reason(code: i64) -> String {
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
pub fn last_exit_reason(service: &Service, observed: &ObservedState) -> Option<String> {
    let report = last_report(service, observed)?;
    report
        .start_error
        .as_ref()
        .map(|e| format!("could not start: {e}"))
        .or_else(|| report.last_exit_code.map(exit_reason))
}
