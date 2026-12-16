//! The command line's side of the HTTP/JSON API. The CLI is only a client:
//! everything it does is available programmatically from day one.

use crate::application::coordinator::{
    ErrorResponse, LabelsRequest, MachineView, ServiceStateView, ServiceView, VolumeRequest,
    VolumeView,
};
use crate::domain::ServiceSpec;
use anyhow::{Context, Result, bail};
use reqwest::Method;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;

// ServiceView and MachineView are response-only types (Serialize on the server),
// so the client deserializes them through serde_json::Value and converts manually.
// For the PoC, we just deserialize directly since the shapes match.

pub struct Client {
    http: reqwest::Client,
    coordinator: String,
}

impl Client {
    pub fn new(coordinator: &str) -> Self {
        let url = if coordinator.contains("://") {
            coordinator.to_string()
        } else {
            format!("http://{coordinator}")
        };
        Client {
            http: reqwest::Client::new(),
            coordinator: url.trim_end_matches('/').to_string(),
        }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<reqwest::Response> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.coordinator));
        if let Some(b) = body {
            req = req.json(b);
        }
        req.send()
            .await
            .with_context(|| format!("cannot reach the Coordinator at {}", self.coordinator))
    }

    /// Turn an API error response into a readable message.
    async fn check(resp: reqwest::Response) -> Result<reqwest::Response> {
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status();
        let message = resp
            .json::<ErrorResponse>()
            .await
            .map(|e| e.error)
            .unwrap_or_else(|_| format!("HTTP {status}"));
        bail!("{message}")
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = Client::check(self.request(Method::GET, path, None).await?).await?;
        Ok(resp.json().await?)
    }
}

/// `service run` on an existing name updates that Service. The create endpoint
/// rejects duplicates (story 19), so the client checks first.
pub async fn service_run(coordinator: &str, spec: &ServiceSpec) -> Result<()> {
    let client = Client::new(coordinator);
    let path = format!("/api/v1/services/{}", spec.name);
    let body = serde_json::to_value(spec)?;

    // A transport error here propagates; only a 404 means "does not exist".
    let exists = client
        .request(Method::GET, &path, None)
        .await?
        .status()
        .is_success();
    if exists {
        Client::check(client.request(Method::PUT, &path, Some(&body)).await?).await?;
        println!("service '{}' updated", spec.name);
    } else {
        Client::check(
            client
                .request(Method::POST, "/api/v1/services", Some(&body))
                .await?,
        )
        .await?;
        println!("service '{}' submitted", spec.name);
    }
    Ok(())
}

pub async fn service_rm(coordinator: &str, name: &str) -> Result<()> {
    let client = Client::new(coordinator);
    Client::check(
        client
            .request(Method::DELETE, &format!("/api/v1/services/{name}"), None)
            .await?,
    )
    .await?;
    println!("service '{name}' removed");
    Ok(())
}

/// `service show`: everything one Service declares and how it is doing — the
/// same data as its entry in `service ls --json`, readable by default. A
/// missing Service fails with the API's message (404).
pub async fn service_show(coordinator: &str, name: &str, json: bool) -> Result<()> {
    let view: ServiceView = Client::new(coordinator)
        .get_json(&format!("/api/v1/services/{name}"))
        .await?;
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
            joined(view.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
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
            "MACHINE",
            view.machine.clone().unwrap_or_else(|| "-".into()),
        ),
        ("STATE", state_text(&view.state)),
        ("RESTARTS", view.restarts.to_string()),
    ];
    let width = rows.iter().map(|(key, _)| key.len()).max().unwrap_or(0);
    for (key, value) in &rows {
        println!("{key:<width$}  {value}", width = width);
    }
    Ok(())
}

pub async fn service_ls(coordinator: &str, json: bool) -> Result<()> {
    let views: Vec<ServiceView> = Client::new(coordinator)
        .get_json("/api/v1/services")
        .await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&views)?);
        return Ok(());
    }
    // ServiceView is Serialize-only on the server; deserialize via Value.
    let header = [
        "NAME", "IMAGE", "PORTS", "VOLUMES", "MACHINE", "STATE", "RESTARTS",
    ];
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
                if v.mounts.is_empty() {
                    "-".into()
                } else {
                    v.mounts
                        .iter()
                        .map(|m| m.label())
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

pub async fn volume_create(coordinator: &str, name: &str, machine: &str) -> Result<()> {
    let client = Client::new(coordinator);
    let body = serde_json::to_value(VolumeRequest {
        name: name.to_string(),
        machine: machine.to_string(),
    })?;
    Client::check(
        client
            .request(Method::POST, "/api/v1/volumes", Some(&body))
            .await?,
    )
    .await?;
    println!("volume '{name}' declared on {machine}");
    Ok(())
}

pub async fn volume_rm(coordinator: &str, name: &str) -> Result<()> {
    let client = Client::new(coordinator);
    Client::check(
        client
            .request(Method::DELETE, &format!("/api/v1/volumes/{name}"), None)
            .await?,
    )
    .await?;
    println!("volume '{name}' removed");
    Ok(())
}

pub async fn volume_ls(coordinator: &str, json: bool) -> Result<()> {
    let views: Vec<VolumeView> = Client::new(coordinator).get_json("/api/v1/volumes").await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&views)?);
        return Ok(());
    }
    let header = ["NAME", "MACHINE", "USERS"];
    let rows: Vec<Vec<String>> = views
        .iter()
        .map(|v| {
            vec![
                v.name.clone(),
                v.machine.clone(),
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

pub async fn machine_ls(coordinator: &str, json: bool) -> Result<()> {
    let views: Vec<MachineView> = Client::new(coordinator)
        .get_json("/api/v1/machines")
        .await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&views)?);
        return Ok(());
    }
    // MachineView is Serialize-only on the server; deserialize via Value.
    let header = ["NAME", "SUBNET", "LABELS", "LAST HEARTBEAT", "SERVICES"];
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
            let services = if m.services.is_empty() {
                "-".to_string()
            } else {
                m.services.join(",")
            };
            // The subnet is what an operator needs when debugging why two Machines
            // cannot reach each other: it says which slice of the cluster space this
            // one owns (ADR 0006).
            let subnet = match m.subnet_index {
                Some(i) => format!("10.{i}.0.0/24"),
                None => "-".to_string(),
            };
            vec![m.name.clone(), subnet, labels, heartbeat, services]
        })
        .collect();
    print_table(&header, &rows);
    Ok(())
}

pub async fn machine_label(
    coordinator: &str,
    machine: &str,
    add: BTreeMap<String, String>,
    remove: Vec<String>,
) -> Result<()> {
    let client = Client::new(coordinator);
    let body = serde_json::to_value(&LabelsRequest { add, remove })?;
    Client::check(
        client
            .request(
                Method::POST,
                &format!("/api/v1/machines/{machine}/labels"),
                Some(&body),
            )
            .await?,
    )
    .await?;
    println!("labels updated on '{machine}'");
    Ok(())
}

fn state_text(s: &ServiceStateView) -> String {
    match s {
        ServiceStateView::Waiting { reason } => format!("waiting: {reason}"),
        ServiceStateView::Starting => "starting".to_string(),
        ServiceStateView::Pulling => "pulling".to_string(),
        ServiceStateView::Running => "running".to_string(),
        ServiceStateView::Restarting { last_exit_code } => match last_exit_code {
            Some(code) => format!("restarting (last exit {code})"),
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
