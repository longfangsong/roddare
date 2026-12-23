//! The application layer: the Coordinator role's application service. It
//! owns the two states (Desired, persisted; observed, in memory),
//! orchestrates the domain operations over them, and serves them over
//! HTTP/JSON.
//!
//! The **Coordinator** of `CONTEXT.md` is a domain concept: the Desired state
//! plus the rules over it, which live in `domain.rs`. This struct is its
//! runtime host — an application service in the DDD sense: a thin layer that
//! manages concurrency and persistence around those domain objects and
//! contains no business rules of its own.
//!
//! Every method follows the same shape: take the locks, call a domain
//! operation on [`DesiredState`] or [`ObservedState`], persist if the Desired
//! state changed, project the result into a view. All cluster rules live in
//! `domain.rs`; nothing here decides anything.
//!
//! The command line is only a client of this API, so everything it does is
//! available programmatically from day one. Lock discipline: always take
//! `desired` before `observed`, never the reverse.

use super::keeper::{
    CoordinatorMessage, ExecOutputStream, HeartbeatRequest, HeartbeatResponse, JoinRequest,
    KeeperMessage,
};
use crate::domain::{self, DesiredState, LabelChangeError, ObservedState, ServiceStatus};
use crate::domain::{DnsEntry, InstanceReport, RoutingPeer, ServiceSpec};
use crate::infra::network;
use anyhow::Result;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine as _;
use bytes::Bytes;
use futures_util::StreamExt;
use roddare_sdk::{
    AccessKeyCreated, AccessKeyRequest, AccessKeyView, COORDINATOR_NAME, Declaration,
    DeclarationDiff, ErrorResponse, ExecRequest, ExecResult, ExecStreamMessage, LabelsRequest,
    MachineView, SecretRequest, SecretView, ServiceStateView, ServiceView, VolumeRequest,
    VolumeView, parse_declarations, render_declarations,
};
use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

pub type CoordinatorAppServiceRef = Arc<CoordinatorAppService>;

/// Exec requests waiting for their Keeper to stream output and finish. In
/// memory only, like the observed state.
#[derive(Default)]
struct ExecQueue {
    next_id: u64,
    pending: BTreeMap<u64, PendingExec>,
}

struct PendingExec {
    machine: String,
    events: tokio::sync::mpsc::UnboundedSender<ExecEvent>,
}

enum ExecEvent {
    Output {
        stream: ExecOutputStream,
        data: Vec<u8>,
    },
    Finished {
        exit_code: i32,
    },
    Failed {
        message: String,
    },
}

/// Log requests waiting for their Keeper to read the file on its Machine.
#[derive(Default)]
struct LogsQueue {
    next_id: u64,
    pending: BTreeMap<u64, PendingLogs>,
}

struct PendingLogs {
    machine: String,
    tx: tokio::sync::oneshot::Sender<Result<String, String>>,
}

/// Active bidirectional Keeper streams, one per Machine (the latest connection
/// wins if a Keeper reconnects before its old stream is torn down).
#[derive(Default)]
struct StreamHub {
    next_connection: u64,
    machines: HashMap<String, MachineStream>,
}

struct MachineStream {
    connection_id: u64,
    tx: tokio::sync::mpsc::UnboundedSender<CoordinatorMessage>,
}

pub struct CoordinatorAppService {
    state_path: PathBuf,
    /// The Machine this Coordinator runs on: its bridge gateway is advertised
    /// as the reserved cluster-internal name (ADR 0008).
    own_machine: String,
    /// The Desired state. Persisted on every change (ADR 0003).
    desired: tokio::sync::Mutex<DesiredState>,
    /// What Keepers report. In memory only; rebuilt from heartbeats after a
    /// Coordinator restart (ADR 0003).
    observed: tokio::sync::Mutex<ObservedState>,
    /// Exec commands in flight and the callers waiting for their output.
    exec: tokio::sync::Mutex<ExecQueue>,
    /// Log reads in flight and the callers waiting for their content.
    logs: tokio::sync::Mutex<LogsQueue>,
    /// The long-lived stream each Machine's Keeper opened to receive commands.
    streams: tokio::sync::Mutex<StreamHub>,
    /// The hash of the key the Keeper in this process uses, if one was issued.
    local_keeper_key: OnceLock<String>,
}

impl CoordinatorAppService {
    pub fn new(state_path: PathBuf, desired: DesiredState, own_machine: String) -> Self {
        CoordinatorAppService {
            state_path,
            own_machine,
            desired: tokio::sync::Mutex::new(desired),
            observed: tokio::sync::Mutex::new(ObservedState::default()),
            exec: tokio::sync::Mutex::new(ExecQueue::default()),
            logs: tokio::sync::Mutex::new(LogsQueue::default()),
            streams: tokio::sync::Mutex::new(StreamHub::default()),
            local_keeper_key: OnceLock::new(),
        }
    }

    /// Whether a request from `ip` comes from inside the cluster: a Machine's
    /// cluster subnet (`10.<index>.0.0/24` or `fe00:<index>::/64`) or an
    /// already-joined Machine's LAN address (ADR 0008, ADR 0013). Everything
    /// else is outside and needs an Access key.
    pub async fn is_in_cluster_source(&self, addr: IpAddr) -> bool {
        let desired = self.desired.lock().await;
        let observed = self.observed.lock().await;
        let in_a_subnet = desired
            .machines
            .values()
            .filter_map(|m| m.subnet_index)
            .any(|index| network::subnet_contains(index, addr));
        in_a_subnet || observed.has_lan_address(&addr.to_string())
    }

    /// Issue the key the Keeper in this process authenticates with. It connects
    /// over loopback, which is outside the cluster (ADR 0008), and must keep
    /// working whichever Access keys the operator revokes. In memory only.
    pub fn issue_local_keeper_key(&self) -> Result<String> {
        let secret = domain::random_secret().map_err(anyhow::Error::msg)?;
        self.local_keeper_key
            .set(domain::hash_access_key(&secret))
            .map_err(|_| anyhow::anyhow!("the local Keeper already has a key"))?;
        Ok(secret)
    }

    /// Whether `secret` matches a stored Access key or the local Keeper's key.
    pub async fn verify_access_key(&self, secret: &str) -> bool {
        if self.local_keeper_key.get() == Some(&domain::hash_access_key(secret)) {
            return true;
        }
        self.desired
            .lock()
            .await
            .verify_access_key(secret)
            .is_some()
    }

    /// This Machine's cluster subnet index, once it has joined.
    pub async fn own_subnet_index(&self) -> Option<u8> {
        self.desired
            .lock()
            .await
            .machines
            .get(&self.own_machine)
            .and_then(|m| m.subnet_index)
    }

    /// This Machine's IPv4 LAN address, once its Keeper has reported it.
    pub async fn own_lan_ipv4(&self) -> Option<String> {
        self.observed
            .lock()
            .await
            .lan_ipv4_of(&self.own_machine)
            .map(str::to_string)
    }

    /// This Machine's IPv6 LAN address, once its Keeper has reported it.
    pub async fn own_lan_ipv6(&self) -> Option<String> {
        self.observed
            .lock()
            .await
            .lan_ipv6_of(&self.own_machine)
            .map(str::to_string)
    }

    pub async fn list_access_keys(&self) -> Vec<AccessKeyView> {
        let desired = self.desired.lock().await;
        desired
            .access_keys
            .keys()
            .map(|name| AccessKeyView { name: name.clone() })
            .collect()
    }

    /// Create a named Access key; the plaintext is returned once.
    pub async fn create_access_key(&self, name: String) -> Result<AccessKeyCreated> {
        let mut desired = self.desired.lock().await;
        let key = desired
            .create_access_key(name.clone())
            .map_err(anyhow::Error::msg)?;
        self.save(&desired).await?;
        Ok(AccessKeyCreated { name, key })
    }

    /// Revoke an Access key immediately.
    pub async fn revoke_access_key(&self, name: String) -> Result<()> {
        let mut desired = self.desired.lock().await;
        if !desired.revoke_access_key(&name) {
            return Err(anyhow::anyhow!("Access key '{name}' does not exist"));
        }
        self.save(&desired).await
    }

    // ---- Orchestration ------------------------------------------------------
    // Lock, call a domain operation, persist if the Desired state changed.

