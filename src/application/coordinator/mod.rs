//! The application layer: the Coordinator role's application service. It
//! owns the two states (Desired, persisted; observed, in memory),
//! orchestrates the domain operations over them, and serves them over
//! HTTP/JSON.
//!
//! The **Coordinator** of `CONTEXT.md` is a domain concept: the Desired state
//! plus the rules over it, which live in `domain/coordinator/`. This struct is its
//! runtime host — an application service in the DDD sense: a thin layer that
//! manages concurrency and persistence around those domain objects and
//! contains no business rules of its own.
//!
//! Every method follows the same shape: call a domain operation on
//! [`DesiredState`] or [`ObservedState`] and project the result into a view.
//! Whatever an operator changes in the Desired state goes through
//! [`CoordinatorAppService::change`], which places and persists. All cluster
//! rules live in `domain/coordinator/`; nothing here decides anything.
//!
//! The command line is only a client of this API, so everything it does is
//! available programmatically from day one. Lock discipline: always take
//! `desired` before `observed`, never the reverse.
//!
//! Submodules:
//! - [`http`]: the HTTP/JSON API over the application service.
//! - [`state_file`]: the Desired state on disk.
//! - [`streams`]: the streams Keepers hold open, and the commands and log reads
//!   that travel over them. It knows Machines, not the two states.

mod http;
pub mod state_file;
mod streams;

pub use http::router;

use crate::domain::coordinator::{
    self, AccessKeyHash, DesiredState, ObservedState, Refusal, ReservedPort, ServiceStatus,
};
use crate::domain::{DnsEntry, InstanceReport, PortProtocol, RoutingPeer, ServiceSpec};
use crate::infra::network;
use crate::infra::random::random_token;
use anyhow::Result;
use roddare_sdk::{
    AccessKeyCreated, AccessKeyView, COORDINATOR_NAME, Declaration, DeclarationDiff, ExecResult,
    MachineView, SecretView, ServiceStateView, ServiceView, VolumeState, VolumeView,
    render_declarations,
};
use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;
use streams::{ExecEvent, KeeperStreams};
use tokio::sync::mpsc::UnboundedReceiver;

pub type CoordinatorAppServiceRef = Arc<CoordinatorAppService>;

/// Why an operation did not happen: the cluster refused it, or something broke.
#[derive(Debug)]
pub enum AppError {
    Refused(Refusal),
    Internal(anyhow::Error),
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppError::Refused(refusal) => write!(f, "{refusal}"),
            AppError::Internal(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for AppError {}

impl From<Refusal> for AppError {
    fn from(refusal: Refusal) -> Self {
        AppError::Refused(refusal)
    }
}

impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        AppError::Internal(e)
    }
}

pub struct CoordinatorAppService {
    state_path: PathBuf,
    /// The Machine this Coordinator runs on: its bridge gateway is advertised
    /// as the reserved cluster-internal name (ADR 0008).
    own_machine: String,
    /// The port of `own_machine` this Coordinator listens on. Forwarding it to a
    /// Service would cut off every Keeper.
    reserved_port: ReservedPort,
    /// The Desired state. Persisted on every change (ADR 0003).
    desired: tokio::sync::Mutex<DesiredState>,
    /// What Keepers report. In memory only; rebuilt from heartbeats after a
    /// Coordinator restart (ADR 0003).
    observed: tokio::sync::Mutex<ObservedState>,
    /// The stream each Machine's Keeper opened, and what was asked over it.
    streams: KeeperStreams,
    /// The hash of the key the Keeper in this process uses, if one was issued.
    local_keeper_key: OnceLock<AccessKeyHash>,
}

