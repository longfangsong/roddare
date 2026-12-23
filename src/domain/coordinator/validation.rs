//! What a declaration must look like before the cluster takes it: names that fit
//! where they are used, and Service declarations it can honour.

use super::Volume;
use crate::domain::{EnvValue, ServiceSpec};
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