    /// Place anything left unassigned (e.g. by a previous run) and persist.
    pub async fn place_unassigned_services(&self) -> Result<()> {
        let mut desired = self.desired.lock().await;
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await
    }

    /// A Keeper joins under its Machine name (domain: `join_machine`). A new
    /// or relabelled Machine may make waiting Services placeable. The Keeper's
    /// LAN address is recorded so its later heartbeats count as in-cluster.
    pub async fn join(
        &self,
        name: String,
        labels: BTreeMap<String, String>,
        lan_ipv4: Option<String>,
        lan_ipv6: Option<String>,
    ) -> Result<()> {
        let mut desired = self.desired.lock().await;
        desired.join_machine(name.clone(), labels);
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await?;
        drop(desired);
        self.observed
            .lock()
            .await
            .record_lan_addresses(name, lan_ipv4, lan_ipv6);
        Ok(())
    }

    /// Record what a Machine's Keeper reports and hand back its full assignment,
    /// the cluster-wide DNS mapping (ADR 0001) and the routing facts it needs to
    /// reach other Machines (ADR 0006). Returns `None` if the Machine has not
    /// joined.
    pub async fn handle_heartbeat(
        &self,
        name: String,
        labels: BTreeMap<String, String>,
        instances: Vec<InstanceReport>,
        lan_ipv4: Option<String>,
        lan_ipv6: Option<String>,
        deleted_volumes: Vec<String>,
    ) -> Result<Option<HeartbeatReply>> {
        let mut desired = self.desired.lock().await;
        if !desired.merge_detected_labels(&name, labels) {
            return Ok(None);
        }
        if desired.forget_volume_removals(&name, &deleted_volumes) {
            self.save(&desired).await?;
        }
        let services = desired.services_assigned_to(&name);
        let subnet_index = desired.machines.get(&name).and_then(|m| m.subnet_index);
        // The Volumes whose data lives on this Machine, and the ones whose data
        // its Keeper is to delete.
        let volumes = desired.volume_names_on(&name);
        let removed_volumes = desired.removed_volumes_on(&name);

        let now = SystemTime::now();
        let mut observed = self.observed.lock().await;
        observed.record_heartbeat(name.clone(), instances, lan_ipv4, lan_ipv6, now);
        let mut dns_entries = domain::dns_entries(&desired, &observed);
        if let Some(index) = desired
            .machines
            .get(&self.own_machine)
            .and_then(|m| m.subnet_index)
        {
            let own_has_ipv6 = observed.lan_ipv6_of(&self.own_machine).is_some();
            dns_entries.push(DnsEntry {
                name: COORDINATOR_NAME.to_string(),
                ipv4: network::gateway_ipv4_for(index),
                ipv6: own_has_ipv6.then(|| network::gateway_ipv6_for(index)),
            });
            dns_entries.sort_by(|a, b| a.name.cmp(&b.name));
        }
        // Peers are computed after recording this heartbeat so a Machine that has
        // just reported its LAN address becomes a route target immediately.
        let peers = domain::routing_peers(&desired, &observed, &name);
        Ok(Some(HeartbeatReply {
            services,
            dns_entries,
            subnet_index,
            peers,
            volumes,
            removed_volumes,
        }))
    }

    /// Whether a Machine has joined the cluster.
    async fn has_machine(&self, name: &str) -> bool {
        self.desired.lock().await.machines.contains_key(name)
    }

    async fn register_stream(
        &self,
        name: String,
        tx: tokio::sync::mpsc::UnboundedSender<CoordinatorMessage>,
    ) -> u64 {
        let mut hub = self.streams.lock().await;
        let connection_id = hub.next_connection;
        hub.next_connection = hub.next_connection.wrapping_add(1);
        hub.machines
            .insert(name, MachineStream { connection_id, tx });
        connection_id
    }

