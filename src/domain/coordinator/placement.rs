//! Placement: which Machine takes which Service, and why a Service that no
//! Machine can take is waiting.

use super::desired::DesiredState;
use super::{MachineRecord, Secret, Volume};
use crate::domain::{EnvValue, LabelConstraint, ServiceSpec};
use std::collections::{BTreeMap, BTreeSet};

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

/// The shape of a name that is only ever a URL path segment: that of
/// [`valid_name`], plus `.` after the first character, as in a host name.
fn valid_dotted_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Reject a Machine name the cluster cannot use: its Keeper's heartbeats go to a
/// URL path that contains it.
pub fn validate_machine_name(name: &str) -> Result<(), String> {
    if valid_dotted_name(name) {
        return Ok(());
    }
    Err(format!(
        "invalid Machine name {name:?}: must match [a-zA-Z0-9][a-zA-Z0-9_.-]*"
    ))
}

/// Reject an Access key name the cluster cannot use: the key is revoked through a
/// URL path that contains it.
pub fn validate_access_key_name(name: &str) -> Result<(), String> {
    if valid_dotted_name(name) {
        return Ok(());
    }
    Err(format!(
        "invalid Access key name {name:?}: must match [a-zA-Z0-9][a-zA-Z0-9_.-]*"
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
    for capability in &spec.cap_add {
        if roddare_sdk::canonical_capability(capability).is_none() {
            return Err(format!(
                "invalid capability {capability:?}: expected a name like SYS_ADMIN or CAP_SYS_ADMIN"
            ));
        }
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
    // The requirements left something standing: what is in the way is a Machine port
    // that is taken, or that the Machine is not there to take the Service.
    for machine in &candidates {
        if let Some(conflict) = desired.port_conflict(&machine.name, spec) {
            return conflict;
        }
    }
    let names: Vec<&str> = candidates
        .iter()
        .filter(|m| !live.contains(&m.name))
        .map(|m| m.name.as_str())
        .collect();
    format!("no heartbeat from {}", names.join(", "))
}

/// Place every Service that has no Machine yet on one of the `live` Machines: a
/// stale one may never start it. Returns whether any Service was placed.
///
/// Services are processed in name order for determinism, and each placement
/// counts towards its Machine's load, so two new Services land on different
/// Machines when both start empty. The qualifying Machine with the fewest
/// assigned Services wins; ties go to the alphabetically first name.
pub fn place_unassigned_services(state: &mut DesiredState, live: &BTreeSet<String>) -> bool {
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
            if !live.contains(machine_name) || !state.can_host(machine_name, &spec) {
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
