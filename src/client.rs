//! The command line's side of the HTTP/JSON API: thin presentation over the
//! public `roddare-sdk` client.

use anyhow::{Context, Result};
use roddare_sdk::{
    AccessKeyView, Client, DeclarationDiff, Error, ExecStreamKind, MachineView, SecretView,
    ServiceSpec, ServiceStateView, ServiceView, VolumeView,
};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

/// `service run` on an existing name updates that Service. The create endpoint
/// rejects duplicates (story 19), so the client checks first.
pub async fn upsert_service(client: &Client, spec: &ServiceSpec) -> Result<()> {
    match client.service_get(&spec.name).await {
        Ok(_) => {
            client.service_update(&spec.name, spec).await?;
            println!("service '{}' updated", spec.name);
        }
        Err(Error::Api { status: 404, .. }) => {
            client.service_create(spec).await?;
            println!("service '{}' submitted", spec.name);
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub async fn remove_service(client: &Client, name: &str) -> Result<()> {
    client.service_delete(name).await?;
    println!("service '{name}' removed");
    Ok(())
}

/// `service exec`: run a one-shot command in the Service's Instance, pass its
/// output through, and exit with the command's own status.
pub async fn exec_service(client: &Client, name: &str, command: &[String]) -> Result<()> {
    let result = client.service_exec(name, command).await?;
    print!("{}", result.stdout);
    eprint!("{}", result.stderr);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    if result.exit_code != 0 {
        std::process::exit(result.exit_code);
    }
    Ok(())
}

/// `service exec -i` / `-t`: use the streaming exec path so stdin is forwarded
/// and output appears as the command produces it.
pub async fn exec_service_stream(
    client: &Client,
    name: &str,
    command: &[String],
    interactive: bool,
    tty: bool,
) -> Result<()> {
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    if interactive {
        let tx = stdin_tx.clone();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut stdin = std::io::stdin();
            let mut buf = [0u8; 8192];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    drop(stdin_tx);
    let raw = if tty && interactive {
        RawMode::enable()
    } else {
        None
    };
    let exit_code = client
        .service_exec_stream(name, command, tty, stdin_rx, |kind, data| match kind {
            ExecStreamKind::Stdout => {
                let _ = std::io::stdout().write_all(&data);
                let _ = std::io::stdout().flush();
            }
            ExecStreamKind::Stderr => {
                let _ = std::io::stderr().write_all(&data);
                let _ = std::io::stderr().flush();
            }
        })
        .await?;
    drop(raw);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

#[cfg(unix)]
struct RawMode {
    original: libc::termios,
}

#[cfg(unix)]
impl RawMode {
    fn enable() -> Option<Self> {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            return None;
        }
        unsafe {
            let mut termios: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut termios) != 0 {
                return None;
            }
            let original = termios;
            libc::cfmakeraw(&mut termios);
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &termios) != 0 {
                return None;
            }
            Some(RawMode { original })
        }
    }
}

#[cfg(unix)]
impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}

#[cfg(not(unix))]
struct RawMode;

#[cfg(not(unix))]
impl RawMode {
    fn enable() -> Option<Self> {
        None
    }
}

/// `service show`: everything one Service declares and how it is doing — the
/// same data as its entry in `service ls --json`, readable by default. A
/// missing Service fails with the API's message (404).
pub async fn show_service(client: &Client, name: &str, json: bool) -> Result<()> {
    let view: ServiceView = client.service_get(name).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&view)?);
        return Ok(());
    }
    let joined = |items: Vec<String>| {
        if items.is_empty() {
            "-".to_string()
        } else {
            items.join(",")
        }
    };
    let rows = [
        ("NAME", view.name.clone()),
        ("IMAGE", view.image.clone()),
        (
            "COMMAND",
            match &view.command {
                Some(command) => command.join(" "),
                None => "-".to_string(),
            },
        ),
        (
            "ENV",
            joined(
                view.env
                    .iter()
                    .map(|(k, v)| format!("{k}={}", v.label()))
                    .collect(),
            ),
        ),
        ("USER", view.user.clone().unwrap_or_else(|| "-".into())),
        ("ON", view.on.clone().unwrap_or_else(|| "-".into())),
        (
            "CONSTRAINTS",
            joined(
                view.constraints
                    .iter()
                    .map(|c| format!("{}={}", c.key, c.value))
                    .collect(),
            ),
        ),
        (
            "PORTS",
            joined(view.ports.iter().map(|p| p.label()).collect()),
        ),
        (
            "MOUNTS",
            joined(view.mounts.iter().map(|m| m.label()).collect()),
        ),
        (
            "FILES",
            joined(view.files.iter().map(|f| f.label()).collect()),
        ),
        ("DEVICES", joined(view.devices.clone())),
        ("CAP_ADD", joined(view.cap_add.clone())),
        (
            "SHM_SIZE",
            view.shm_size.clone().unwrap_or_else(|| "64m".into()),
        ),
        (
            "ULIMITS",
            joined(
                view.ulimits
                    .iter()
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect(),
            ),
        ),
        (
            "MACHINE",
            view.machine.clone().unwrap_or_else(|| "-".into()),
        ),
        ("STATE", state_text(&view.state)),
        ("RESTARTS", view.restarts.to_string()),
        ("RESTART REASON", restart_reason_text(&view)),
    ];
    let width = rows.iter().map(|(key, _)| key.len()).max().unwrap_or(0);
    for (key, value) in &rows {
        println!("{key:<width$}  {value}", width = width);
    }
    Ok(())
}