    async fn unregister_stream(&self, name: &str, connection_id: u64) {
        let removed = {
            let mut hub = self.streams.lock().await;
            if hub
                .machines
                .get(name)
                .is_some_and(|stream| stream.connection_id == connection_id)
            {
                hub.machines.remove(name);
                true
            } else {
                false
            }
        };
        if !removed {
            return;
        }
        let mut exec = self.exec.lock().await;
        let ids: Vec<u64> = exec
            .pending
            .iter()
            .filter(|(_, pending)| pending.machine == name)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(pending) = exec.pending.remove(&id) {
                let _ = pending.events.send(ExecEvent::Failed {
                    message: format!("Keeper stream for Machine '{name}' closed"),
                });
            }
        }
        drop(exec);
        let mut logs = self.logs.lock().await;
        let ids: Vec<u64> = logs
            .pending
            .iter()
            .filter(|(_, pending)| pending.machine == name)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(pending) = logs.pending.remove(&id) {
                let _ = pending
                    .tx
                    .send(Err(format!("Keeper stream for Machine '{name}' closed")));
            }
        }
    }

    async fn send_to_machine(&self, machine: &str, message: CoordinatorMessage) -> Result<()> {
        let tx = {
            let hub = self.streams.lock().await;
            hub.machines.get(machine).map(|stream| stream.tx.clone())
        };
        let Some(tx) = tx else {
            anyhow::bail!("Machine '{machine}' has no active stream");
        };
        tx.send(message)
            .map_err(|_| anyhow::anyhow!("Machine '{machine}' stream is closed"))
    }

    async fn handle_keeper_message(&self, name: &str, message: KeeperMessage) {
        match message {
            KeeperMessage::Hello => {}
            KeeperMessage::ExecOutput { id, stream, data } => {
                let data = match base64::engine::general_purpose::STANDARD.decode(data.as_bytes()) {
                    Ok(data) => data,
                    Err(e) => {
                        self.fail_exec(name, id, format!("invalid exec output encoding: {e}"))
                            .await;
                        return;
                    }
                };
                let exec = self.exec.lock().await;
                if let Some(pending) = exec.pending.get(&id)
                    && pending.machine == name
                {
                    let _ = pending.events.send(ExecEvent::Output { stream, data });
                }
            }
            KeeperMessage::ExecFinished { id, exit_code } => {
                let mut exec = self.exec.lock().await;
                if exec
                    .pending
                    .get(&id)
                    .is_some_and(|pending| pending.machine == name)
                    && let Some(pending) = exec.pending.remove(&id)
                {
                    let _ = pending.events.send(ExecEvent::Finished { exit_code });
                }
            }
            KeeperMessage::ExecFailed { id, message } => {
                self.fail_exec(name, id, message).await;
            }
            KeeperMessage::LogsResult { id, logs } => {
                let mut queue = self.logs.lock().await;
                if queue
                    .pending
                    .get(&id)
                    .is_some_and(|pending| pending.machine == name)
                    && let Some(pending) = queue.pending.remove(&id)
                {
                    let _ = pending.tx.send(Ok(logs));
                }
            }
            KeeperMessage::LogsFailed { id, message } => {
                let mut queue = self.logs.lock().await;
                if queue
                    .pending
                    .get(&id)
                    .is_some_and(|pending| pending.machine == name)
                    && let Some(pending) = queue.pending.remove(&id)
                {
                    let _ = pending.tx.send(Err(message));
                }
            }
        }
    }

    async fn fail_exec(&self, machine: &str, id: u64, message: String) {
        let mut exec = self.exec.lock().await;
        if exec
            .pending
            .get(&id)
            .is_some_and(|pending| pending.machine == machine)
            && let Some(pending) = exec.pending.remove(&id)
        {
            let _ = pending.events.send(ExecEvent::Failed { message });
        }
    }

    /// Send one command to the assigned Machine's Keeper and wait for its
    /// streamed output events.
    async fn start_exec(
        &self,
        name: &str,
        command: Vec<String>,
        tty: bool,
        interactive: bool,
    ) -> Result<(u64, tokio::sync::mpsc::UnboundedReceiver<ExecEvent>)> {
        if command.is_empty() {
            return Err(anyhow::anyhow!("command must not be empty"));
        }
        let machine = {
            let desired = self.desired.lock().await;
            let service = desired
                .services
                .get(name)
                .ok_or_else(|| anyhow::anyhow!("service '{name}' does not exist"))?;
            service
                .machine
                .clone()
                .ok_or_else(|| anyhow::anyhow!("service '{name}' is not assigned to a Machine"))?
        };
        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
        let id = {
            let mut exec = self.exec.lock().await;
            let id = exec.next_id;
            exec.next_id = exec.next_id.wrapping_add(1);
            exec.pending.insert(
                id,
                PendingExec {
                    machine: machine.clone(),
                    events: events_tx,
                },
            );
            id
        };
        let message = CoordinatorMessage::ExecStart {
            id,
            service: name.to_string(),
            command,
            tty,
            interactive,
        };
        if let Err(e) = self.send_to_machine(&machine, message).await {
            self.exec.lock().await.pending.remove(&id);
            return Err(anyhow::anyhow!(
                "Machine '{machine}' for service '{name}' has no active stream: {e:#}"
            ));
        }
        Ok((id, events_rx))
    }

    async fn send_exec_stdin(&self, id: u64, data: Vec<u8>) -> Result<()> {
        let machine = {
            let exec = self.exec.lock().await;
            exec.pending
                .get(&id)
                .map(|pending| pending.machine.clone())
                .ok_or_else(|| anyhow::anyhow!("exec request is no longer active"))?
        };
        let data = base64::engine::general_purpose::STANDARD.encode(data);
        self.send_to_machine(&machine, CoordinatorMessage::ExecStdin { id, data })
            .await
    }

    async fn close_exec_stdin(&self, id: u64) {
        let machine = {
            let exec = self.exec.lock().await;
            exec.pending.get(&id).map(|pending| pending.machine.clone())
        };
        if let Some(machine) = machine {
            let _ = self
                .send_to_machine(&machine, CoordinatorMessage::ExecCloseStdin { id })
                .await;
        }
    }

    async fn cancel_exec(&self, id: u64) {
        let pending = {
            let mut exec = self.exec.lock().await;
            exec.pending.remove(&id)
        };
        if let Some(pending) = pending {
            let _ = self
                .send_to_machine(&pending.machine, CoordinatorMessage::ExecCancel { id })
                .await;
        }
    }

    /// Read the logs of Service `name` from the Machine running it, over its
    /// Keeper stream. `previous` selects the Instance before the current one;
    /// `tail` keeps only the last N lines.
    pub async fn logs_service(
        &self,
        name: String,
        previous: bool,
        tail: Option<usize>,
    ) -> Result<String> {
        let machine = {
            let desired = self.desired.lock().await;
            let service = desired
                .services
                .get(&name)
                .ok_or_else(|| anyhow::anyhow!("service '{name}' does not exist"))?;
            service
                .machine
                .clone()
                .ok_or_else(|| anyhow::anyhow!("service '{name}' is not assigned to a Machine"))?
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let id = {
            let mut queue = self.logs.lock().await;
            let id = queue.next_id;
            queue.next_id = queue.next_id.wrapping_add(1);
            queue.pending.insert(
                id,
                PendingLogs {
                    machine: machine.clone(),
                    tx,
                },
            );
            id
        };
        let message = CoordinatorMessage::LogsRequest {
            id,
            service: name.clone(),
            previous,
        };
        if let Err(e) = self.send_to_machine(&machine, message).await {
            self.logs.lock().await.pending.remove(&id);
            return Err(anyhow::anyhow!(
                "Machine '{machine}' for service '{name}' has no active stream: {e:#}"
            ));
        }
        let logs = match rx.await {
            Ok(Ok(logs)) => logs,
            Ok(Err(message)) => return Err(anyhow::anyhow!(message)),
            Err(_) => anyhow::bail!("Keeper stream closed before logs arrived"),
        };
        Ok(tail_lines(&logs, tail))
    }

    /// Run a one-shot command for the Instance of Service `name` and wait for
    /// its Keeper to report the outcome over the bidirectional stream.
    pub async fn exec_service(&self, name: String, command: Vec<String>) -> Result<ExecResult> {
        let (_id, mut events) = self.start_exec(&name, command, false, false).await?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        while let Some(event) = events.recv().await {
            match event {
                ExecEvent::Output { stream, data } => match stream {
                    ExecOutputStream::Stdout => stdout.extend(data),
                    ExecOutputStream::Stderr => stderr.extend(data),
                },
                ExecEvent::Finished { exit_code } => {
                    return Ok(ExecResult {
                        exit_code,
                        stdout: String::from_utf8_lossy(&stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&stderr).into_owned(),
                    });
                }
                ExecEvent::Failed { message } => {
                    stderr.extend_from_slice(message.as_bytes());
                    return Ok(ExecResult {
                        exit_code: 1,
                        stdout: String::from_utf8_lossy(&stdout).into_owned(),
                        stderr: String::from_utf8_lossy(&stderr).into_owned(),
                    });
                }
            }
        }
        Err(anyhow::anyhow!("Keeper stream closed before exec finished"))
    }

    /// Add or remove operator-set labels on a Machine (domain:
    /// `apply_label_changes`). A new label may make waiting Services placeable.
    pub async fn update_labels(
        &self,
        name: String,
        add: BTreeMap<String, String>,
        remove: Vec<String>,
    ) -> Result<(), LabelChangeError> {
        let mut desired = self.desired.lock().await;
        match desired.apply_label_changes(&name, add, remove) {
            Ok(false) => return Err(LabelChangeError::NotJoined),
            Ok(true) => {}
            Err(e) => return Err(e),
        }
        domain::place_unassigned_services(&mut desired);
        self.save(&desired)
            .await
            .map_err(LabelChangeError::SaveFailed)?;
        Ok(())
    }

    /// Declare a Service (domain: `create_service` + placement). A duplicate
    /// name is rejected (story 19).
    pub async fn create_service(&self, spec: ServiceSpec) -> Result<ServiceView> {
        let mut desired = self.desired.lock().await;
        let name = spec.name.clone();
        desired.create_service(spec).map_err(anyhow::Error::msg)?;
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await?;
        let observed = self.observed.lock().await;
        Ok(self.service_view(&name, &desired, &observed))
    }

    /// Replace a Service's declaration (domain: `update_service` + placement).
    /// Its Instance is replaced with a brief interruption (story 20).
    pub async fn update_service(&self, name: String, spec: ServiceSpec) -> Result<ServiceView> {
        let mut desired = self.desired.lock().await;
        if !desired
            .update_service(&name, spec)
            .map_err(anyhow::Error::msg)?
        {
            return Err(anyhow::anyhow!("service '{name}' does not exist"));
        }
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await?;
        let observed = self.observed.lock().await;
        Ok(self.service_view(&name, &desired, &observed))
    }

    /// Remove a Service (domain: `delete_service`). Its Instance is removed by
    /// its Keeper at the next heartbeat. Its Volumes are untouched.
    pub async fn delete_service(&self, name: String) -> Result<()> {
        let mut desired = self.desired.lock().await;
        if !desired.delete_service(&name) {
            return Err(anyhow::anyhow!("service '{name}' does not exist"));
        }
        self.save(&desired).await
    }

    /// Declare a Volume on a Machine (domain: `create_volume`).
    pub async fn create_volume(&self, name: String, machine: String) -> Result<VolumeView> {
        let mut desired = self.desired.lock().await;
        desired
            .create_volume(name.clone(), machine)
            .map_err(anyhow::Error::msg)?;
        self.save(&desired).await?;
        Ok(self.volume_view(&name, &desired))
    }

    /// Remove a Volume (domain: `delete_volume`). Its Keeper deletes the data
    /// at the next heartbeat.
    pub async fn delete_volume(&self, name: String) -> Result<()> {
        let mut desired = self.desired.lock().await;
        desired.delete_volume(&name).map_err(anyhow::Error::msg)?;
        self.save(&desired).await
    }

    /// Submit a declaration file (PRD 0007). A dry run applies it to a copy and
    /// returns what would be added and changed, persisting nothing.
    pub async fn apply_declarations(
        &self,
        declarations: Vec<Declaration>,
        dry_run: bool,
    ) -> Result<DeclarationDiff> {
        let mut desired = self.desired.lock().await;
        if dry_run {
            let mut preview = desired.clone();
            return preview
                .apply_declarations(declarations)
                .map_err(anyhow::Error::msg);
        }
        let diff = desired
            .apply_declarations(declarations)
            .map_err(anyhow::Error::msg)?;
        self.save(&desired).await?;
        Ok(diff)
    }

    /// Remove what a declaration file names (PRD 0007).
    pub async fn delete_declarations(&self, declarations: Vec<Declaration>) -> Result<()> {
        let mut desired = self.desired.lock().await;
        desired
            .delete_declarations(declarations)
            .map_err(anyhow::Error::msg)?;
        self.save(&desired).await
    }

    /// The whole Desired state as a declaration file, safe to commit: Secret
    /// values never leave the cluster (ADR 0010).
    pub async fn export_desired_state(&self) -> Result<String> {
        let desired = self.desired.lock().await;
        render_declarations(&desired.export_declarations()).map_err(anyhow::Error::msg)
    }

    /// Everything `volume ls` shows: each Volume with its Machine and its users
    /// (story 44).
    pub async fn list_volumes(&self) -> Vec<VolumeView> {
        let desired = self.desired.lock().await;
        desired
            .volumes
            .keys()
            .map(|name| self.volume_view(name, &desired))
            .collect()
    }

    /// Every Secret by name, never its value.
    pub async fn list_secrets(&self) -> Vec<SecretView> {
        let desired = self.desired.lock().await;
        desired
            .secrets
            .keys()
            .map(|name| self.secret_view(name, &desired))
            .collect()
    }

    /// One Secret's metadata, never its value.
    pub async fn get_secret(&self, name: String) -> Result<SecretView> {
        let desired = self.desired.lock().await;
        if !desired.secrets.contains_key(&name) {
            return Err(anyhow::anyhow!("secret '{name}' does not exist"));
        }
        Ok(self.secret_view(&name, &desired))
    }

    /// Create a Secret. A duplicate name is rejected; creating a missing Secret
    /// may make waiting Services placeable.
    pub async fn create_secret(&self, name: String, value: String) -> Result<SecretView> {
        let mut desired = self.desired.lock().await;
        desired
            .create_secret(name.clone(), value)
            .map_err(anyhow::Error::msg)?;
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await?;
        Ok(self.secret_view(&name, &desired))
    }

    /// Replace a Secret's value. Referencing Services are restarted by their
    /// Keepers because their resolved spec changes on the next heartbeat.
    pub async fn update_secret(&self, name: String, value: String) -> Result<SecretView> {
        let mut desired = self.desired.lock().await;
        if !desired.update_secret(&name, value) {
            return Err(anyhow::anyhow!("secret '{name}' does not exist"));
        }
        self.save(&desired).await?;
        Ok(self.secret_view(&name, &desired))
    }

    /// Remove a Secret. Services that referenced it wait until it is created
    /// again.
    pub async fn delete_secret(&self, name: String) -> Result<()> {
        let mut desired = self.desired.lock().await;
        if !desired.delete_secret(&name) {
            return Err(anyhow::anyhow!("secret '{name}' does not exist"));
        }
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await
    }

    /// Everything `service ls` shows.
    pub async fn list_services(&self) -> Vec<ServiceView> {
        let desired = self.desired.lock().await;
        let observed = self.observed.lock().await;
        desired
            .services
            .keys()
            .map(|name| self.service_view(name, &desired, &observed))
            .collect()
    }

    /// One Service as `service ls` shows it.
    pub async fn get_service(&self, name: String) -> Result<ServiceView> {
        let desired = self.desired.lock().await;
        if !desired.services.contains_key(&name) {
            return Err(anyhow::anyhow!("service '{name}' does not exist"));
        }
        let observed = self.observed.lock().await;
        Ok(self.service_view(&name, &desired, &observed))
    }

    /// Everything `machine ls` shows. Machines cannot be removed.
    pub async fn list_machines(&self) -> Vec<MachineView> {
        let desired = self.desired.lock().await;
        let observed = self.observed.lock().await;
        let now = SystemTime::now();
        desired
            .machines
            .keys()
            .map(|name| MachineView {
                name: name.clone(),
                labels: desired.machines[name].labels.clone(),
                heartbeat_age_secs: observed.heartbeat_age_secs(name, now),
                stale: observed.machine_is_stale(name, now),
                services: desired.service_names_assigned_to(name),
                subnet_index: desired.machines[name].subnet_index,
                lan_ipv4: observed.lan_ipv4_of(name).map(str::to_string),
                lan_ipv6: observed.lan_ipv6_of(name).map(str::to_string),
            })
            .collect()
    }

    // ---- Internals ---------------------------------------------------------

    /// Persist the Desired state. The caller must hold the `desired` lock.
    async fn save(&self, desired: &DesiredState) -> Result<()> {
        domain::save_atomic(&self.state_path, desired).await
    }

    /// Project one Service into what the command line shows: its declaration
    /// plus its status and restart count from the observed state.
    fn service_view(
        &self,
        name: &str,
        desired: &DesiredState,
        observed: &ObservedState,
    ) -> ServiceView {
        let spec = &desired.services[name].spec;
        let state = match domain::service_status(desired, observed, name) {
            Some(ServiceStatus::Waiting { reason }) => ServiceStateView::Waiting { reason },
            Some(ServiceStatus::Starting) => ServiceStateView::Starting,
            Some(ServiceStatus::Pulling) => ServiceStateView::Pulling,
            Some(ServiceStatus::Running) => ServiceStateView::Running,
            Some(ServiceStatus::Restarting { .. }) => ServiceStateView::Restarting {
                last_exit_reason: domain::last_exit_reason(desired, observed, name),
            },
            None => ServiceStateView::Starting, // unreachable: name comes from the state
        };
        // The count outlives the exit: it stays visible while the Instance runs.
        let restarts = domain::restart_count(desired, observed, name).unwrap_or(0);
        ServiceView {
            name: spec.name.clone(),
            image: spec.image.clone(),
            command: spec.command.clone(),
            env: spec.env.clone(),
            user: spec.user.clone(),
            on: spec.on.clone(),
            constraints: spec.constraints.clone(),
            ports: spec.ports.clone(),
            mounts: spec.mounts.clone(),
            files: spec.files.clone(),
            cap_add: spec.cap_add.clone(),
            machine: desired.services[name].machine.clone(),
            state,
            restarts,
            last_exit_reason: domain::last_exit_reason(desired, observed, name),
        }
    }

    /// Project one Volume into what `volume ls` shows.
    fn volume_view(&self, name: &str, desired: &DesiredState) -> VolumeView {
        VolumeView {
            name: name.to_string(),
            machine: desired.volumes[name].machine.clone(),
            users: desired.volume_users(name),
        }
    }

    /// Project one Secret into what `secret ls` shows: its name and users, never
    /// its value.
    fn secret_view(&self, name: &str, desired: &DesiredState) -> SecretView {
        SecretView {
            name: name.to_string(),
            users: desired.secret_users(name),
        }
    }
}

