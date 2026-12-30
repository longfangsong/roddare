//! The Access key file on a Coordinator's Machine: where the Coordinator keeps
//! the key it created so a local command line can find it without being told.
//!
//! The file is private to its owner. It accepts the install script's
//! `RODDARE_ACCESS_KEY=...` format as well as the key alone.

use super::private_file::write_private;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// The file name next to the Desired state file.
const FILE_NAME: &str = "access-key";
/// Where the install script keeps the key for the service.
const INSTALL_PATH: &str = "/etc/roddare/access-key";
/// The default state directory on a Machine.
const DEFAULT_STATE_DIR: &str = "/var/lib/roddare";

/// Where a Coordinator whose Desired state is at `state_path` keeps its initial
/// Access key.
pub fn path_beside(state_path: &Path) -> PathBuf {
    state_path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(FILE_NAME)
}

/// Save the initial Access key where a local command line can find it. The file
/// beside the Desired state is required; the well-known locations are best
/// effort so an unprivileged test or unusual layout still works.
pub fn save_initial(state_path: &Path, key: &str) -> Result<()> {
    let primary = path_beside(state_path);
    write_key(&primary, key)?;

    let mut other = Vec::new();
    if let Some(dir) = std::env::var_os("RODDARE_STATE_DIR").filter(|dir| !dir.is_empty()) {
        other.push(PathBuf::from(dir).join(FILE_NAME));
    }
    other.push(PathBuf::from(DEFAULT_STATE_DIR).join(FILE_NAME));
    other.push(PathBuf::from(INSTALL_PATH));

    for path in other {
        if path == primary {
            continue;
        }
        // The install script's service reads `/etc/roddare/access-key` as a
        // systemd EnvironmentFile; keep that file in the same format.
        let content = if path == Path::new(INSTALL_PATH) {
            format!("RODDARE_ACCESS_KEY={key}\n")
        } else {
            format!("{key}\n")
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = write_private(&path, content.as_bytes());
    }
    Ok(())
}

fn write_key(path: &Path, key: &str) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    write_private(path, format!("{key}\n").as_bytes())
        .with_context(|| format!("writing Access key file {}", path.display()))
}

/// Where a command line on a Coordinator's Machine looks for the key, in order.
pub fn local_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = std::env::var_os("RODDARE_STATE_DIR").filter(|dir| !dir.is_empty()) {
        paths.push(PathBuf::from(dir).join(FILE_NAME));
    }
    if let Ok(cwd) = std::env::current_dir() {
        paths.push(cwd.join(FILE_NAME));
    }
    paths.push(PathBuf::from(INSTALL_PATH));
    paths.push(PathBuf::from(DEFAULT_STATE_DIR).join(FILE_NAME));
    paths
}

/// Read a key from a file, if it exists and holds one.
pub fn read(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    parse(&text)
}

/// Parse either `RODDARE_ACCESS_KEY=...` or a bare key, ignoring blank lines.
pub fn parse(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let value = line
            .strip_prefix("RODDARE_ACCESS_KEY=")
            .or_else(|| line.strip_prefix("export RODDARE_ACCESS_KEY="))
            .unwrap_or(line)
            .trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value)
            .trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn a_key_file_holds_either_a_bare_key_or_the_installs_environment_line() {
        assert_eq!(parse("abc123\n").as_deref(), Some("abc123"));
        assert_eq!(
            parse("RODDARE_ACCESS_KEY=abc123\n").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            parse("RODDARE_ACCESS_KEY=\"abc123\"\n").as_deref(),
            Some("abc123")
        );
        assert_eq!(parse("\n# comment\n"), None);
    }

    #[test]
    fn saving_a_key_makes_a_private_file_beside_the_state() {
        let dir = std::env::temp_dir().join(format!(
            "roddare-access-key-file-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("desired-state.json");
        let path = path_beside(&state);
        write_key(&path, "secret-key").unwrap();
        assert_eq!(read(&path).as_deref(), Some("secret-key"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
