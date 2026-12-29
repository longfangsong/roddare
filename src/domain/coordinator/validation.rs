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

/// The longest Service name: the Instance's host name is `roddare-<name>`, and Linux
/// allows 64 bytes.
const MAX_SERVICE_NAME_BYTES: usize = 56;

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
    validate_shm_size(&spec.shm_size)?;
    validate_ulimits(&spec.ulimits)?;
    validate_env(&spec.env)?;
    validate_ports(&spec.ports)?;
    validate_mounts(&spec.mounts)?;
    validate_files(&spec.files, &spec.mounts)?;
    validate_devices(&spec.devices)
}

fn validate_service_name(name: &str) -> Result<(), Refusal> {
    validate_name("service", name)?;
    if name.len() > MAX_SERVICE_NAME_BYTES {
        return invalid(format!(
            "service name {name:?} is too long: the limit is {MAX_SERVICE_NAME_BYTES} characters"
        ));
    }
    if name.eq_ignore_ascii_case(roddare_sdk::COORDINATOR_NAME) {
        return invalid(format!(
            "service name {name:?} is reserved for the Coordinator"
        ));
    }
    Ok(())
}

fn validate_devices(devices: &[String]) -> Result<(), Refusal> {
    for (i, device) in devices.iter().enumerate() {
        if !device.starts_with("/dev/") {
            return invalid(format!(
                "device path {device:?} must be an absolute path under /dev/"
            ));
        }
        validate_path("device path", device)?;
        if devices[..i].iter().any(|declared| declared == device) {
            return invalid(format!("device path {device:?} is declared twice"));
        }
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

fn validate_shm_size(shm_size: &Option<String>) -> Result<(), Refusal> {
    if let Some(size) = shm_size
        && roddare_sdk::parse_size(size).is_none()
    {
        return invalid(format!(
            "invalid shm_size {size:?}: expected a positive size such as 2g, 512m or a number of bytes"
        ));
    }
    Ok(())
}

fn validate_ulimits(ulimits: &BTreeMap<String, i64>) -> Result<(), Refusal> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for (name, value) in ulimits {
        let Some(canonical) = roddare_sdk::canonical_rlimit(name) else {
            return invalid(format!(
                "invalid ulimit {name:?}: expected a Linux resource limit name such as memlock or nofile"
            ));
        };
        if *value < -1 {
            return invalid(format!(
                "invalid ulimit {name:?} value {value}: expected -1 (unlimited) or a non-negative number"
            ));
        }
        if let Some(other) = seen.insert(canonical, name) {
            return invalid(format!("ulimit {name:?} duplicates {other:?}"));
        }
    }
    Ok(())
}

fn validate_env(env: &BTreeMap<String, EnvValue>) -> Result<(), Refusal> {
    for (key, value) in env {
        if key.is_empty() || key.contains(['=', '\0']) {
            return invalid(format!(
                "invalid environment variable name {key:?}: it must not be empty or contain = or a NUL byte"
            ));
        }
        match value {
            EnvValue::Secret(reference) => {
                validate_name("secret", &reference.secret).map_err(|e| {
                    Refusal::Invalid(format!("environment variable {key:?} references an {e}"))
                })?
            }
            EnvValue::Literal(value) => {
                validate_env_value(&format!("environment variable {key:?}"), value)?
            }
        }
    }
    Ok(())
}

/// Refuse a value no environment variable can hold. `what` it belongs to is named,
/// not the value: it may be a Secret's.
pub fn validate_env_value(what: &str, value: &str) -> Result<(), Refusal> {
    if value.contains('\0') {
        return invalid(format!("the value of {what} must not contain a NUL byte"));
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
        let path = mounted_at(mount);
        validate_path(&format!("mount path of Volume '{}'", mount.volume), path)?;
        if let Some(reserved) = RESERVED_PATHS.iter().find(|r| paths_overlap(r, path)) {
            return invalid(format!(
                "mount path {path:?} overlaps {reserved}, which roddare mounts itself"
            ));
        }
        // Mounts are made in the order they are declared, so a Volume inside an
        // earlier one is fine and the other way round is not.
        if let Some(hidden) = mounts[..i].iter().find(|m| is_within(path, mounted_at(m))) {
            return invalid(format!(
                "mount path {path:?} of Volume '{}' would hide Volume '{}' at {:?}, declared before it",
                mount.volume, hidden.volume, hidden.path
            ));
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
        validate_path("Declared File path", path)?;
        match (&file.content, &file.secret) {
            (Some(content), None) => validate_declared_file_size(path, content.len())?,
            (None, Some(secret)) => {
                validate_name("secret", secret).map_err(|e| {
                    Refusal::Invalid(format!("Declared File {path:?} references an {e}"))
                })?;
            }
            (Some(_), Some(_)) => {
                return invalid(format!(
                    "Declared File {path:?} must declare either content or secret, not both"
                ));
            }
            (None, None) => {
                return invalid(format!(
                    "Declared File {path:?} must declare either content or secret"
                ));
            }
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
        if let Some(mount) = mounts.iter().find(|m| paths_overlap(mounted_at(m), path)) {
            return invalid(format!(
                "Declared File path {path:?} overlaps Volume '{}' mounted at {:?}",
                mount.volume, mount.path
            ));
        }
    }
    Ok(())
}

/// Refuse a Declared File's content (inline or from a Secret) beyond the size
/// limit.
pub fn validate_declared_file_size(path: &str, bytes: usize) -> Result<(), Refusal> {
    if bytes > MAX_DECLARED_FILE_BYTES {
        return invalid(format!(
            "Declared File {path:?} is too large ({bytes} bytes; the limit is {MAX_DECLARED_FILE_BYTES})"
        ));
    }
    Ok(())
}

/// Where a Volume is mounted. A directory may be written with a `/` at the end.
fn mounted_at(mount: &Mount) -> &str {
    mount.path.strip_suffix('/').unwrap_or(&mount.path)
}

/// Refuse a path that is not written out plainly. The rules about which paths
/// collide compare them as text, so one path must have one spelling.
fn validate_path(what: &str, path: &str) -> Result<(), Refusal> {
    let plain = |segment: &str| !matches!(segment, "" | "." | "..") && !segment.contains('\0');
    if path
        .strip_prefix('/')
        .is_some_and(|rest| rest.split('/').all(plain))
    {
        return Ok(());
    }
    invalid(format!(
        "{what} {path:?} must be an absolute path other than /, without empty, . or .. segments"
    ))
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