// ---- Coordinator wire shapes ------------------------------------------------

/// Everything one heartbeat response carries back to its Keeper.
pub struct HeartbeatReply {
    pub services: Vec<ServiceSpec>,
    pub dns_entries: Vec<DnsEntry>,
    /// The requesting Machine's subnet index, if the Coordinator assigned one.
    pub subnet_index: Option<u8>,
    /// Other Machines to route to, with the LAN address each is reached through.
    pub peers: Vec<RoutingPeer>,
    /// The Volumes whose data lives on this Machine: their Keeper keeps a
    /// directory for each of them.
    pub volumes: Vec<String>,
    /// The Volumes removed from this Machine whose data is still to be deleted.
    pub removed_volumes: Vec<String>,
}

// ---- HTTP layer -------------------------------------------------------------
// Thin adapters: parse the request, call an application service method,
// wrap the result. All cluster logic lives in `domain.rs`.

pub fn router(coord: CoordinatorAppServiceRef) -> Router {
    Router::new()
        .route("/api/v1/join", post(join))
        .route("/api/v1/machines", get(list_machines))
        .route("/api/v1/machines/{name}/heartbeat", post(handle_heartbeat))
        .route("/api/v1/machines/{name}/stream", post(keeper_stream))
        .route("/api/v1/machines/{name}/labels", post(update_labels))
        .route("/api/v1/services", get(list_services).post(create_service))
        .route(
            "/api/v1/services/{name}",
            get(get_service).put(update_service).delete(delete_service),
        )
        .route("/api/v1/services/{name}/logs", get(get_service_logs))
        .route("/api/v1/services/{name}/exec", post(exec_service))
        .route(
            "/api/v1/services/{name}/exec/stream",
            post(exec_stream_service),
        )
        .route("/api/v1/volumes", get(list_volumes).post(create_volume))
        .route("/api/v1/volumes/{name}", delete(delete_volume))
        .route("/api/v1/secrets", get(list_secrets).post(create_secret))
        .route(
            "/api/v1/secrets/{name}",
            get(get_secret).put(update_secret).delete(delete_secret),
        )
        .route("/api/v1/apply", post(apply_declarations))
        .route("/api/v1/delete", post(delete_declarations))
        .route("/api/v1/desired-state", get(export_desired_state))
        .route("/api/v1/keys", get(list_keys).post(create_key))
        .route("/api/v1/keys/{name}", delete(revoke_key))
        .layer(middleware::from_fn_with_state(coord.clone(), require_auth))
        .with_state(coord)
}

