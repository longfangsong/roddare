//! What the command line is shown: the two states projected into the SDK's views.
//! The names passed in must exist in the Desired state.

use crate::domain::coordinator::{DesiredState, ObservedState, ReservedPort, ServiceStatus};
use roddare_sdk::{MachineView, SecretView, ServiceStateView, ServiceView, VolumeView};
use std::time::Instant;

/// Project one Service into what the command line shows: its declaration
/// plus its status and restart count from the observed state.
pub(super) fn service_view(
    name: &str,
    desired: &DesiredState,
    observed: &ObservedState,
    reserved_port: &ReservedPort,
) -> ServiceView {
    let service = &desired.services[name];
    let spec = service.spec();
    let last_exit_reason = service.last_exit_reason(observed);
    let state = match service.status(desired, observed, reserved_port, Instant::now()) {
        ServiceStatus::Waiting { reason } => ServiceStateView::Waiting { reason },
        ServiceStatus::Unknown => ServiceStateView::Unknown,
        ServiceStatus::Starting => ServiceStateView::Starting,
        ServiceStatus::Pulling => ServiceStateView::Pulling,
        ServiceStatus::Running => ServiceStateView::Running,
        ServiceStatus::Restarting => ServiceStateView::Restarting {
            last_exit_reason: last_exit_reason.clone(),
        },
    };
    // The count outlives the exit: it stays visible while the Instance runs.
    let restarts = service.restart_count(observed).unwrap_or(0);
    ServiceView {
        name: spec.name.clone(),
        image: spec.image.clone(),
        command: spec.command.clone(),
        env: spec.env.clone(),
        user: spec.user.clone(),
        on: spec.on.clone(),
        constraints: spec.constraints.clone(),
        ports: spec.ports.clone(),
        mounts: spec.mounts.clone(),
        files: spec.files.clone(),
        devices: spec.devices.clone(),
        cap_add: spec.cap_add.clone(),
        shm_size: spec.shm_size.clone(),
        ulimits: spec.ulimits.clone(),
        machine: service.machine().map(str::to_string),
        state,
        restarts,
        last_exit_reason,
    }
}

/// Project one Machine into what `machine ls` shows.
pub(super) fn machine_view(
    name: &str,
    desired: &DesiredState,
    observed: &ObservedState,
    now: Instant,
) -> MachineView {
    let machine = &desired.machines[name];
    MachineView {
        name: name.to_string(),
        labels: machine.labels.clone(),
        heartbeat_age_secs: observed.heartbeat_age_secs(name, now),
        stale: observed.machine_is_stale(name, now),
        services: desired.service_names_assigned_to(name),
        subnet_index: machine.subnet_index,
        lan_ipv4: observed.lan_ipv4_of(name).map(|a| a.to_string()),
        lan_ipv6: observed.lan_ipv6_of(name).map(|a| a.to_string()),
    }
}

/// Project one Volume into what `volume ls` shows.
pub(super) fn volume_view(name: &str, desired: &DesiredState) -> VolumeView {
    VolumeView {
        name: name.to_string(),
        machine: desired.volumes[name].machine.clone(),
        users: desired.volume_users(name),
        state: desired.volumes[name].state,
    }
}

/// Project one Secret into what `secret ls` shows: its name and users, never its
/// value.
pub(super) fn secret_view(name: &str, desired: &DesiredState) -> SecretView {
    SecretView {
        name: name.to_string(),
        users: desired.secret_users(name),
    }
}
