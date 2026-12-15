//! Placement: which Machine takes which Service, and why a Service that no
//! Machine can take is waiting.

use super::desired::DesiredState;
use crate::domain::{MachinePort, MachineRecord, Service, ServiceSpec};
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
    for (i, port) in spec.ports.iter().enumerate() {
        if port.port == 0 {
            return Err("a Machine port must be between 1 and 65535".to_string());
        }
        // Two declarations of one port and protocol in the same Service would
        // be one Machine port claimed twice; the operator wrote it twice.
        if spec.ports[..i]
            .iter()
            .any(|p| p.port == port.port && p.protocol == port.protocol)
        {
            return Err(format!("Machine port {port} is declared twice"));
        }
    }
    Ok(())
}

/// The first Machine port of `spec` that another Service already claims on
/// `machine`, with that Service's name. `except` is the Service being declared
/// or updated, which never conflicts with itself.
///
/// A Machine port is claimed by its port number and protocol, per Machine: the
/// same number may be published on two different Machines, and TCP and UDP on
/// one number do not collide (PRD 0002).
pub fn port_conflict_on(
    services: &BTreeMap<String, Service>,
    machine: &str,
    spec: &ServiceSpec,
    except: &str,
) -> Option<(MachinePort, String)> {
    for port in &spec.ports {
        for (name, other) in services {
            if name == except || other.machine.as_deref() != Some(machine) {
                continue;
            }
            if other
                .spec
                .ports
                .iter()
                .any(|p| p.port == port.port && p.protocol == port.protocol)
            {
                return Some((port.clone(), name.clone()));
            }
        }
    }
    None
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

/// Why no Machine can take this Service, for `service ls`. Called only for a
/// Service that is waiting, so every candidate that survives the constraints is
/// blocked by a Machine port.
pub fn waiting_reason(spec: &ServiceSpec, desired: &DesiredState) -> String {
    let mut candidates: Vec<&MachineRecord> = desired.machines.values().collect();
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
    // Constraints left something standing: a Machine port claimed by another
    // Service is then the only thing in the way.
    for machine in &candidates {
        if let Some((port, holder)) =
            port_conflict_on(&desired.services, &machine.name, spec, &spec.name)
        {
            return format!(
                "Machine port {port} on {} is already a Machine port of '{holder}'",
                machine.name
            );
        }
    }
    // Unreachable: non-empty candidates with no port conflict mean the Service
    // is placeable.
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
        let Some(spec) = state.services.get(&name).map(|s| s.spec.clone()) else {
            continue;
        };
        let mut best: Option<(String, usize)> = None;
        for (machine_name, load) in &loads {
            if !machine_satisfies(&state.machines[machine_name], &spec) {
                continue;
            }
            // A Machine port another Service already claims there keeps this
            // Service off that Machine; it waits until the port is free.
            if port_conflict_on(&state.services, machine_name, &spec, &name).is_some() {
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
            state
                .services
                .get_mut(&name)
                .expect("pending names come from services")
                .machine = Some(machine_name);
        }
        // Otherwise the Service stays unassigned; `service ls` explains why.
    }
}