/// Every request must come from inside the cluster or carry a valid Access key
/// (ADR 0008).
async fn require_auth(
    State(c): State<CoordinatorAppServiceRef>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    if c.is_in_cluster_source(addr.ip()).await {
        return next.run(req).await;
    }
    let key = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match key {
        Some(key) if c.verify_access_key(key).await => next.run(req).await,
        _ => {
            ApiError::new(StatusCode::UNAUTHORIZED, "missing or invalid Access key").into_response()
        }
    }
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        ApiError {
            status,
            message: message.into(),
        }
    }

    fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, msg)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorResponse {
                error: self.message,
            }),
        )
            .into_response()
    }
}

/// A Keeper joins under its Machine name.
async fn join(
    State(c): State<CoordinatorAppServiceRef>,
    Json(req): Json<JoinRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if req.name.trim().is_empty() {
        return Err(ApiError::bad_request("machine name must not be empty"));
    }
    c.join(req.name, req.labels, req.lan_ipv4, req.lan_ipv6)
        .await?;
    Ok(StatusCode::OK)
}

/// Reports the Machine's Instances and receives its full assignment, DNS entries
/// and routing peers (ADR 0001, ADR 0006).
async fn handle_heartbeat(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(req): Json<HeartbeatRequest>,
) -> Result<Json<HeartbeatResponse>, ApiError> {
    let reply = match c
        .handle_heartbeat(
            name,
            req.labels,
            req.instances,
            req.lan_ipv4,
            req.lan_ipv6,
            req.deleted_volumes,
        )
        .await?
    {
        Some(r) => r,
        None => return Err(ApiError::not_found("Machine has not joined")),
    };
    Ok(Json(HeartbeatResponse {
        services: reply.services,
        dns_entries: reply.dns_entries,
        subnet_index: reply.subnet_index,
        peers: reply.peers,
        volumes: reply.volumes,
        removed_volumes: reply.removed_volumes,
    }))
}

/// A Keeper opens a long-lived bidirectional stream: its request body carries
/// Keeper messages up, its response body carries Coordinator commands down.
async fn keeper_stream(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    body: axum::body::Body,
) -> Result<Response, ApiError> {
    if !c.has_machine(&name).await {
        return Err(ApiError::not_found(format!(
            "Machine '{name}' has not joined"
        )));
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<CoordinatorMessage>();
    let connection_id = c.register_stream(name.clone(), tx.clone()).await;
    let _ = tx.send(CoordinatorMessage::Hello);
    let app = c.clone();
    let machine = name.clone();
    tokio::spawn(async move {
        let mut stream = body.into_data_stream();
        let mut buffer = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(_) => break,
            };
            buffer.extend_from_slice(&chunk);
            while let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=pos).collect();
                let line = &line[..line.len() - 1];
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_slice::<KeeperMessage>(line) {
                    Ok(message) => app.handle_keeper_message(&machine, message).await,
                    Err(e) => {
                        eprintln!("roddare: bad Keeper stream message from {machine}: {e}")
                    }
                }
            }
        }
        if !buffer.is_empty()
            && let Ok(message) = serde_json::from_slice::<KeeperMessage>(&buffer)
        {
            app.handle_keeper_message(&machine, message).await;
        }
        app.unregister_stream(&machine, connection_id).await;
    });
    ndjson_response(rx)
}

fn ndjson_response<T: serde::Serialize + Send + 'static>(
    rx: tokio::sync::mpsc::UnboundedReceiver<T>,
) -> Result<Response, ApiError> {
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        let message = rx.recv().await?;
        let mut line = serde_json::to_vec(&message).ok()?;
        line.push(b'\n');
        Some((Ok::<Bytes, std::io::Error>(Bytes::from(line)), rx))
    });
    Response::builder()
        .header(axum::http::header::CONTENT_TYPE, "application/x-ndjson")
        .body(axum::body::Body::from_stream(stream))
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// Add or remove operator-set labels. `os` and `arch` are detected from the
/// Docker daemon and cannot be set by hand.
async fn update_labels(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(req): Json<LabelsRequest>,
) -> Result<impl IntoResponse, ApiError> {
    match c.update_labels(name.clone(), req.add, req.remove).await {
        Ok(()) => Ok(StatusCode::OK),
        Err(LabelChangeError::NotJoined) => Err(ApiError::not_found(format!(
            "Machine '{name}' has not joined"
        ))),
        Err(LabelChangeError::SaveFailed(e)) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{e:#}"),
        )),
        Err(LabelChangeError::DetectedKeys(keys)) => Err(ApiError::bad_request(format!(
            "{:?} {} detected from the Docker daemon and cannot be set by hand",
            keys.join("', '"),
            if keys.len() == 1 { "is" } else { "are" },
        ))),
    }
}

async fn list_services(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<ServiceView>> {
    Json(c.list_services().await)
}

async fn get_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<Json<ServiceView>, ApiError> {
    match c.get_service(name.clone()).await {
        Ok(view) => Ok(Json(view)),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Service '{name}' does not exist"
        ))),
        Err(e) => Err(e.into()),
    }
}

/// Create a Service. A duplicate name is rejected (story 19); updating an
/// existing Service goes through `PUT /services/{name}`.
async fn create_service(
    State(c): State<CoordinatorAppServiceRef>,
    Json(spec): Json<ServiceSpec>,
) -> Result<impl IntoResponse, ApiError> {
    match c.create_service(spec).await {
        Ok(view) => Ok((StatusCode::CREATED, Json(view))),
        Err(e) if e.to_string().contains("already exists") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

/// Replace a Service's declaration. Its Instance is replaced with a brief
/// interruption (story 20).
async fn update_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(spec): Json<ServiceSpec>,
) -> Result<Json<ServiceView>, ApiError> {
    if spec.name != name {
        return Err(ApiError::bad_request(
            "name in the body does not match the path",
        ));
    }
    Ok(Json(c.update_service(name, spec).await?))
}

async fn delete_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    c.delete_service(name).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Default, serde::Deserialize)]
struct LogsQuery {
    #[serde(default)]
    previous: bool,
    #[serde(default)]
    tail: Option<usize>,
}

/// Read a Service's logs from whichever Machine runs its Instance (PRD 0001
/// stories 73–75). The response body is the log text itself.
/// `?previous=true` reads the previous Instance's log; `?tail=N` keeps the
/// last N lines.
async fn get_service_logs(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Result<Response, ApiError> {
    match c
        .logs_service(name.clone(), query.previous, query.tail)
        .await
    {
        Ok(logs) => Ok(Response::builder()
            .header(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )
            .body(axum::body::Body::from(logs))
            .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Service '{name}' does not exist"
        ))),
        Err(e) if e.to_string().contains("not assigned") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

fn tail_lines(text: &str, tail: Option<usize>) -> String {
    let Some(n) = tail else {
        return text.to_string();
    };
    if n == 0 {
        return String::new();
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].concat()
}

/// Run a one-off command inside a Service's Instance. Non-interactive: returns
/// the command's exit code and captured output.
async fn exec_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(req): Json<ExecRequest>,
) -> Result<Json<ExecResult>, ApiError> {
    if req.command.is_empty() {
        return Err(ApiError::bad_request("command must not be empty"));
    }
    match c.exec_service(name.clone(), req.command).await {
        Ok(result) => Ok(Json(result)),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Service '{name}' does not exist"
        ))),
        Err(e) if e.to_string().contains("not assigned") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, serde::Deserialize)]
