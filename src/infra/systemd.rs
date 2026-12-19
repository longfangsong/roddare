//! Installing roddare as a boot service so the Coordinator and Keeper come back
//! after a reboot: systemd on Linux (`roddare.service`), launchd on macOS
//! (`org.roddare`). A Machine has exactly one roddare process, so both roles
//! use the same service.

use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub const UNIT_NAME: &str = "roddare.service";

/// The description of one generated systemd unit. Kept separate from the file
/// and `systemctl` calls so the rendering can be tested without touching the
/// host.
#[derive(Debug, Clone)]
pub struct Unit {
    pub description: String,
    pub executable: PathBuf,
    pub args: Vec<String>,
    /// Extra environment variables for the unit (for example a non-default
    /// `RODDARE_STATE_DIR` chosen when installing).
    pub environment: BTreeMap<String, String>,
    /// File sourced as `EnvironmentFile`; it holds `RODDARE_ACCESS_KEY=...` so
    /// the key never appears on the command line or in the unit file itself.
    pub access_key_file: Option<PathBuf>,
}

impl Unit {
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("[Unit]\n");
        out.push_str(&format!(
            "Description={}\n",
            escape_description(&self.description)
        ));
        out.push_str("After=network-online.target\n");
        out.push_str("Wants=network-online.target\n\n");

        out.push_str("[Service]\n");
        out.push_str("Type=simple\n");
        out.push_str("User=root\n");
        out.push_str("ExecStart=");
        out.push_str(&escape_value(&self.executable.to_string_lossy()));
        for arg in &self.args {
            out.push(' ');
            out.push_str(&escape_arg(arg));
        }
        out.push('\n');
        if let Some(file) = &self.access_key_file {
            out.push_str(&format!(
                "EnvironmentFile={}\n",
                escape_value(&file.to_string_lossy())
            ));
        }
        for (key, value) in &self.environment {
            out.push_str(&format!(
                "Environment={}\n",
                escape_arg(&format!("{key}={value}"))
            ));
        }
        out.push_str("Restart=always\n");
        out.push_str("RestartSec=2\n");
        out.push_str("StandardOutput=journal\n");
        out.push_str("StandardError=journal\n\n");

        out.push_str("[Install]\n");
        out.push_str("WantedBy=multi-user.target\n");
        out
    }
}

/// Write the service file and access-key file, then enable it with systemd or
/// launchd.
#[cfg(not(target_os = "macos"))]
pub fn install(unit: &Unit, access_key: Option<&str>) -> Result<PathBuf> {
    if let (Some(file), Some(key)) = (&unit.access_key_file, access_key) {
        write_access_key_file(file, key)?;
    }
    let path = unit_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating systemd unit directory {}", parent.display()))?;
    }
    std::fs::write(&path, unit.render())
        .with_context(|| format!("writing systemd unit {}", path.display()))?;
    run_systemctl(&["daemon-reload"]);
    run_systemctl(&["enable", UNIT_NAME]);
    Ok(path)
}

#[cfg(target_os = "macos")]
pub fn install(unit: &Unit, access_key: Option<&str>) -> Result<PathBuf> {
    if let (Some(file), Some(key)) = (&unit.access_key_file, access_key) {
        write_access_key_file(file, key)?;
    }
    let path = launchd_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating launchd directory {}", parent.display()))?;
    }
    let log_path = service_log_path(unit);
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating log directory {}", parent.display()))?;
    }
    std::fs::write(&path, unit.render_launchd(&log_path))
        .with_context(|| format!("writing launchd plist {}", path.display()))?;
    let path_text = path.to_string_lossy().into_owned();
    run_launchctl(&["bootstrap", "system", path_text.as_str()]);
    run_launchctl(&["enable", "system/org.roddare"]);
    Ok(path)
}

/// Stop/disabling is left to systemctl/launchctl; remove the service file and
/// the access-key file roddare wrote for it.
#[cfg(not(target_os = "macos"))]
pub fn uninstall() -> Result<()> {
    run_systemctl(&["disable", UNIT_NAME]);
    let path = unit_path();
    remove_service_file(&path)?;
    remove_access_key_file();
    run_systemctl(&["daemon-reload"]);
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> Result<()> {
    run_launchctl(&["bootout", "system/org.roddare"]);
    let path = launchd_path();
    remove_service_file(&path)?;
    remove_access_key_file();
    Ok(())
}

fn remove_service_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
    }
    Ok(())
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

