//! What a declaration must look like before the cluster takes it: names that fit
//! where they are used, and Service declarations an Instance can be made from.
//! Whether what it refers to exists is asked by the Desired state.

use super::Refusal;
use crate::domain::{DeclaredFile, EnvValue, MachinePort, Mount, ServiceSpec};
use std::collections::BTreeMap;

/// The paths roddare mounts itself, so a Volume or a Declared File must not be
/// mounted over them.
const RESERVED_PATHS: &[&str] = &["/proc", "/dev", "/sys", "/etc/resolv.conf", "/etc/hosts"];

/// The largest content a Declared File may carry. It travels in the Desired
/// state and in every heartbeat, so it stays small (PRD 0006).
pub const MAX_DECLARED_FILE_BYTES: usize = 65536;

fn invalid<T>(message: String) -> Result<T, Refusal> {
    Err(Refusal::Invalid(message))
}

/// Refuse the name of a Service, Volume or Secret (`kind`) that could not also be
/// a container id, a directory name or a URL path segment.
pub fn validate_name(kind: &str, name: &str) -> Result<(), Refusal> {
    if has_name_shape(name, "_-") {
        return Ok(());
    }
    invalid(format!(
        "invalid {kind} name {name:?}: must match [a-zA-Z0-9][a-zA-Z0-9_-]*"
    ))
}

/// Refuse the name of a Machine or Access key (`kind`) that could not be a URL path
/// segment. That is all it is used as, so it may contain `.`, as a host name does.
pub fn validate_dotted_name(kind: &str, name: &str) -> Result<(), Refusal> {
    if has_name_shape(name, "_-.") {
        return Ok(());
    }
    invalid(format!(
        "invalid {kind} name {name:?}: must match [a-zA-Z0-9][a-zA-Z0-9_.-]*"
    ))
}

/// A letter or digit, then letters, digits and `punctuation`.
fn has_name_shape(name: &str, punctuation: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || punctuation.contains(c))
}

/// Refuse a declaration no Instance can be made from, whatever the cluster holds.
pub fn validate_spec(spec: &ServiceSpec) -> Result<(), Refusal> {
    validate_service_name(&spec.name)?;
    if spec.image.trim().is_empty() {
        return invalid("image must not be empty".to_string());
    }
    validate_capabilities(&spec.cap_add)?;
    validate_env(&spec.env)?;
    validate_ports(&spec.ports)?;
    validate_mounts(&spec.mounts)?;
    validate_files(&spec.files, &spec.mounts)
}

fn validate_service_name(name: &str) -> Result<(), Refusal> {
    validate_name("service", name)?;
    if name.eq_ignore_ascii_case(roddare_sdk::COORDINATOR_NAME) {
        return invalid(format!(
            "service name {name:?} is reserved for the Coordinator"
        ));
    }
    Ok(())
}

fn validate_capabilities(capabilities: &[String]) -> Result<(), Refusal> {
    for capability in capabilities {
        if roddare_sdk::canonical_capability(capability).is_none() {
            return invalid(format!(
                "invalid capability {capability:?}: expected a name like SYS_ADMIN or CAP_SYS_ADMIN"
            ));
        }
    }
    Ok(())
}

fn validate_env(env: &BTreeMap<String, EnvValue>) -> Result<(), Refusal> {
    for (key, value) in env {
        if let EnvValue::Secret(reference) = value {
            validate_name("secret", &reference.secret).map_err(|e| {
                Refusal::Invalid(format!("environment variable {key:?} references an {e}"))
            })?;
        }
    }
    Ok(())
}

fn validate_ports(ports: &[MachinePort]) -> Result<(), Refusal> {
    for (i, port) in ports.iter().enumerate() {
        if port.port == 0 {
            return invalid("a Machine port must be between 1 and 65535".to_string());
        }
        // Two declarations of one port and protocol in the same Service would
        // be one Machine port claimed twice; the operator wrote it twice.
        if ports[..i]
            .iter()
            .any(|p| p.port == port.port && p.protocol == port.protocol)
        {
            return invalid(format!("Machine port {port} is declared twice"));
        }
    }
    Ok(())
}

fn validate_mounts(mounts: &[Mount]) -> Result<(), Refusal> {
    for (i, mount) in mounts.iter().enumerate() {
        let path = mount.path.as_str();
        if !path.starts_with('/') || path == "/" {
            return invalid(format!(
                "mount path {path:?} of Volume '{}' must be an absolute path other than /",
                mount.volume
            ));
        }
        if RESERVED_PATHS.iter().any(|r| is_within(r, path)) {
            return invalid(format!("mount path {path:?} is mounted by roddare itself"));
        }
        if mounts[..i].iter().any(|m| m.volume == mount.volume) {
            return invalid(format!("Volume '{}' is mounted twice", mount.volume));
        }
    }
    Ok(())
}

/// Declared Files (PRD 0006) are read-only files written into the Instance. They
/// must not collide with each other, with a Volume, or with what roddare mounts
/// itself.
fn validate_files(files: &[DeclaredFile], mounts: &[Mount]) -> Result<(), Refusal> {
    for (i, file) in files.iter().enumerate() {
        let path = file.path.as_str();
        if !path.starts_with('/') || path == "/" || path.ends_with('/') {
            return invalid(format!(
                "Declared File path {path:?} must be an absolute path other than /, not ending in /"
            ));
        }
        if path
            .split('/')
            .any(|segment| segment == "." || segment == "..")
        {
            return invalid(format!(
                "Declared File path {path:?} must not contain . or .. segments"
            ));
        }
        if RESERVED_PATHS.iter().any(|r| paths_overlap(r, path)) {
            return invalid(format!(
                "Declared File path {path:?} is mounted by roddare itself"
            ));
        }
        if files[..i]
            .iter()
            .any(|other| paths_overlap(&other.path, path))
        {
            return invalid(format!(
                "Declared File path {path:?} overlaps another Declared File"
            ));
        }
        if let Some(mount) = mounts.iter().find(|m| paths_overlap(&m.path, path)) {
            return invalid(format!(
                "Declared File path {path:?} overlaps Volume '{}' mounted at {:?}",
                mount.volume, mount.path
            ));
        }
        if file.content.len() > MAX_DECLARED_FILE_BYTES {
            return invalid(format!(
                "Declared File {path:?} is too large ({} bytes; the limit is {MAX_DECLARED_FILE_BYTES})",
                file.content.len()
            ));
        }
    }
    Ok(())
}

/// Whether `child` is `parent` or lies under it: `/config/app.yaml` is within
/// `/config`; `/configs` is not.
fn is_within(parent: &str, child: &str) -> bool {
    child
        .strip_prefix(parent)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether mounting at one of these paths would hide or replace the other.
fn paths_overlap(a: &str, b: &str) -> bool {
    is_within(a, b) || is_within(b, a)
}