struct ExecStreamQuery {
    #[serde(default)]
    tty: bool,
}

/// Run a command with a bidirectional stream: the first request-body line is
/// the `ExecRequest`, all remaining bytes are stdin; the response body is
/// NDJSON `ExecStreamMessage` frames (base64 output, then the exit code).
async fn exec_stream_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Query(query): Query<ExecStreamQuery>,
    body: axum::body::Body,
) -> Result<Response, ApiError> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ExecStreamMessage>();
    let _ = tx.send(ExecStreamMessage::Started);
    let app = c.clone();
    tokio::spawn(async move {
        let mut stream = body.into_data_stream();
        let mut buffer = Vec::new();
        let first_line = loop {
            if let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=pos).collect();
                break Some(line[..line.len() - 1].to_vec());
            }
            match stream.next().await {
                Some(Ok(chunk)) => buffer.extend_from_slice(&chunk),
                _ => break None,
            }
        };
        let Some(first_line) = first_line else {
            let _ = tx.send(ExecStreamMessage::Error {
                message: "missing exec command".to_string(),
            });
            return;
        };
        let request: ExecRequest = match serde_json::from_slice(&first_line) {
            Ok(request) => request,
            Err(e) => {
                let _ = tx.send(ExecStreamMessage::Error {
                    message: format!("invalid exec request: {e}"),
                });
                return;
            }
        };
        let (id, mut events) = match app
            .start_exec(&name, request.command, query.tty, true)
            .await
        {
            Ok(started) => started,
            Err(e) => {
                let _ = tx.send(ExecStreamMessage::Error {
                    message: format!("{e:#}"),
                });
                return;
            }
        };
        if !buffer.is_empty() {
            let _ = app.send_exec_stdin(id, buffer.clone()).await;
            buffer.clear();
        }
        let mut body_done = false;
        let mut finished = false;
        loop {
            tokio::select! {
                event = events.recv() => {
                    match event {
                        Some(ExecEvent::Output { stream, data }) => {
                            let data = base64::engine::general_purpose::STANDARD.encode(data);
                            let message = match stream {
                                ExecOutputStream::Stdout => ExecStreamMessage::Stdout { data },
                                ExecOutputStream::Stderr => ExecStreamMessage::Stderr { data },
                            };
                            if tx.send(message).is_err() {
                                break;
                            }
                        }
                        Some(ExecEvent::Finished { exit_code }) => {
                            let _ = tx.send(ExecStreamMessage::Finished { exit_code });
                            finished = true;
                            break;
                        }
                        Some(ExecEvent::Failed { message }) => {
                            let _ = tx.send(ExecStreamMessage::Error { message });
                            finished = true;
                            break;
                        }
                        None => {
                            let _ = tx.send(ExecStreamMessage::Error {
                                message: "Keeper stream closed before exec finished".to_string(),
                            });
                            break;
                        }
                    }
                }
                chunk = stream.next(), if !body_done => {
                    match chunk {
                        Some(Ok(bytes)) => {
                            if !bytes.is_empty() {
                                let _ = app.send_exec_stdin(id, bytes.to_vec()).await;
                            }
                        }
                        _ => {
                            body_done = true;
                            app.close_exec_stdin(id).await;
                        }
                    }
                }
            }
        }
        if !finished {
            app.cancel_exec(id).await;
        }
        if !body_done {
            app.close_exec_stdin(id).await;
        }
    });
    ndjson_response(rx)
}

async fn list_machines(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<MachineView>> {
    Json(c.list_machines().await)
}

async fn list_volumes(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<VolumeView>> {
    Json(c.list_volumes().await)
}

/// Declare a Volume on a Machine (story 38). A duplicate name is rejected, like
/// a duplicate Service name.
async fn create_volume(
    State(c): State<CoordinatorAppServiceRef>,
    Json(req): Json<VolumeRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if req.name.trim().is_empty() || req.machine.trim().is_empty() {
        return Err(ApiError::bad_request("a Volume needs a name and a Machine"));
    }
    match c.create_volume(req.name, req.machine).await {
        Ok(view) => Ok((StatusCode::CREATED, Json(view))),
        Err(e) if e.to_string().contains("already exists") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) if e.to_string().contains("invalid volume name") => {
            Err(ApiError::bad_request(format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

/// Remove a Volume (story 43). A Volume still mounted by a Service is refused:
/// the data loss would be invisible to that Service.
async fn delete_volume(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    match c.delete_volume(name.clone()).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Volume '{name}' does not exist"
        ))),
        Err(e) if e.to_string().contains("is used by") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

async fn list_secrets(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<SecretView>> {
    Json(c.list_secrets().await)
}

async fn get_secret(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<Json<SecretView>, ApiError> {
    match c.get_secret(name.clone()).await {
        Ok(view) => Ok(Json(view)),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Secret '{name}' does not exist"
        ))),
        Err(e) => Err(e.into()),
    }
}

async fn create_secret(
    State(c): State<CoordinatorAppServiceRef>,
    Json(req): Json<SecretRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if req.name.trim().is_empty() {
        return Err(ApiError::bad_request("secret name must not be empty"));
    }
    match c.create_secret(req.name, req.value).await {
        Ok(view) => Ok((StatusCode::CREATED, Json(view))),
        Err(e) if e.to_string().contains("already exists") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) if e.to_string().contains("invalid secret name") => {
            Err(ApiError::bad_request(format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

async fn update_secret(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(req): Json<SecretRequest>,
) -> Result<Json<SecretView>, ApiError> {
    if !req.name.is_empty() && req.name != name {
        return Err(ApiError::bad_request(
            "name in the body does not match the path",
        ));
    }
    match c.update_secret(name.clone(), req.value).await {
        Ok(view) => Ok(Json(view)),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Secret '{name}' does not exist"
        ))),
        Err(e) => Err(e.into()),
    }
}

async fn delete_secret(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    match c.delete_secret(name.clone()).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Secret '{name}' does not exist"
        ))),
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, serde::Deserialize)]
struct DryRunQuery {
    #[serde(default)]
    dry_run: bool,
}

/// Submit a declaration file. `?dry_run=true` reports what would be added and
/// changed without applying it.
async fn apply_declarations(
    State(c): State<CoordinatorAppServiceRef>,
    Query(query): Query<DryRunQuery>,
    body: Bytes,
) -> Result<Json<DeclarationDiff>, ApiError> {
    let declarations = parse_declarations(&body).map_err(ApiError::bad_request)?;
    let diff = c
        .apply_declarations(declarations, query.dry_run)
        .await
        .map_err(declaration_error)?;
    Ok(Json(diff))
}

/// Remove what a declaration file names.
async fn delete_declarations(
    State(c): State<CoordinatorAppServiceRef>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let declarations = parse_declarations(&body).map_err(ApiError::bad_request)?;
    c.delete_declarations(declarations)
        .await
        .map_err(declaration_error)?;
    Ok(StatusCode::NO_CONTENT)
}

/// The whole Desired state as a declaration file.
async fn export_desired_state(State(c): State<CoordinatorAppServiceRef>) -> Response {
    match c.export_desired_state().await {
        Ok(file) => (
            [(axum::http::header::CONTENT_TYPE, "application/yaml")],
            file,
        )
            .into_response(),
        Err(e) => ApiError::from(e).into_response(),
    }
}

/// A rejected declaration file is the operator's mistake (`400`), except for
/// the conflicts the cluster already knows about (`409`).
fn declaration_error(e: anyhow::Error) -> ApiError {
    let message = format!("{e:#}");
    if message.contains("is used by")
        || message.contains("already a Machine port")
        || message.contains("its data does not move")
    {
        ApiError::new(StatusCode::CONFLICT, message)
    } else {
        ApiError::bad_request(message)
    }
}