#[cfg(not(target_os = "macos"))]
fn unit_path() -> PathBuf {
    let dir = std::env::var_os("RODDARE_SYSTEMD_DIR")
        .or_else(|| std::env::var_os("RODDARE_UNIT_DIR"))
        .or_else(|| std::env::var_os("RODDARE_SYSTEMD_UNIT_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/systemd/system"));
    dir.join(UNIT_NAME)
}

#[cfg(target_os = "macos")]
fn launchd_path() -> PathBuf {
    let dir = std::env::var_os("RODDARE_LAUNCHD_DIR")
        .or_else(|| std::env::var_os("RODDARE_UNIT_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/Library/LaunchDaemons"));
    dir.join("org.roddare.plist")
}

#[cfg(any(target_os = "macos", test))]
fn service_log_path(unit: &Unit) -> PathBuf {
    let dir = unit
        .environment
        .get("RODDARE_STATE_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("RODDARE_STATE_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/var/lib/roddare"));
    dir.join("roddare.log")
}

#[cfg(target_os = "macos")]
fn run_launchctl(args: &[&str]) {
    let program = std::env::var_os("RODDARE_LAUNCHCTL").unwrap_or_else(|| "launchctl".into());
    match Command::new(&program).args(args).output() {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let detail = String::from_utf8_lossy(&output.stderr);
            let detail = detail.trim();
            if detail.is_empty() {
                eprintln!(
                    "roddare: warning: launchctl {} exited with {}",
                    args.join(" "),
                    output.status
                );
            } else {
                eprintln!("roddare: warning: launchctl {}: {detail}", args.join(" "));
            }
        }
        Err(e) => eprintln!(
            "roddare: warning: could not run launchctl {}: {e}",
            args.join(" ")
        ),
    }
}

#[cfg(not(target_os = "macos"))]
fn run_systemctl(args: &[&str]) {
    let program = std::env::var_os("RODDARE_SYSTEMCTL").unwrap_or_else(|| "systemctl".into());
    match Command::new(&program).args(args).output() {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let detail = String::from_utf8_lossy(&output.stderr);
            let detail = detail.trim();
            if detail.is_empty() {
                eprintln!(
                    "roddare: warning: systemctl {} exited with {}",
                    args.join(" "),
                    output.status
                );
            } else {
                eprintln!("roddare: warning: systemctl {}: {detail}", args.join(" "));
            }
        }
        Err(e) => eprintln!(
            "roddare: warning: could not run systemctl {}: {e}",
            args.join(" ")
        ),
    }
}

