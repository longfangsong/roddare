//! The launchd side: rendering `org.roddare.plist` and driving `launchctl`.
//! Used on macOS; the rendering is compiled everywhere so it can be tested on
//! any host.

use super::Unit;
#[cfg(target_os = "macos")]
use anyhow::Result;
#[cfg(target_os = "macos")]
use std::path::Path;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::Command;

/// The job's label, which is also its file name under `/Library/LaunchDaemons`.
const LABEL: &str = "org.roddare";

/// Render the launchd plist for this Machine.
pub fn render(unit: &Unit) -> String {
    let mut program = vec![unit.executable.to_string_lossy().to_string()];
    program.extend(unit.args.iter().cloned());

    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    out.push_str("<plist version=\"1.0\">\n<dict>\n");
    out.push_str(&format!("  <key>Label</key>\n  <string>{LABEL}</string>\n"));
    out.push_str("  <key>UserName</key>\n  <string>root</string>\n");
    out.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    for arg in &program {
        out.push_str(&format!("    <string>{}</string>\n", xml_escape(arg)));
    }
    out.push_str("  </array>\n");
    out.push_str("  <key>RunAtLoad</key>\n  <true/>\n");
    out.push_str("  <key>KeepAlive</key>\n  <true/>\n");
    // Match systemd's `RestartSec=2` instead of launchd's 10 second default.
    out.push_str("  <key>ThrottleInterval</key>\n  <integer>2</integer>\n");
    let log = xml_escape(&unit.log_file.to_string_lossy());
    out.push_str(&format!(
        "  <key>StandardOutPath</key>\n  <string>{log}</string>\n"
    ));
    out.push_str(&format!(
        "  <key>StandardErrorPath</key>\n  <string>{log}</string>\n"
    ));
    if !unit.environment.is_empty() {
        out.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
        for (key, value) in &unit.environment {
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

/// Write the plist and the access-key file, then enable the job for boot. The
/// job is not bootstrapped (started) here: the caller is usually the very
/// process that is already serving this role.
#[cfg(target_os = "macos")]
pub fn install(unit: &Unit, access_key: Option<(&Path, &str)>) -> Result<PathBuf> {
    if let Some((file, key)) = access_key {
        super::write_access_key_file(file, key)?;
    }
    super::create_log_dir(unit)?;
    let path = plist_path();
    super::write_service_file(&path, &render(unit))?;
    run_launchctl(&["enable", &format!("system/{LABEL}")]);
    println!("installed service unit {}", path.display());
    println!(
        "start it with `sudo launchctl bootstrap system {}`; logs go to {}",
        path.display(),
        unit.log_file.display()
    );
    Ok(path)
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> Result<()> {
    run_launchctl(&["bootout", &format!("system/{LABEL}")]);
    run_launchctl(&["disable", &format!("system/{LABEL}")]);
    super::remove_service_file(&plist_path())?;
    super::remove_access_key_file();
    Ok(())
}

#[cfg(target_os = "macos")]
fn plist_path() -> PathBuf {
    let dir = std::env::var_os("RODDARE_LAUNCHD_DIR")
        .or_else(|| std::env::var_os("RODDARE_UNIT_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/Library/LaunchDaemons"));
    dir.join(format!("{LABEL}.plist"))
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

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn plist_runs_at_load_and_writes_the_log_file() {
        let unit = Unit {
            description: "roddare Keeper for m2".into(),
            executable: PathBuf::from("/usr/local/bin/roddare"),
            args: vec![
                "--foreground".into(),
                "--access-key-file".into(),
                "/etc/roddare/access-key".into(),
                "join".into(),
                "--name".into(),
                "m2".into(),
            ],
            environment: BTreeMap::from([("RODDARE_STATE_DIR".into(), "/tmp/state".into())]),
            log_file: PathBuf::from("/tmp/state/roddare.log"),
        };
        let text = render(&unit);
        assert!(text.contains("<key>Label</key>\n  <string>org.roddare</string>"));
        assert!(text.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(text.contains("<key>KeepAlive</key>\n  <true/>"));
        assert!(text.contains("<key>ThrottleInterval</key>\n  <integer>2</integer>"));
        assert!(text.contains("<string>/usr/local/bin/roddare</string>"));
        assert!(text.contains("<string>--access-key-file</string>"));
        assert!(text.contains("<string>/etc/roddare/access-key</string>"));
        assert!(
            text.contains("<key>StandardOutPath</key>\n  <string>/tmp/state/roddare.log</string>")
        );
        assert!(
            text.contains(
                "<key>StandardErrorPath</key>\n  <string>/tmp/state/roddare.log</string>"
            )
        );
        assert!(text.contains("<key>RODDARE_STATE_DIR</key>\n    <string>/tmp/state</string>"));
    }
}