impl CoordinatorAppService {
    pub fn new(
        state_path: PathBuf,
        mut desired: DesiredState,
        own_machine: String,
        listen_port: u16,
    ) -> Self {
        let reserved_port = ReservedPort {
            machine: own_machine.clone(),
            port: listen_port,
            protocol: PortProtocol::Tcp,
        };
        desired.withdraw_from_reserved_port(&reserved_port);
        CoordinatorAppService {
            state_path,
            own_machine,
            reserved_port,
            desired: tokio::sync::Mutex::new(desired),
            observed: tokio::sync::Mutex::new(ObservedState::default()),
            streams: KeeperStreams::default(),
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
        in_a_subnet || observed.has_lan_address(addr)
    }

    /// Issue the key the Keeper in this process authenticates with. It connects
    /// over loopback, which is outside the cluster (ADR 0008), and must keep
    /// working whichever Access keys the operator revokes. In memory only.
    pub fn issue_local_keeper_key(&self) -> Result<String> {
        let secret = random_token()?;
        self.local_keeper_key
            .set(AccessKeyHash::of(&secret))
            .map_err(|_| anyhow::anyhow!("the local Keeper already has a key"))?;
        Ok(secret)
    }

    /// Whether `secret` matches a stored Access key or the local Keeper's key.
    pub async fn verify_access_key(&self, secret: &str) -> bool {
        if self
            .local_keeper_key
            .get()
            .is_some_and(|hash| hash.matches(secret))
        {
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
            .map(|a| a.to_string())
    }

    /// This Machine's IPv6 LAN address, once its Keeper has reported it.
    pub async fn own_lan_ipv6(&self) -> Option<String> {
        self.observed
            .lock()
            .await
            .lan_ipv6_of(&self.own_machine)
            .map(|a| a.to_string())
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
    pub async fn create_access_key(&self, name: String) -> Result<AccessKeyCreated, AppError> {
        let key = random_token()?;
        self.change(|desired| desired.create_access_key(name.clone(), &key))
            .await?;
        Ok(AccessKeyCreated { name, key })
    }

    /// Revoke an Access key immediately.
    pub async fn revoke_access_key(&self, name: String) -> Result<(), AppError> {
        self.change(|desired| desired.revoke_access_key(&name))
            .await
    }

    // ---- Orchestration ------------------------------------------------------

    /// Carry out one operation on the Desired state, as a whole: refused, or
    /// impossible to save, it changes nothing. Any change can make a waiting
    /// Service placeable — a port is freed, a label or a Secret appears — so
    /// placement always follows.
    async fn change<T>(
        &self,
        operation: impl FnOnce(&mut DesiredState) -> Result<T, Refusal>,
    ) -> Result<T, AppError> {
        let mut desired = self.desired.lock().await;
        let live = self.observed.lock().await.live_machines(SystemTime::now());
        let mut working = desired.clone();
        let result = operation(&mut working)?;
        coordinator::place_unassigned_services(&mut working, &live, &self.reserved_port);
        self.save(&working).await?;
        *desired = working;
        Ok(result)
    }

    /// A Keeper joins under its Machine name (domain: `join_machine`). A new
    /// Machine takes waiting Services from its first heartbeat on. The Keeper's
    /// LAN address is recorded so its later heartbeats count as in-cluster.
    pub async fn join(
        &self,
        name: String,
        labels: BTreeMap<String, String>,
        lan_ipv4: Option<String>,
        lan_ipv6: Option<String>,
    ) -> Result<(), AppError> {
        self.change(|desired| desired.join_machine(name.clone(), labels))
            .await?;
        self.observed
            .lock()
            .await
            .record_lan_addresses(name, lan_ipv4, lan_ipv6);
        Ok(())
    }

    /// Record what a Machine's Keeper reports and hand back its full assignment,
    /// the cluster-wide DNS mapping (ADR 0001) and the routing facts it needs to
    /// reach other Machines (ADR 0006). Returns `None` if the Machine has not
    /// joined. Services that waited for this Machine to be heard from are placed.
    /// If the Desired state cannot be saved it stays as it was, so the next
    /// heartbeat tries again.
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
        let mut working = desired.clone();
        if !working.merge_detected_labels(&name, labels) {
            return Ok(None);
        }
        let now = SystemTime::now();
        let mut observed = self.observed.lock().await;
        observed.record_heartbeat(name.clone(), instances, lan_ipv4, lan_ipv6, now);
        let deleted = working.confirm_volume_deletions(&name, &deleted_volumes);
        let placed = coordinator::place_unassigned_services(
            &mut working,
            &observed.live_machines(now),
            &self.reserved_port,
        );
        if deleted || placed {
            self.save(&working).await?;
        }
        *desired = working;
        let services = desired.services_assigned_to(&name);
        let subnet_index = desired.machines.get(&name).and_then(|m| m.subnet_index);
        // The Volumes whose data lives on this Machine, and the ones whose data
        // its Keeper is to delete.
        let volumes = desired.volume_names_on(&name, VolumeState::Active);
        let removed_volumes = desired.volume_names_on(&name, VolumeState::Deleting);

        let mut dns_entries = coordinator::dns_entries(&desired, &observed);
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
        let peers = coordinator::routing_peers(&desired, &observed, &name);
        Ok(Some(HeartbeatReply {
            services,
            dns_entries,
            subnet_index,
            peers,
            volumes,
            removed_volumes,
            unreported_services: coordinator::unreported_services(&desired, &observed),
            unreported_subnets: coordinator::unreported_subnets(&desired, &observed, &name),
        }))
    }

    /// Whether a Machine has joined the cluster.
    async fn has_machine(&self, name: &str) -> bool {
        self.desired.lock().await.machines.contains_key(name)
    }

    /// The Machine a Service is assigned to.
    async fn machine_of(&self, name: &str) -> Result<String, Refusal> {
        let desired = self.desired.lock().await;
        let service = desired
            .services
            .get(name)
            .ok_or_else(|| Refusal::not_found("service", name))?;
        service.machine.clone().ok_or_else(|| {
            Refusal::Conflict(format!("service '{name}' is not assigned to a Machine"))
        })
    }

    /// Start a command in the Instance of Service `name`: the id to address it
    /// by, and the events its Keeper streams back.
    async fn start_exec(
        &self,
        name: &str,
        command: Vec<String>,
        tty: bool,
        interactive: bool,
    ) -> Result<(u64, UnboundedReceiver<ExecEvent>), AppError> {
        if command.is_empty() {
            return Err(Refusal::Invalid("command must not be empty".to_string()).into());
        }
        let machine = self.machine_of(name).await?;
        let started = self
            .streams
            .start_exec(&machine, name, command, tty, interactive);
        Ok(started.await?)
    }

    /// Run a one-shot command for the Instance of Service `name` and wait for
    /// its Keeper to report the outcome.
    pub async fn exec_service(
        &self,
        name: String,
        command: Vec<String>,
    ) -> Result<ExecResult, AppError> {
        let (_id, events) = self.start_exec(&name, command, false, false).await?;
        Ok(streams::collect_exec(events).await?)
    }

    /// Read the logs of Service `name` from the Machine running it. `previous`
    /// selects the Instance before the current one; `tail` keeps only the last N
    /// lines.
    pub async fn logs_service(
        &self,
        name: String,
        previous: bool,
        tail: Option<usize>,
    ) -> Result<String, AppError> {
        let machine = self.machine_of(&name).await?;
        let logs = self.streams.read_logs(&machine, &name, previous).await?;
        Ok(tail_lines(&logs, tail))
    }

    /// Add or remove operator-set labels on a Machine (domain:
    /// `apply_label_changes`).
    pub async fn update_labels(
        &self,
        name: String,
        add: BTreeMap<String, String>,
        remove: Vec<String>,
    ) -> Result<(), AppError> {
        self.change(|desired| desired.apply_label_changes(&name, add, remove))
            .await
    }

    /// Declare a Service (domain: `create_service`). A duplicate name is
    /// rejected (story 19).
    pub async fn create_service(&self, spec: ServiceSpec) -> Result<ServiceView, AppError> {
        let name = spec.name.clone();
        self.change(|desired| desired.create_service(spec, &self.reserved_port))
            .await?;
        self.get_service(name).await
    }

    /// Replace the declaration of the Service `spec` names (domain:
    /// `update_service`). Its Instance is replaced with a brief interruption
    /// (story 20).
    pub async fn update_service(&self, spec: ServiceSpec) -> Result<ServiceView, AppError> {
        let name = spec.name.clone();
        self.change(|desired| desired.update_service(spec, &self.reserved_port))
            .await?;
        self.get_service(name).await
    }

    /// Remove a Service (domain: `delete_service`). Its Instance is removed by
    /// its Keeper at the next heartbeat. Its Volumes are untouched.
    pub async fn delete_service(&self, name: String) -> Result<(), AppError> {
        self.change(|desired| desired.delete_service(&name)).await
    }

    /// Declare a Volume on a Machine (domain: `create_volume`).
    pub async fn create_volume(
        &self,
        name: String,
        machine: String,
    ) -> Result<VolumeView, AppError> {
        self.change(|desired| {
            desired.create_volume(name.clone(), machine)?;
            Ok(volume_view(&name, desired))
        })
        .await
    }

    /// Remove a Volume (domain: `delete_volume`). It is listed as being deleted
    /// until its Keeper has deleted the data.
    pub async fn delete_volume(&self, name: String) -> Result<(), AppError> {
        self.change(|desired| desired.delete_volume(&name)).await
    }

    /// Submit a declaration file (PRD 0007). A dry run applies it to a copy and
    /// returns what would be added and changed, persisting nothing.
    pub async fn apply_declarations(
        &self,
        declarations: Vec<Declaration>,
        dry_run: bool,
    ) -> Result<DeclarationDiff, AppError> {
        if dry_run {
            let mut preview = self.desired.lock().await.clone();
            return Ok(preview.apply_declarations(declarations, &self.reserved_port)?);
        }
        self.change(|desired| desired.apply_declarations(declarations, &self.reserved_port))
            .await
    }

    /// Remove what a declaration file names (PRD 0007).
    pub async fn delete_declarations(
        &self,
        declarations: Vec<Declaration>,
    ) -> Result<(), AppError> {
        self.change(|desired| desired.delete_declarations(declarations))
            .await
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
            .map(|name| volume_view(name, &desired))
            .collect()
    }

    /// Every Secret by name, never its value.
    pub async fn list_secrets(&self) -> Vec<SecretView> {
        let desired = self.desired.lock().await;
        desired
            .secrets
            .keys()
            .map(|name| secret_view(name, &desired))
            .collect()
    }

    /// One Secret's metadata, never its value.
    pub async fn get_secret(&self, name: String) -> Result<SecretView, AppError> {
        let desired = self.desired.lock().await;
        if !desired.secrets.contains_key(&name) {
            return Err(Refusal::not_found("secret", &name).into());
        }
        Ok(secret_view(&name, &desired))
    }

    /// Create a Secret. A duplicate name is rejected.
    pub async fn create_secret(&self, name: String, value: String) -> Result<SecretView, AppError> {
        self.change(|desired| {
            desired.create_secret(name.clone(), value)?;
            Ok(secret_view(&name, desired))
        })
        .await
    }

    /// Replace a Secret's value. Referencing Services are restarted by their
    /// Keepers because their resolved spec changes on the next heartbeat.
    pub async fn update_secret(&self, name: String, value: String) -> Result<SecretView, AppError> {
        self.change(|desired| {
            desired.update_secret(&name, value)?;
            Ok(secret_view(&name, desired))
        })
        .await
    }

    /// Remove a Secret. Services that referenced it wait until it is created
    /// again.
    pub async fn delete_secret(&self, name: String) -> Result<(), AppError> {
        self.change(|desired| desired.delete_secret(&name)).await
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
    pub async fn get_service(&self, name: String) -> Result<ServiceView, AppError> {
        let desired = self.desired.lock().await;
        if !desired.services.contains_key(&name) {
            return Err(Refusal::not_found("service", &name).into());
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
                lan_ipv4: observed.lan_ipv4_of(name).map(|a| a.to_string()),
                lan_ipv6: observed.lan_ipv6_of(name).map(|a| a.to_string()),
            })
            .collect()
    }

    // ---- Internals ---------------------------------------------------------

    /// Persist the Desired state. The caller must hold the `desired` lock.
    async fn save(&self, desired: &DesiredState) -> Result<()> {
        state_file::save(&self.state_path, desired).await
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
        let state = match coordinator::service_status(
            desired,
            observed,
            &self.reserved_port,
            name,
            SystemTime::now(),
        ) {
            Some(ServiceStatus::Waiting { reason }) => ServiceStateView::Waiting { reason },
            Some(ServiceStatus::Unknown) => ServiceStateView::Unknown,
            Some(ServiceStatus::Starting) => ServiceStateView::Starting,
            Some(ServiceStatus::Pulling) => ServiceStateView::Pulling,
            Some(ServiceStatus::Running) => ServiceStateView::Running,
            Some(ServiceStatus::Restarting { .. }) => ServiceStateView::Restarting {
                last_exit_reason: coordinator::last_exit_reason(desired, observed, name),
            },
            None => ServiceStateView::Starting, // unreachable: name comes from the state
        };
        // The count outlives the exit: it stays visible while the Instance runs.
        let restarts = coordinator::restart_count(desired, observed, name).unwrap_or(0);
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
            last_exit_reason: coordinator::last_exit_reason(desired, observed, name),
        }
    }
}

/// Project one Volume into what `volume ls` shows.
fn volume_view(name: &str, desired: &DesiredState) -> VolumeView {
    VolumeView {
        name: name.to_string(),
        machine: desired.volumes[name].machine.clone(),
        users: desired.volume_users(name),
        state: desired.volumes[name].state,
    }
}

/// Project one Secret into what `secret ls` shows: its name and users, never its
/// value.
fn secret_view(name: &str, desired: &DesiredState) -> SecretView {
    SecretView {
        name: name.to_string(),
        users: desired.secret_users(name),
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
    /// What this reply leaves out only because this Coordinator has not heard of
    /// it yet: Services missing from `dns_entries`, subnets missing from `peers`.
    pub unreported_services: Vec<String>,
    pub unreported_subnets: Vec<u8>,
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

#[cfg(test)]
mod tests;
