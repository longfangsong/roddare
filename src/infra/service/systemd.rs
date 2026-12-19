//! The systemd side: rendering `roddare.service` and driving `systemctl`. Used
//! on Linux; the rendering is compiled everywhere so it can be tested on any
//! host.

use super::Unit;
#[cfg(not(target_os = "macos"))]
use anyhow::Result;
#[cfg(not(target_os = "macos"))]
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "macos"))]
use std::process::Command;

/// The unit's file name under `/etc/systemd/system`.
pub const UNIT_NAME: &str = "roddare.service";

/// Render the systemd unit for this Machine.
pub fn render(unit: &Unit) -> String {
    let mut out = String::new();
    out.push_str("[Unit]\n");
    out.push_str(&format!(
        "Description={}\n",
        escape_description(&unit.description)
    ));
    out.push_str("After=network-online.target\n");
    out.push_str("Wants=network-online.target\n\n");

    out.push_str("[Service]\n");
    out.push_str("Type=simple\n");
    out.push_str("User=root\n");
    out.push_str("ExecStart=");
    out.push_str(&escape_value(&unit.executable.to_string_lossy()));
    for arg in &unit.args {
        out.push(' ');
        out.push_str(&escape_arg(arg));
    }
    out.push('\n');
    for (key, value) in &unit.environment {
        out.push_str(&format!(
            "Environment={}\n",
            escape_arg(&format!("{key}={value}"))
        ));
    }
    out.push_str("Restart=always\n");
    out.push_str("RestartSec=2\n");
    let log = escape_value(&unit.log_file.to_string_lossy());
    out.push_str(&format!("StandardOutput=append:{log}\n"));
    out.push_str(&format!("StandardError=append:{log}\n\n"));

    out.push_str("[Install]\n");
    out.push_str("WantedBy=multi-user.target\n");
    out
}

/// Write the unit and the access-key file, then enable the unit for boot. The
/// service is not started: the caller is usually the very process that is
/// already serving this role.
#[cfg(not(target_os = "macos"))]
pub fn install(unit: &Unit, access_key: Option<(&Path, &str)>) -> Result<PathBuf> {
    if let Some((file, key)) = access_key {
        super::write_access_key_file(file, key)?;
    }
    super::create_log_dir(unit)?;
    let path = unit_path();
    super::write_service_file(&path, &render(unit))?;
    run_systemctl(&["daemon-reload"]);
    run_systemctl(&["enable", UNIT_NAME]);
    println!("installed service unit {}", path.display());
    println!(
        "start it with `systemctl start {UNIT_NAME}`; logs go to {}",
        unit.log_file.display()
    );
    Ok(path)
}

#[cfg(not(target_os = "macos"))]
pub fn uninstall() -> Result<()> {
    run_systemctl(&["disable", "--now", UNIT_NAME]);
    super::remove_service_file(&unit_path())?;
    super::remove_access_key_file();
    run_systemctl(&["daemon-reload"]);
    Ok(())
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
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn keeper_unit() -> Unit {
        Unit {
            description: "roddare Keeper for m2".into(),
            executable: PathBuf::from("/usr/local/bin/roddare"),
            args: vec![
                "--access-key-file".into(),
                "/etc/roddare/access-key".into(),
                "--coordinator".into(),
                "http://10.0.0.1:7777".into(),
                "join".into(),
                "--name".into(),
                "m2".into(),
                "--label".into(),
                "gpu=two cards".into(),
            ],
            environment: BTreeMap::from([("RODDARE_STATE_DIR".into(), "/var/lib/roddare".into())]),
            log_file: PathBuf::from("/var/lib/roddare/roddare.log"),
        }
    }

    #[test]
    fn unit_renders_restart_log_file_and_environment() {
        let text = render(&keeper_unit());
        assert!(text.contains("Description=roddare Keeper for m2\n"));
        assert!(text.contains("Restart=always\n"));
        assert!(text.contains("RestartSec=2\n"));
        assert!(text.contains("StandardOutput=append:/var/lib/roddare/roddare.log\n"));
        assert!(text.contains("StandardError=append:/var/lib/roddare/roddare.log\n"));
        assert!(text.contains("Environment=RODDARE_STATE_DIR=/var/lib/roddare\n"));
        assert!(text.contains("WantedBy=multi-user.target\n"));
        assert!(text.contains(
            "ExecStart=/usr/local/bin/roddare --access-key-file /etc/roddare/access-key --coordinator http://10.0.0.1:7777 join --name m2 --label \"gpu=two cards\"\n"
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
}
