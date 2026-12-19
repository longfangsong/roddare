//! Placement: which Machine takes which Service, and why a Service that no
//! Machine can take is waiting.

use super::desired::DesiredState;
use crate::domain::{EnvValue, MachinePort, MachineRecord, Secret, Service, ServiceSpec, Volume};
use std::collections::BTreeMap;

/// The shape a name takes when it is also a container id, a directory name or
/// a URL path segment: `[a-zA-Z0-9][a-zA-Z0-9_-]*`. Service names and Volume
/// names both follow it.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Reject a Stack name the cluster cannot use: it appears in URL paths and
/// exported files.
pub fn validate_stack_name(name: &str) -> Result<(), String> {
    if valid_name(name) {
        return Ok(());
    }
    Err(format!(
        "invalid stack name {name:?}: must match [a-zA-Z0-9][a-zA-Z0-9_-]*"
    ))
}

/// Reject a Volume name the cluster cannot use: it is a directory name under
/// the Machine's volume store.
pub fn validate_volume_name(name: &str) -> Result<(), String> {
    if valid_name(name) {
        return Ok(());
    }
    Err(format!(
        "invalid volume name {name:?}: must match [a-zA-Z0-9][a-zA-Z0-9_-]*"
    ))
}

/// Reject a Secret name the cluster cannot use: it appears in Service
/// declarations and URL paths.
pub fn validate_secret_name(name: &str) -> Result<(), String> {
    if valid_name(name) {
        return Ok(());
    }
    Err(format!(
        "invalid secret name {name:?}: must match [a-zA-Z0-9][a-zA-Z0-9_-]*"
    ))
}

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

/// The paths roddare mounts itself, so a Volume or a Declared File must not be
/// mounted over them.
const RESERVED_PATHS: &[&str] = &["/proc", "/dev", "/sys", "/etc/resolv.conf", "/etc/hosts"];

/// The largest content a Declared File may carry. It travels in the Desired
/// state and in every heartbeat, so it stays small (PRD 0006).
pub const MAX_DECLARED_FILE_BYTES: usize = 65536;

