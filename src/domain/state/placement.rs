//! Placement: which Machine takes which Service, and why a Service that no
//! Machine can take is waiting.

use super::desired::DesiredState;
use crate::domain::{MachineRecord, ServiceSpec};
use std::collections::BTreeMap;

/// Reject declarations the cluster cannot honour. The name doubles as part of
/// a container name (`roddare-<name>`), so it follows Docker's rules and then
/// some: `[a-zA-Z0-9][a-zA-Z0-9_-]*`.
pub fn validate_spec(spec: &ServiceSpec) -> Result<(), String> {
    let name_ok = !spec.name.is_empty()
        && spec
            .name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && spec
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !name_ok {
        return Err(format!(
            "invalid service name {:?}: must match [a-zA-Z0-9][a-zA-Z0-9_-]*",
            spec.name
        ));
    }
    if spec.image.trim().is_empty() {
        return Err("image must not be empty".to_string());
    }
    Ok(())
}

/// Does this Machine satisfy every constraint of the declaration?
pub fn machine_satisfies(machine: &MachineRecord, spec: &ServiceSpec) -> bool {
    #[allow(clippy::collapsible_if)]
    if let Some(on) = &spec.on {
        if machine.name != *on {
            return false;
        }
    }
    spec.constraints
        .iter()
        .all(|c| machine.labels.get(&c.key).is_some_and(|v| v == &c.value))
}

/// Why no Machine can take this Service, for `service ls`.
pub fn waiting_reason(spec: &ServiceSpec, machines: &BTreeMap<String, MachineRecord>) -> String {
    let mut candidates: Vec<&MachineRecord> = machines.values().collect();
    if let Some(on) = &spec.on {
        candidates.retain(|m| m.name == *on);
        if candidates.is_empty() {
            return format!("no Machine named {on}");
        }
    }
    for c in &spec.constraints {
        candidates.retain(|m| m.labels.get(&c.key).is_some_and(|v| v == &c.value));
        if candidates.is_empty() {
            return match &spec.on {
                Some(on) => format!("Machine {on} does not have label {}={}", c.key, c.value),
                None => format!("no Machine with label {}={}", c.key, c.value),
            };
        }
    }
    // Unreachable: non-empty candidates mean the Service is placeable.
    "no suitable Machine".to_string()
}

/// Place every Service that has no Machine yet.
///
/// Services are processed in name order for determinism, and each placement
/// counts towards its Machine's load, so two new Services land on different
/// Machines when both start empty. The qualifying Machine with the fewest
/// assigned Services wins; ties go to the alphabetically first name.
pub fn place_unassigned_services(state: &mut DesiredState) {
    let mut loads: BTreeMap<String, usize> =
        state.machines.keys().map(|m| (m.clone(), 0)).collect();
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
        // `state.services` and `state.machines` are disjoint fields, so the
        // mutable borrow of one does not conflict with reads of the other.
        let Some(service) = state.services.get_mut(&name) else {
            continue;
        };
        let mut best: Option<(String, usize)> = None;
        for (machine_name, load) in &loads {
            if !machine_satisfies(&state.machines[machine_name], &service.spec) {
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
            *loads.get_mut(&machine_name).expect("loaded above") += 1;
            service.machine = Some(machine_name);
        }
        // Otherwise the Service stays unassigned; `service ls` explains why.
    }
}