/// `service logs`: print a Service's captured stdout/stderr, optionally from
/// the previous Instance and optionally following new output.
pub async fn show_logs(
    client: &Client,
    name: &str,
    previous: bool,
    tail: Option<usize>,
    follow: bool,
) -> Result<()> {
    let mut last = client.service_logs(name, previous, tail).await?;
    print!("{last}");
    let _ = std::io::stdout().flush();
    if !follow {
        return Ok(());
    }
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let current = client.service_logs(name, previous, tail).await?;
        if current == last {
            continue;
        }
        if current.starts_with(&last) {
            print!("{}", &current[last.len()..]);
        } else {
            print!("{current}");
        }
        let _ = std::io::stdout().flush();
        last = current;
    }
}

pub async fn list_services(client: &Client, json: bool) -> Result<()> {
    let views: Vec<ServiceView> = client.service_list().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&views)?);
        return Ok(());
    }
    let header = ["NAME", "IMAGE", "PORTS", "MACHINE", "STATE", "RESTARTS"];
    let rows: Vec<Vec<String>> = views
        .iter()
        .map(|v| {
            vec![
                v.name.clone(),
                v.image.clone(),
                if v.ports.is_empty() {
                    "-".into()
                } else {
                    v.ports
                        .iter()
                        .map(|p| p.label())
                        .collect::<Vec<_>>()
                        .join(",")
                },
                v.machine.clone().unwrap_or_else(|| "-".into()),
                state_text(&v.state),
                v.restarts.to_string(),
            ]
        })
        .collect();
    print_table(&header, &rows);
    Ok(())
}

pub async fn create_volume(client: &Client, name: &str, machine: &str) -> Result<()> {
    client.volume_create(name, machine).await?;
    println!("volume '{name}' declared on {machine}");
    Ok(())
}

pub async fn remove_volume(client: &Client, name: &str) -> Result<()> {
    client.volume_delete(name).await?;
    println!("volume '{name}' is being deleted with its data");
    Ok(())
}

pub async fn list_volumes(client: &Client, json: bool) -> Result<()> {
    let views: Vec<VolumeView> = client.volume_list().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&views)?);
        return Ok(());
    }
    let header = ["NAME", "MACHINE", "STATE", "USERS"];
    let rows: Vec<Vec<String>> = views
        .iter()
        .map(|v| {
            vec![
                v.name.clone(),
                v.machine.clone(),
                v.state.as_str().into(),
                if v.users.is_empty() {
                    "-".into()
                } else {
                    v.users.join(",")
                },
            ]
        })
        .collect();
    print_table(&header, &rows);
    Ok(())
}

pub async fn list_machines(client: &Client, json: bool) -> Result<()> {
    let views: Vec<MachineView> = client.machine_list().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&views)?);
        return Ok(());
    }
    let header = ["NAME", "IPV4", "IPV6", "LABELS", "LAST HEARTBEAT"];
    let rows: Vec<Vec<String>> = views
        .iter()
        .map(|m| {
            let labels = m
                .labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",");
            let heartbeat = if m.stale {
                "stale".to_string()
            } else {
                match m.heartbeat_age_secs {
                    Some(age) => format!("{age}s ago"),
                    None => "-".into(),
                }
            };
            // The LAN addresses are what an operator points clients at (a
            // Machine port lives there), so show them instead of the internal
            // subnet.
            let ipv4 = m.lan_ipv4.clone().unwrap_or_else(|| "-".to_string());
            let ipv6 = m.lan_ipv6.clone().unwrap_or_else(|| "-".to_string());
            vec![m.name.clone(), ipv4, ipv6, labels, heartbeat]
        })
        .collect();
    print_table(&header, &rows);
    Ok(())
}

pub async fn label_machine(
    client: &Client,
    machine: &str,
    add: BTreeMap<String, String>,
    remove: Vec<String>,
) -> Result<()> {
    client.machine_label(machine, add, remove).await?;
    println!("labels updated on '{machine}'");
    Ok(())
}

pub async fn create_key(client: &Client, name: &str) -> Result<()> {
    let created = client.key_create(name).await?;
    println!("Access key '{}': {}", created.name, created.key);
    Ok(())
}