async fn list_keys(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<AccessKeyView>> {
    Json(c.list_access_keys().await)
}

async fn create_key(
    State(c): State<CoordinatorAppServiceRef>,
    Json(req): Json<AccessKeyRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if req.name.trim().is_empty() {
        return Err(ApiError::bad_request("Access key name must not be empty"));
    }
    match c.create_access_key(req.name).await {
        Ok(created) => Ok((StatusCode::CREATED, Json(created))),
        Err(e) if e.to_string().contains("already exists") => {
            Err(ApiError::new(StatusCode::CONFLICT, format!("{e:#}")))
        }
        Err(e) => Err(e.into()),
    }
}

async fn revoke_key(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    match c.revoke_access_key(name.clone()).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(e) if e.to_string().contains("does not exist") => Err(ApiError::not_found(format!(
            "Access key '{name}' does not exist"
        ))),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn in_cluster_sources_include_subnets_and_joined_lan_addresses() {
        let path =
            std::env::temp_dir().join(format!("roddare-coord-test-{}.json", std::process::id()));
        let desired = DesiredState::default();
        let app = CoordinatorAppService::new(path, desired, "m1".to_string());
        app.join("m1".to_string(), BTreeMap::new(), None, None)
            .await
            .unwrap();
        app.join(
            "m2".to_string(),
            BTreeMap::new(),
            Some("192.168.139.108".to_string()),
            Some("2001:db8::10".to_string()),
        )
        .await
        .unwrap();
        assert!(app.is_in_cluster_source("10.1.0.5".parse().unwrap()).await);
        assert!(app.is_in_cluster_source("10.2.0.5".parse().unwrap()).await);
        assert!(
            app.is_in_cluster_source("192.168.139.108".parse().unwrap())
                .await
        );
        // IPv6 cluster subnets and reported IPv6 LAN addresses are in-cluster too.
        assert!(app.is_in_cluster_source("fe00:1::5".parse().unwrap()).await);
        assert!(
            app.is_in_cluster_source("fe00:2::10".parse().unwrap())
                .await
        );
        assert!(
            app.is_in_cluster_source("2001:db8::10".parse().unwrap())
                .await
        );
        assert!(!app.is_in_cluster_source("fe00:3::5".parse().unwrap()).await);
        assert!(!app.is_in_cluster_source("fe00::10".parse().unwrap()).await);
        assert!(!app.is_in_cluster_source("127.0.0.1".parse().unwrap()).await);
        assert!(
            !app.is_in_cluster_source("192.168.139.50".parse().unwrap())
                .await
        );
    }

    #[tokio::test]
    async fn only_a_machines_own_subnet_is_in_cluster() {
        let path = std::env::temp_dir().join(format!(
            "roddare-coord-subnet-test-{}.json",
            std::process::id()
        ));
        let app = CoordinatorAppService::new(path, DesiredState::default(), "m1".to_string());
        for n in 1..=10 {
            app.join(format!("m{n}"), BTreeMap::new(), None, None)
                .await
                .unwrap();
        }
        let trusted = async |addr: &str| app.is_in_cluster_source(addr.parse().unwrap()).await;
        assert!(trusted("10.10.0.2").await);
        assert!(trusted("fe00:10::2").await);
        // The rest of 10.1.0.0/16 and fe00:1::/32 may be the operator's own LAN.
        assert!(!trusted("10.1.5.2").await);
        assert!(!trusted("fe00:1:0:5::2").await);
        // The hextet 0xa is not Machine 10, and 0x16 is nobody.
        assert!(!trusted("fe00:a::2").await);
        assert!(!trusted("fe00:16::2").await);
    }

    #[tokio::test]
    async fn the_local_keeper_key_works_without_any_access_key_and_is_never_saved() {
        let path = std::env::temp_dir().join(format!(
            "roddare-coord-local-key-test-{}.json",
            std::process::id()
        ));
        let app =
            CoordinatorAppService::new(path.clone(), DesiredState::default(), "m1".to_string());
        let key = app.issue_local_keeper_key().unwrap();
        assert!(app.verify_access_key(&key).await);
        assert!(!app.verify_access_key("something else").await);
        app.join("m1".to_string(), BTreeMap::new(), None, None)
            .await
            .unwrap();
        let saved = crate::domain::load(&path).await.unwrap();
        assert!(saved.access_keys.is_empty());
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn a_reported_loopback_or_link_local_address_is_not_trusted() {
        let path = std::env::temp_dir().join(format!(
            "roddare-coord-loopback-test-{}.json",
            std::process::id()
        ));
        let app = CoordinatorAppService::new(path, DesiredState::default(), "m1".to_string());
        for (ipv4, ipv6) in [("127.0.0.1", "::1"), ("169.254.1.1", "fe80::1")] {
            let (v4, v6) = (Some(ipv4.to_string()), Some(ipv6.to_string()));
            app.join("m1".to_string(), BTreeMap::new(), v4.clone(), v6.clone())
                .await
                .unwrap();
            app.handle_heartbeat("m1".into(), BTreeMap::new(), vec![], v4, v6, vec![])
                .await
                .unwrap();
            assert!(!app.is_in_cluster_source(ipv4.parse().unwrap()).await);
            assert!(!app.is_in_cluster_source(ipv6.parse().unwrap()).await);
        }
    }

    #[tokio::test]
    async fn exec_requests_use_the_keeper_stream_and_stream_their_output() {
        use base64::Engine as _;

        let path = std::env::temp_dir().join(format!(
            "roddare-coord-exec-test-{}.json",
            std::process::id()
        ));
        let desired = DesiredState::default();
        let app = Arc::new(CoordinatorAppService::new(path, desired, "m1".to_string()));
        app.join("m1".to_string(), BTreeMap::new(), None, None)
            .await
            .unwrap();
        let spec = ServiceSpec {
            name: "web".to_string(),
            image: "nginx:alpine".to_string(),
            command: None,
            env: BTreeMap::new(),
            user: None,
            on: Some("m1".to_string()),
            constraints: Vec::new(),
            ports: Vec::new(),
            mounts: Vec::new(),
            files: Vec::new(),
            cap_add: Vec::new(),
        };
        app.create_service(spec).await.unwrap();

        let (stream_tx, mut stream_rx) = tokio::sync::mpsc::unbounded_channel();
        app.register_stream("m1".to_string(), stream_tx).await;

        let exec_app = app.clone();
        let waiter = tokio::spawn(async move {
            exec_app
                .exec_service(
                    "web".to_string(),
                    vec!["echo".to_string(), "hi".to_string()],
                )
                .await
                .unwrap()
        });

        let request = stream_rx.recv().await.expect("exec start on stream");
        let CoordinatorMessage::ExecStart {
            id,
            service,
            command,
            tty,
            interactive,
        } = request
        else {
            panic!("expected ExecStart, got {request:?}");
        };
        assert_eq!(service, "web");
        assert_eq!(command, vec!["echo", "hi"]);
        assert!(!tty);
        assert!(!interactive);

        app.handle_keeper_message(
            "m1",
            KeeperMessage::ExecOutput {
                id,
                stream: ExecOutputStream::Stdout,
                data: base64::engine::general_purpose::STANDARD.encode(b"hi\n"),
            },
        )
        .await;
        app.handle_keeper_message("m1", KeeperMessage::ExecFinished { id, exit_code: 0 })
            .await;
        let result = waiter.await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "hi\n");
        assert!(result.stderr.is_empty());
    }

    #[tokio::test]
    async fn log_requests_use_the_keeper_stream_and_tail_lines() {
        let path = std::env::temp_dir().join(format!(
            "roddare-coord-logs-test-{}.json",
            std::process::id()
        ));
        let app = Arc::new(CoordinatorAppService::new(
            path,
            DesiredState::default(),
            "m1".to_string(),
        ));
        app.join("m1".to_string(), BTreeMap::new(), None, None)
            .await
            .unwrap();
        let spec = ServiceSpec {
            name: "web".to_string(),
            image: "nginx:alpine".to_string(),
            command: None,
            env: BTreeMap::new(),
            user: None,
            on: Some("m1".to_string()),
            constraints: Vec::new(),
            ports: Vec::new(),
            mounts: Vec::new(),
            files: Vec::new(),
            cap_add: Vec::new(),
        };
        app.create_service(spec).await.unwrap();

        let (stream_tx, mut stream_rx) = tokio::sync::mpsc::unbounded_channel();
        app.register_stream("m1".to_string(), stream_tx).await;

        let logs_app = app.clone();
        let waiter = tokio::spawn(async move {
            logs_app
                .logs_service("web".to_string(), true, Some(2))
                .await
                .unwrap()
        });
        let request = stream_rx.recv().await.expect("logs request on stream");
        let CoordinatorMessage::LogsRequest {
            id,
            service,
            previous,
        } = request
        else {
            panic!("expected LogsRequest, got {request:?}");
        };
        assert_eq!(service, "web");
        assert!(previous);
        app.handle_keeper_message(
            "m1",
            KeeperMessage::LogsResult {
                id,
                logs: "one\ntwo\nthree\n".to_string(),
            },
        )
        .await;
        assert_eq!(waiter.await.unwrap(), "two\nthree\n");
    }

    #[tokio::test]
    async fn exec_stream_round_trips_stdin_output_tty_and_exit_code() {
        use base64::Engine as _;
        use roddare_sdk::{Client, ExecStreamKind};
        use std::time::Duration;

        let path = std::env::temp_dir().join(format!(
            "roddare-coord-exec-stream-test-{}.json",
            std::process::id()
        ));
        let app = Arc::new(CoordinatorAppService::new(
            path,
            DesiredState::default(),
            "m1".to_string(),
        ));
        app.join("m1".to_string(), BTreeMap::new(), None, None)
            .await
            .unwrap();
        let spec = ServiceSpec {
            name: "web".to_string(),
            image: "nginx:alpine".to_string(),
            command: None,
            env: BTreeMap::new(),
            user: None,
            on: Some("m1".to_string()),
            constraints: Vec::new(),
            ports: Vec::new(),
            mounts: Vec::new(),
            files: Vec::new(),
            cap_add: Vec::new(),
        };
        app.create_service(spec).await.unwrap();

        let (stream_tx, mut stream_rx) = tokio::sync::mpsc::unbounded_channel();
        app.register_stream("m1".to_string(), stream_tx).await;
        let keeper_app = app.clone();
        let keeper = tokio::spawn(async move {
            let request = stream_rx.recv().await.expect("ExecStart");
            let CoordinatorMessage::ExecStart {
                id,
                service,
                command,
                tty,
                interactive,
            } = request
            else {
                panic!("expected ExecStart, got {request:?}");
            };
            assert_eq!(service, "web");
            assert_eq!(command, vec!["cat"]);
            assert!(tty);
            assert!(interactive);
            let mut stdin = Vec::new();
            loop {
                match stream_rx.recv().await.expect("stdin or close") {
                    CoordinatorMessage::ExecStdin { id: got, data } => {
                        assert_eq!(got, id);
                        stdin.extend(
                            base64::engine::general_purpose::STANDARD
                                .decode(data.as_bytes())
                                .unwrap(),
                        );
                    }
                    CoordinatorMessage::ExecCloseStdin { id: got } => {
                        assert_eq!(got, id);
                        break;
                    }
                    other => panic!("unexpected message {other:?}"),
                }
            }
            assert_eq!(stdin, b"hello\n");
            keeper_app
                .handle_keeper_message(
                    "m1",
                    KeeperMessage::ExecOutput {
                        id,
                        stream: ExecOutputStream::Stdout,
                        data: base64::engine::general_purpose::STANDARD.encode(b"out"),
                    },
                )
                .await;
            keeper_app
                .handle_keeper_message("m1", KeeperMessage::ExecFinished { id, exit_code: 7 })
                .await;
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_app = app.clone();
        let server = tokio::spawn(async move {
            let make =
                router(server_app).into_make_service_with_connect_info::<std::net::SocketAddr>();
            let _ = axum::serve(listener, make).await;
        });

        let client =
            Client::at(&format!("http://{addr}")).access_key(app.issue_local_keeper_key().unwrap());
        let (stdin_tx, stdin_rx) = tokio::sync::mpsc::unbounded_channel();
        stdin_tx.send(b"hello\n".to_vec()).unwrap();
        drop(stdin_tx);
        let mut output = Vec::new();
        let exit_code = tokio::time::timeout(
            Duration::from_secs(5),
            client.service_exec_stream(
                "web",
                &["cat".to_string()],
                true,
                stdin_rx,
                |kind, data| {
                    if kind == ExecStreamKind::Stdout {
                        output.extend(data);
                    }
                },
            ),
        )
        .await
        .expect("exec stream timed out")
        .unwrap();
        assert_eq!(exit_code, 7);
        assert_eq!(output, b"out");
        keeper.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn heartbeat_dns_entries_include_the_reserved_coordinator_name() {
        let path = std::env::temp_dir().join(format!(
            "roddare-coord-dns-test-{}.json",
            std::process::id()
        ));
        let desired = DesiredState::default();
        let app = CoordinatorAppService::new(path, desired, "m1".to_string());
        app.join("m1".to_string(), BTreeMap::new(), None, None)
            .await
            .unwrap();
        let reply = app
            .handle_heartbeat(
                "m1".to_string(),
                BTreeMap::new(),
                Vec::new(),
                None,
                Some("fe00::1".to_string()),
                Vec::new(),
            )
            .await
            .unwrap()
            .unwrap();
        let entry = reply
            .dns_entries
            .iter()
            .find(|e| e.name == COORDINATOR_NAME)
            .expect("coordinator entry");
        assert_eq!(entry.ipv4, "10.1.0.1");
        assert_eq!(entry.ipv6.as_deref(), Some("fe00:1::1"));
    }

    #[tokio::test]
    async fn a_removed_volume_is_handed_to_its_keeper_until_it_confirms() {
        let path = std::env::temp_dir().join(format!(
            "roddare-coord-removed-volume-test-{}.json",
            std::process::id()
        ));
        let app =
            CoordinatorAppService::new(path.clone(), DesiredState::default(), "m1".to_string());
        app.join("m1".to_string(), BTreeMap::new(), None, None)
            .await
            .unwrap();
        app.create_volume("data".to_string(), "m1".to_string())
            .await
            .unwrap();
        app.delete_volume("data".to_string()).await.unwrap();

        // The removal survives a Coordinator restart: it is on disk.
        let app = CoordinatorAppService::new(
            path.clone(),
            crate::domain::load(&path).await.unwrap(),
            "m1".to_string(),
        );
        let heartbeat = async |deleted: Vec<String>| {
            app.handle_heartbeat("m1".into(), BTreeMap::new(), vec![], None, None, deleted)
                .await
                .unwrap()
                .unwrap()
        };
        for _ in 0..2 {
            let reply = heartbeat(vec![]).await;
            assert!(reply.volumes.is_empty());
            assert_eq!(reply.removed_volumes, ["data"]);
        }
        assert!(
            heartbeat(vec!["data".into()])
                .await
                .removed_volumes
                .is_empty()
        );
        let saved = crate::domain::load(&path).await.unwrap();
        assert!(saved.removed_volumes.is_empty());
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn a_declaration_file_previews_applies_exports_and_deletes() {
        let path = std::env::temp_dir().join(format!(
            "roddare-coord-declarations-test-{}.json",
            std::process::id()
        ));
        let app = CoordinatorAppService::new(path, DesiredState::default(), "m1".to_string());
        app.join("m1".to_string(), BTreeMap::new(), None, None)
            .await
            .unwrap();

        let file = b"kind: volume\nname: data\nmachine: m1\n---\nkind: service\nname: web\nimage: nginx:alpine\n";
        let declarations = parse_declarations(file).unwrap();

        // A dry run says what would be added and changes nothing.
        let preview = app
            .apply_declarations(declarations.clone(), true)
            .await
            .unwrap();
        assert_eq!(preview.add, vec!["service/web", "volume/data"]);
        assert!(app.list_services().await.is_empty());

        let applied = app
            .apply_declarations(declarations.clone(), false)
            .await
            .unwrap();
        assert_eq!(applied, preview);

        // The export is the same kind of file and carries both objects.
        let exported = app.export_desired_state().await.unwrap();
        let mut labels: Vec<String> = parse_declarations(exported.as_bytes())
            .unwrap()
            .iter()
            .map(|d| d.label())
            .collect();
        labels.sort();
        assert_eq!(labels, vec!["service/web", "volume/data"], "{exported}");

        app.delete_declarations(declarations).await.unwrap();
        assert!(app.list_services().await.is_empty());
        assert!(app.list_volumes().await.is_empty());
    }
}
