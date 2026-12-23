//! Placement: which Machine takes which Service, and why a Service that no
//! Machine can take is waiting.

use super::desired::{DesiredState, ReservedPort};
use super::{MachineRecord, Secret, Volume};
use crate::domain::{EnvValue, LabelConstraint, ServiceSpec};
use std::collections::{BTreeMap, BTreeSet};

/// The first Secret a Service references that does not exist yet, if any.
pub fn missing_secret<'a>(
    spec: &'a ServiceSpec,
    secrets: &BTreeMap<String, Secret>,
) -> Option<&'a str> {
    spec.env.values().find_map(|value| match value {
        EnvValue::Secret(reference) if !secrets.contains_key(&reference.secret) => {
            Some(reference.secret.as_str())
        }
        _ => None,
    })
}

/// The Machine a Service is pinned to by its Volumes: the Machine holding the
/// first Volume it mounts, if it mounts any. `validate_spec` has already
/// rejected a Service whose Volumes sit on two different Machines.
pub fn pinned_machine<'a>(
    spec: &'a ServiceSpec,
    volumes: &'a BTreeMap<String, Volume>,
) -> Option<&'a str> {
    let first = spec.mounts.first()?;
    volumes.get(&first.volume).map(|v| v.machine.as_str())
}

/// The Machine a declaration can only ever run on, named by the operator or by
/// the Volumes it mounts.
pub fn pin_of<'a>(spec: &'a ServiceSpec, volumes: &'a BTreeMap<String, Volume>) -> Option<&'a str> {
    spec.on.as_deref().or_else(|| pinned_machine(spec, volumes))
}

/// Whether a Machine can run containers: only Linux can. A Machine whose Keeper
/// has not told its `os` yet is given the benefit of the doubt.
fn runs_containers(machine: &MachineRecord) -> bool {
    machine.labels.get("os").is_none_or(|os| os == "linux")
}

/// One thing a declaration asks of the Machine that runs it, whatever else runs
/// there. Placement and the reason a Service waits both go through this list, so
/// they cannot disagree.
enum Requirement<'a> {
    /// The data never moves, so a Service that mounts a Volume only ever runs on
    /// that Volume's Machine.
    HoldsVolume { volume: &'a str, machine: &'a str },
    /// The operator named the Machine.
    Named(&'a str),
    /// The operator asked for a label.
    HasLabel(&'a LabelConstraint),
    /// Every Service is a Container Service.
    RunsContainers,
}

impl Requirement<'_> {
    fn is_met_by(&self, machine: &MachineRecord) -> bool {
        match self {
            Requirement::HoldsVolume { machine: name, .. } | Requirement::Named(name) => {
                machine.name == *name
            }
            Requirement::HasLabel(c) => machine.labels.get(&c.key) == Some(&c.value),
            Requirement::RunsContainers => runs_containers(machine),
        }
    }

    /// What to tell the operator when no Machine is left that meets this one.
    fn unmet_reason(&self, spec: &ServiceSpec) -> String {
        match self {
            Requirement::HoldsVolume { volume, machine } => {
                format!("no Machine named {machine} (Volume '{volume}' is on it)")
            }
            Requirement::Named(name) => format!("no Machine named {name}"),
            Requirement::HasLabel(c) => match &spec.on {
                Some(on) => format!("Machine {on} does not have label {}={}", c.key, c.value),
                None => format!("no Machine with label {}={}", c.key, c.value),
            },
            Requirement::RunsContainers => "no Linux Machine to run the container on".to_string(),
        }
    }
}

/// Everything `spec` requires of a Machine, in the order a missing one is
/// explained.
fn requirements<'a>(
    spec: &'a ServiceSpec,
    volumes: &'a BTreeMap<String, Volume>,
) -> Vec<Requirement<'a>> {
    let mut requirements = Vec::new();
    if let Some(machine) = pinned_machine(spec, volumes) {
        let volume = &spec.mounts[0].volume;
        requirements.push(Requirement::HoldsVolume { volume, machine });
    }
    requirements.extend(spec.on.as_deref().map(Requirement::Named));
    requirements.extend(spec.constraints.iter().map(Requirement::HasLabel));
    requirements.push(Requirement::RunsContainers);
    requirements
}

/// Does this Machine meet every requirement of the declaration?
pub fn machine_satisfies(
    machine: &MachineRecord,
    spec: &ServiceSpec,
    volumes: &BTreeMap<String, Volume>,
) -> bool {
    requirements(spec, volumes)
        .iter()
        .all(|requirement| requirement.is_met_by(machine))
}

/// Why no Machine can take this Service, for `service ls`. Called only for a
/// Service that is waiting, so every candidate that meets the requirements is
/// stale or blocked by a Machine port.
pub fn waiting_reason(
    spec: &ServiceSpec,
    desired: &DesiredState,
    live: &BTreeSet<String>,
    reserved: &ReservedPort,
) -> String {
    if let Some(secret) = missing_secret(spec, &desired.secrets) {
        return format!("no Secret named '{secret}'");
    }
    let mut candidates: Vec<&MachineRecord> = desired.machines.values().collect();
    for requirement in requirements(spec, &desired.volumes) {
        candidates.retain(|m| requirement.is_met_by(m));
        if candidates.is_empty() {
            return requirement.unmet_reason(spec);
        }
    }
    // Each Machine left standing has something in the way of its own: a Machine port
    // that is taken, or that it is not there to take the Service. All are named,
    // since any one of them going away is enough.
    let mut reasons = Vec::new();
    let mut silent = Vec::new();
    for machine in candidates {
        if let Some(conflict) = desired.port_conflict(&machine.name, spec, reserved) {
            reasons.push(conflict);
        } else if !live.contains(&machine.name) {
            silent.push(machine.name.as_str());
        }
    }
    if !silent.is_empty() {
        reasons.push(format!("no heartbeat from {}", silent.join(", ")));
    }
    reasons.join("; ")
}

/// Place every Service that has no Machine yet on one of the `live` Machines: a
/// stale one may never start it. Returns whether any Service was placed.
///
/// Services are processed in name order for determinism, and each placement
/// counts towards its Machine's load, so two new Services land on different
/// Machines when both start empty. The qualifying Machine with the fewest
/// assigned Services wins; ties go to the alphabetically first name.
pub fn place_unassigned_services(
    state: &mut DesiredState,
    live: &BTreeSet<String>,
    reserved: &ReservedPort,
) -> bool {
    let mut loads: BTreeMap<String, usize> =
        state.machines.keys().map(|m| (m.clone(), 0)).collect();
    let mut placed = false;
    for svc in state.services.values() {
        if let Some(m) = &svc.machine {
            *loads.entry(m.clone()).or_insert(0) += 1;
        }
    }

    let pending: Vec<String> = state
        .services
        .iter()
        .filter(|(_, s)| s.machine.is_none())
        .map(|(n, _)| n.clone())
        .collect();

    for name in pending {
        let Some(spec) = state.services.get(&name).map(|s| s.spec.clone()) else {
            continue;
        };
        let mut best: Option<(String, usize)> = None;
        for (machine_name, load) in &loads {
            if !live.contains(machine_name) || !state.can_host(machine_name, &spec, reserved) {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|(_, best_load)| *load < *best_load)
            {
                best = Some((machine_name.clone(), *load));
            }
        }
        if let Some((machine_name, _)) = best {
            placed = true;
            *loads.get_mut(&machine_name).expect("loaded above") += 1;
            state
                .services
                .get_mut(&name)
                .expect("pending names come from services")
                .machine = Some(machine_name);
        }
        // Otherwise the Service stays unassigned; `service ls` explains why.
    }
    placed
}