pub async fn set_secret(client: &Client, name: &str, value: &str) -> Result<()> {
    match client.secret_get(name).await {
        Ok(_) => {
            client.secret_update(name, value).await?;
            println!("secret '{name}' updated");
        }
        Err(Error::Api { status: 404, .. }) => {
            client.secret_create(name, value).await?;
            println!("secret '{name}' created");
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

pub async fn create_secret(client: &Client, name: &str, value: &str) -> Result<()> {
    client.secret_create(name, value).await?;
    println!("secret '{name}' created");
    Ok(())
}

pub async fn update_secret(client: &Client, name: &str, value: &str) -> Result<()> {
    client.secret_update(name, value).await?;
    println!("secret '{name}' updated");
    Ok(())
}

pub async fn remove_secret(client: &Client, name: &str) -> Result<()> {
    client.secret_delete(name).await?;
    println!("secret '{name}' removed");
    Ok(())
}

pub async fn list_secrets(client: &Client, json: bool) -> Result<()> {
    let views: Vec<SecretView> = client.secret_list().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&views)?);
        return Ok(());
    }
    let header = ["NAME", "USERS"];
    let rows: Vec<Vec<String>> = views
        .iter()
        .map(|v| {
            vec![
                v.name.clone(),
                if v.users.is_empty() {
                    "-".into()
                } else {
                    v.users.join(",")
                },
            ]
        })
        .collect();
    print_table(&header, &rows);
    Ok(())
}

pub async fn show_secret(client: &Client, name: &str, json: bool) -> Result<()> {
    let view: SecretView = client.secret_get(name).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&view)?);
        return Ok(());
    }
    let users = if view.users.is_empty() {
        "-".to_string()
    } else {
        view.users.join(",")
    };
    let rows = [("NAME", view.name), ("USERS", users)];
    let width = rows.iter().map(|(key, _)| key.len()).max().unwrap_or(0);
    for (key, value) in &rows {
        println!("{key:<width$}  {value}", width = width);
    }
    Ok(())
}

pub async fn list_keys(client: &Client, json: bool) -> Result<()> {
    let views: Vec<AccessKeyView> = client.key_list().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&views)?);
        return Ok(());
    }
    let header = ["NAME"];
    let rows: Vec<Vec<String>> = views.iter().map(|v| vec![v.name.clone()]).collect();
    print_table(&header, &rows);
    Ok(())
}

pub async fn revoke_key(client: &Client, name: &str) -> Result<()> {
    client.key_revoke(name).await?;
    println!("Access key '{name}' revoked");
    Ok(())
}

/// `apply -f`: submit a declaration file, or with `dry_run` say what would
/// change.
pub async fn apply_declarations(
    client: &Client,
    file: &Path,
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let body = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let diff = client.apply_declarations(&body, dry_run).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&diff)?);
        return Ok(());
    }
    if dry_run {
        println!("dry run of {}", file.display());
    }
    print_declaration_diff(&diff);
    Ok(())
}

fn print_declaration_diff(diff: &DeclarationDiff) {
    let mut printed = false;
    for (label, names) in [("add", &diff.add), ("change", &diff.change)] {
        if !names.is_empty() {
            println!("  {label}: {}", names.join(", "));
            printed = true;
        }
    }
    if !printed {
        println!("  no changes");
    }
}

/// `delete -f`: remove everything a declaration file names.
pub async fn delete_declarations(client: &Client, file: &Path) -> Result<()> {
    let body = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    client.delete_declarations(&body).await?;
    println!("removed what {} names", file.display());
    Ok(())
}

/// `export`: the whole Desired state as a declaration file.
pub async fn export_desired_state(client: &Client, output: Option<&Path>) -> Result<()> {
    let file = client.desired_state().await?;
    match output {
        Some(path) => {
            std::fs::write(path, &file).with_context(|| format!("writing {}", path.display()))?;
            println!("exported to {}", path.display());
        }
        None => print!("{file}"),
    }
    Ok(())
}

fn restart_reason_text(view: &ServiceView) -> String {
    if let Some(reason) = &view.last_exit_reason {
        return reason.clone();
    }
    let restarting = matches!(view.state, ServiceStateView::Restarting { .. });
    if view.restarts == 0 && !restarting {
        return "-".to_string();
    }
    "process exited".to_string()
}

fn state_text(s: &ServiceStateView) -> String {
    match s {
        ServiceStateView::Waiting { reason } => format!("waiting: {reason}"),
        ServiceStateView::Unknown => "unknown (its Machine is stale)".to_string(),
        ServiceStateView::Other => {
            "unknown (the Coordinator is newer than this command)".to_string()
        }
        ServiceStateView::Starting => "starting".to_string(),
        ServiceStateView::Pulling => "pulling".to_string(),
        ServiceStateView::Running => "running".to_string(),
        ServiceStateView::Restarting { last_exit_reason } => match last_exit_reason {
            Some(reason) => format!("restarting ({reason})"),
            None => "restarting".to_string(),
        },
    }
}

fn print_table(header: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }
    let fmt = |cells: &[String]| -> String {
        cells
            .iter()
            .zip(&widths)
            .map(|(cell, w)| format!("{cell:<w$}"))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    let header_cells: Vec<String> = header.iter().map(|h| h.to_string()).collect();
    println!("{}", fmt(&header_cells));
    for row in rows {
        println!("{}", fmt(row));
    }
}
