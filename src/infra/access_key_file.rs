//! The Access key file on a Coordinator's Machine: where the Coordinator keeps
//! the key it created so a local command line can find it without being told.
//!
//! The file is private to its owner and uses the install script's
//! `RODDARE_ACCESS_KEY=...` format.

use super::private_file::write_private;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Where the install script keeps the key for the service.
const DEFAULT_PATH: &str = "/etc/roddare/access-key";

/// The standard local Access key file, overridable with `RODDARE_ACCESS_KEY_FILE`.
pub fn path() -> PathBuf {
    std::env::var_os("RODDARE_ACCESS_KEY_FILE")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_PATH))
}

/// Save the initial Access key where a local command line and the service read it.
pub fn save(key: &str) -> Result<()> {
    write_to(&path(), key)
}

/// Read the key from the standard local Access key file, if it holds one.
pub fn read() -> Option<String> {
    read_from(&path())
}

fn read_from(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    parse(&text)
}

fn write_to(path: &Path, key: &str) -> Result<()> {
    write_key(path, key).with_context(|| {
        format!(
            "writing Access key file {} (set RODDARE_ACCESS_KEY_FILE to write it elsewhere)",
            path.display()
        )
    })
}

fn write_key(path: &Path, key: &str) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating directory {}", parent.display()))?;
    }
    // The install script's service reads this file as a systemd EnvironmentFile.
    write_private(path, format!("RODDARE_ACCESS_KEY={key}\n").as_bytes())?;
    Ok(())
}

/// Parse `RODDARE_ACCESS_KEY=...`, ignoring blank lines and comments.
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
    fn a_key_file_holds_the_installs_environment_line() {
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
    fn saving_a_key_makes_a_private_file() {
        let dir = std::env::temp_dir().join(format!(
            "roddare-access-key-file-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("access-key");
        write_to(&path, "secret-key").unwrap();
        assert_eq!(read_from(&path).as_deref(), Some("secret-key"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
