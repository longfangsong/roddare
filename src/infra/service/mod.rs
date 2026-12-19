//! Installing roddare as a boot service so the Coordinator and Keeper come
//! back after a reboot. A Machine has exactly one roddare process, so both
//! roles use the same service.
//!
//! [`systemd`] renders the unit and drives `systemctl` on Linux, [`launchd`]
//! renders the plist and drives `launchctl` on macOS. Both files expose the
//! same `render` / `install` / `uninstall`; which one is used is decided at
//! compile time, so callers see one module.

// The renderer of the platform we are not on is still compiled so its tests
// run everywhere; nothing calls it there.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod launchd;
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub mod systemd;

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What this Machine's service runs: the same flags the operator typed, plus
/// where the service manager should put the process output.
#[derive(Debug, Clone)]
pub struct Unit {
    pub description: String,
    pub executable: PathBuf,
    pub args: Vec<String>,
    /// Extra environment variables for the unit (for example a non-default
    /// `RODDARE_STATE_DIR` chosen when installing).
    pub environment: BTreeMap<String, String>,
    /// Where the service's stdout and stderr go. The Access key reaches the
    /// process as `--access-key-file` in `args`, so the key itself never
    /// appears in the unit file or on the command line.
    pub log_file: PathBuf,
}

#[cfg(not(target_os = "macos"))]
pub use systemd::{install, uninstall};

#[cfg(target_os = "macos")]
pub use launchd::{install, uninstall};

/// Write the service file, creating its directory if needed.
fn write_service_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating service directory {}", parent.display()))?;
    }
    std::fs::write(path, contents)
        .with_context(|| format!("writing service file {}", path.display()))
}

fn remove_service_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
    }
    Ok(())
}

/// The service manager opens the log file itself, so its directory must exist
/// before the unit is written.
fn create_log_dir(unit: &Unit) -> Result<()> {
    if let Some(parent) = unit.log_file.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating log directory {}", parent.display()))?;
    }
    Ok(())
}

pub fn write_access_key_file(path: &Path, key: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating access-key directory {}", parent.display()))?;
    }
    std::fs::write(path, format!("RODDARE_ACCESS_KEY={key}\n"))
        .with_context(|| format!("writing access-key file {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restricting permissions on {}", path.display()))?;
    }
    Ok(())
}

pub fn read_access_key_file(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading access-key file {}", path.display()))?;
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("RODDARE_ACCESS_KEY=") {
            return Ok(value.to_string());
        }
    }
    if !text.trim().is_empty() && !text.contains('=') {
        return Ok(text.trim().to_string());
    }
    bail!(
        "no RODDARE_ACCESS_KEY in access-key file {}",
        path.display()
    )
}

pub fn default_access_key_file() -> PathBuf {
    std::env::var_os("RODDARE_ACCESS_KEY_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/roddare/access-key"))
}

fn remove_access_key_file() {
    let key_file = default_access_key_file();
    match std::fs::remove_file(&key_file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            eprintln!(
                "roddare: warning: could not remove access-key file {}: {e}",
                key_file.display()
            );
        }
    }
    if let Some(parent) = key_file.parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_key_file_round_trips() {
        let dir = std::env::temp_dir().join(format!("roddare-service-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("access-key");
        write_access_key_file(&path, "secret-key").unwrap();
        assert_eq!(read_access_key_file(&path).unwrap(), "secret-key");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "RODDARE_ACCESS_KEY=secret-key\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