/// Whether two paths inside an Instance overlap: the same path, or one the
/// parent of the other. `/config` and `/config/app.yaml` overlap; `/config`
/// and `/configs` do not.
fn paths_overlap(a: &str, b: &str) -> bool {
    let within = |parent: &str, child: &str| {
        child == parent
            || child
                .strip_prefix(parent)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    within(a, b) || within(b, a)
}

/// Reject declarations the cluster cannot honour. The name doubles as part of
/// a container name (`roddare-<name>`), so it follows Docker's rules and then
/// some: `[a-zA-Z0-9][a-zA-Z0-9_-]*`.
pub fn validate_spec(spec: &ServiceSpec, volumes: &BTreeMap<String, Volume>) -> Result<(), String> {
    if !valid_name(&spec.name) {
        return Err(format!(
            "invalid service name {:?}: must match [a-zA-Z0-9][a-zA-Z0-9_-]*",
            spec.name
        ));
    }
    if spec
        .name
        .eq_ignore_ascii_case(roddare_sdk::COORDINATOR_NAME)
    {
        return Err(format!(
            "service name {:?} is reserved for the Coordinator",
            spec.name
        ));
    }
    if spec.image.trim().is_empty() {
        return Err("image must not be empty".to_string());
    }
    for (key, value) in &spec.env {
        if let EnvValue::Secret(reference) = value {
            validate_secret_name(&reference.secret)
                .map_err(|e| format!("environment variable {key:?} references a {e}"))?;
        }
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
    let mut pinned: Option<&str> = None;
    for (i, mount) in spec.mounts.iter().enumerate() {
        let path = mount.path.as_str();
        if !path.starts_with('/') || path == "/" {
            return Err(format!(
                "mount path {path:?} of Volume '{}' must be an absolute path other than /",
                mount.volume
            ));
        }
        let reserved = RESERVED_PATHS.iter().any(|r| {
            path == *r
                || path
                    .strip_prefix(r)
                    .is_some_and(|rest| rest.starts_with('/'))
        });
        if reserved {
            return Err(format!("mount path {path:?} is mounted by roddare itself"));
        }
        if spec.mounts[..i].iter().any(|m| m.volume == mount.volume) {
            return Err(format!("Volume '{}' is mounted twice", mount.volume));
        }
        let Some(volume) = volumes.get(&mount.volume) else {
            return Err(format!("no Volume named '{}'", mount.volume));
        };
        match pinned {
            None => pinned = Some(volume.machine.as_str()),
            // Data never moves, so one Instance cannot reach two Machines' data.
            Some(first) if first != volume.machine => {
                return Err(format!(
                    "Volumes '{}' and '{}' are on different Machines ({} and {})",
                    spec.mounts[0].volume, mount.volume, first, volume.machine
                ));
            }
            Some(_) => {}
        }
    }
    if let (Some(on), Some(pinned)) = (&spec.on, pinned)
        && on != pinned
    {
        return Err(format!(
            "declared on {on}, but Volume '{}' is on {pinned}",
            spec.mounts[0].volume
        ));
    }
    // Declared Files (PRD 0006): read-only files written into the Instance at
    // submission. They never pin the Service, but they must not collide with
    // each other, with a Volume, or with what roddare mounts itself.
    for (i, file) in spec.files.iter().enumerate() {
        let path = file.path.as_str();
        if !path.starts_with('/') || path == "/" || path.ends_with('/') {
            return Err(format!(
                "Declared File path {path:?} must be an absolute path other than /, not ending in /"
            ));
        }
        if path
            .split('/')
            .any(|segment| segment == "." || segment == "..")
        {
            return Err(format!(
                "Declared File path {path:?} must not contain . or .. segments"
            ));
        }
        if RESERVED_PATHS.iter().any(|r| paths_overlap(r, path)) {
            return Err(format!(
                "Declared File path {path:?} is mounted by roddare itself"
            ));
        }
        if spec.files[..i]
            .iter()
            .any(|other| paths_overlap(&other.path, path))
        {
            return Err(format!(
                "Declared File path {path:?} overlaps another Declared File"
            ));
        }
        for mount in &spec.mounts {
            if paths_overlap(&mount.path, path) {
                return Err(format!(
                    "Declared File path {path:?} overlaps Volume '{}' mounted at {:?}",
                    mount.volume, mount.path
                ));
            }
        }
        if file.content.len() > MAX_DECLARED_FILE_BYTES {
            return Err(format!(
                "Declared File {path:?} is too large ({} bytes; the limit is {MAX_DECLARED_FILE_BYTES})",
                file.content.len()
            ));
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

/// Does this Machine satisfy every constraint of the declaration?
pub fn machine_satisfies(
    machine: &MachineRecord,
    spec: &ServiceSpec,
    volumes: &BTreeMap<String, Volume>,
) -> bool {
    if let Some(on) = &spec.on
        && machine.name != *on
    {
        return false;
    }
    // A Service that uses a Volume only ever runs on that Volume's Machine: the
    // data never moves.
    if let Some(pinned) = pinned_machine(spec, volumes)
        && machine.name != pinned
    {
        return false;
    }
    spec.constraints
        .iter()
        .all(|c| machine.labels.get(&c.key).is_some_and(|v| v == &c.value))
}

/// Why no Machine can take this Service, for `service ls`. Called only for a
/// Service that is waiting, so every candidate that survives the constraints is
/// blocked by a Machine port.
pub fn waiting_reason(spec: &ServiceSpec, desired: &DesiredState) -> String {
    if let Some(secret) = missing_secret(spec, &desired.secrets) {
        return format!("no Secret named '{secret}'");
    }
    let mut candidates: Vec<&MachineRecord> = desired.machines.values().collect();
    if let Some(pinned) = pinned_machine(spec, &desired.volumes) {
        candidates.retain(|m| m.name == pinned);
        if candidates.is_empty() {
            return format!(
                "no Machine named {pinned} (Volume '{}' is on it)",
                spec.mounts[0].volume
            );
        }
    }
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
        // A Service whose Secret has not been created waits with a reason,
        // rather than being placed without the value it needs (story 61).
        if missing_secret(&spec, &state.secrets).is_some() {
            continue;
        }
        let mut best: Option<(String, usize)> = None;
        for (machine_name, load) in &loads {
            if !machine_satisfies(&state.machines[machine_name], &spec, &state.volumes) {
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