impl Unit {
    #[cfg(any(target_os = "macos", test))]
    pub fn render_launchd(&self, log_path: &Path) -> String {
        let mut program = Vec::new();
        if let Some(file) = &self.access_key_file {
            program.push("/bin/sh".to_string());
            program.push("-c".to_string());
            program.push(format!(
                ". {}; exec \"$@\"",
                shell_quote(&file.to_string_lossy())
            ));
            program.push("sh".to_string());
        }
        program.push(self.executable.to_string_lossy().to_string());
        program.extend(self.args.iter().cloned());

        let mut out = String::new();
        out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        out.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
        out.push_str("<plist version=\"1.0\">\n<dict>\n");
        out.push_str("  <key>Label</key>\n  <string>org.roddare</string>\n");
        out.push_str("  <key>UserName</key>\n  <string>root</string>\n");
        out.push_str("  <key>ProgramArguments</key>\n  <array>\n");
        for arg in &program {
            out.push_str(&format!("    <string>{}</string>\n", xml_escape(arg)));
        }
        out.push_str("  </array>\n");
        out.push_str("  <key>RunAtLoad</key>\n  <true/>\n");
        out.push_str("  <key>KeepAlive</key>\n  <true/>\n");
        out.push_str(&format!(
            "  <key>StandardOutPath</key>\n  <string>{}</string>\n",
            xml_escape(&log_path.to_string_lossy())
        ));
        out.push_str(&format!(
            "  <key>StandardErrorPath</key>\n  <string>{}</string>\n",
            xml_escape(&log_path.to_string_lossy())
        ));
        if !self.environment.is_empty() {
            out.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
            for (key, value) in &self.environment {
                out.push_str(&format!(
                    "    <key>{}</key>\n    <string>{}</string>\n",
                    xml_escape(key),
                    xml_escape(value)
                ));
            }
            out.push_str("  </dict>\n");
        }
        out.push_str("</dict>\n</plist>\n");
        out
    }
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(any(target_os = "macos", test))]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Escape one ExecStart argument according to systemd's command-line rules.
fn escape_arg(arg: &str) -> String {
    let needs_quote = arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$' | '%' | ';' | '#'));
    let mut out = String::new();
    if needs_quote {
        out.push('"');
    }
    for c in arg.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("$$"),
            '%' => out.push_str("%%"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    if needs_quote {
        out.push('"');
    }
    out
}

/// Escape a description; unlike ExecStart arguments, spaces in a unit value
/// do not need quoting.
fn escape_description(value: &str) -> String {
    value.replace('%', "%%").replace('\n', "\\n")
}

/// Escape a single unit-file value (not an ExecStart command line).
fn escape_value(value: &str) -> String {
    let needs_quote = value
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ';' | '#'));
    let mut out = String::new();
    if needs_quote {
        out.push('"');
    }
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    if needs_quote {
        out.push('"');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_renders_restart_journal_and_environment_file() {
        let unit = Unit {
            description: "roddare Keeper for m2".into(),
            executable: PathBuf::from("/usr/local/bin/roddare"),
            args: vec![
                "--coordinator".into(),
                "http://10.0.0.1:7777".into(),
                "join".into(),
                "--name".into(),
                "m2".into(),
                "--label".into(),
                "gpu=two cards".into(),
            ],
            environment: BTreeMap::from([("RODDARE_STATE_DIR".into(), "/var/lib/roddare".into())]),
            access_key_file: Some(PathBuf::from("/etc/roddare/access-key")),
        };
        let text = unit.render();
        assert!(text.contains("Description=roddare Keeper for m2\n"));
        assert!(text.contains("Restart=always\n"));
        assert!(text.contains("StandardOutput=journal\n"));
        assert!(text.contains("StandardError=journal\n"));
        assert!(text.contains("EnvironmentFile=/etc/roddare/access-key\n"));
        assert!(text.contains("Environment=RODDARE_STATE_DIR=/var/lib/roddare\n"));
        assert!(text.contains(
            "ExecStart=/usr/local/bin/roddare --coordinator http://10.0.0.1:7777 join --name m2 --label \"gpu=two cards\"\n"
        ));
    }

    #[test]
    fn execstart_escapes_specifiers_and_quotes() {
        assert_eq!(escape_arg("plain"), "plain");
        assert_eq!(escape_arg("a b"), "\"a b\"");
        assert_eq!(escape_arg("100%"), "\"100%%\"");
        assert_eq!(escape_arg("a$b"), "\"a$$b\"");
        assert_eq!(escape_arg("a\"b"), "\"a\\\"b\"");
    }

    #[test]
    fn launchd_plist_runs_foreground_and_sources_the_key() {
        let unit = Unit {
            description: "roddare Keeper for m2".into(),
            executable: PathBuf::from("/usr/local/bin/roddare"),
            args: vec![
                "--foreground".into(),
                "join".into(),
                "--name".into(),
                "m2".into(),
            ],
            environment: BTreeMap::from([("RODDARE_STATE_DIR".into(), "/tmp/state".into())]),
            access_key_file: Some(PathBuf::from("/etc/roddare/access-key")),
        };
        let log_path = service_log_path(&unit);
        assert_eq!(log_path, Path::new("/tmp/state/roddare.log"));
        let text = unit.render_launchd(&log_path);
        assert!(text.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(text.contains("<key>KeepAlive</key>\n  <true/>"));
        assert!(text.contains(
            "<string>. &apos;/etc/roddare/access-key&apos;; exec &quot;$@&quot;</string>"
        ));
        assert!(text.contains("<string>--foreground</string>"));
        assert!(
            text.contains("<key>StandardOutPath</key>\n  <string>/tmp/state/roddare.log</string>")
        );
        assert!(text.contains("<key>RODDARE_STATE_DIR</key>\n    <string>/tmp/state</string>"));
    }

    #[test]
    fn access_key_file_round_trips() {
        let dir = std::env::temp_dir().join(format!("roddare-systemd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("access-key");
        write_access_key_file(&path, "secret-key").unwrap();
        assert_eq!(read_access_key_file(&path).unwrap(), "secret-key");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "RODDARE_ACCESS_KEY=secret-key\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
