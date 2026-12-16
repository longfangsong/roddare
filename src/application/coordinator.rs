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

use super::keeper::{HeartbeatRequest, HeartbeatResponse, JoinRequest};
use crate::domain::{self, DesiredState, LabelChangeError, ObservedState, ServiceStatus};
use crate::domain::{
    DnsEntry, InstanceReport, LabelConstraint, MachinePort, Mount, RoutingPeer, ServiceSpec,
};
use anyhow::Result;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

pub type CoordinatorAppServiceRef = Arc<CoordinatorAppService>;

pub struct CoordinatorAppService {
    state_path: PathBuf,
    /// The Desired state. Persisted on every change (ADR 0003).
    desired: tokio::sync::Mutex<DesiredState>,
    /// What Keepers report. In memory only; rebuilt from heartbeats after a
    /// Coordinator restart (ADR 0003).
    observed: tokio::sync::Mutex<ObservedState>,
}

impl CoordinatorAppService {
    pub fn new(state_path: PathBuf, desired: DesiredState) -> Self {
        CoordinatorAppService {
            state_path,
            desired: tokio::sync::Mutex::new(desired),
            observed: tokio::sync::Mutex::new(ObservedState::default()),
        }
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
    /// or relabelled Machine may make waiting Services placeable.
    pub async fn join(&self, name: String, labels: BTreeMap<String, String>) -> Result<()> {
        let mut desired = self.desired.lock().await;
        desired.join_machine(name, labels);
        domain::place_unassigned_services(&mut desired);
        self.save(&desired).await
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
        lan_ip: Option<String>,
    ) -> Result<Option<HeartbeatReply>> {
        let mut desired = self.desired.lock().await;
        if !desired.merge_detected_labels(&name, labels) {
            return Ok(None);
        }
        let services = desired.services_assigned_to(&name);
        let subnet_index = desired.machines.get(&name).and_then(|m| m.subnet_index);
        // The Volumes whose data lives on this Machine: its Keeper keeps a
        // directory for each and deletes the ones that stop being declared.
        let volumes = desired.volume_names_on(&name);

        let now = SystemTime::now();
        let mut observed = self.observed.lock().await;
        observed.record_heartbeat(name.clone(), instances, lan_ip, now);
        let dns_entries = domain::dns_entries(&desired, &observed);
        // Peers are computed after recording this heartbeat so a Machine that has
        // just reported its LAN address becomes a route target immediately.
        let peers = domain::routing_peers(&desired, &observed, &name);
        Ok(Some(HeartbeatReply {
            services,
            dns_entries,
            subnet_index,
            peers,
            volumes,
        }))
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
            Some(ServiceStatus::Restarting { last_exit_code }) => {
                ServiceStateView::Restarting { last_exit_code }
            }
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
            machine: desired.services[name].machine.clone(),
            state,
            restarts,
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
}

// ---- Operator API models (command line -> Coordinator) ---------------------
// The read/write shapes of the HTTP API. `service ls` and friends are views
// over the two states, computed here; nothing outside this boundary sees them.

/// What `service ls` shows for one Service.
#[derive(Debug, Serialize, Deserialize)]
pub struct ServiceView {
    pub name: String,
    pub image: String,
    pub command: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    /// Overrides the image's `User`: `uid`, `name`, `uid:gid` or `name:group`.
    #[serde(default)]
    pub user: Option<String>,
    pub on: Option<String>,
    pub constraints: Vec<LabelConstraint>,
    /// Machine ports: ports on the Machine running the Service, forwarded to
    /// its Instance (PRD 0002).
    pub ports: Vec<MachinePort>,
    /// Volumes mounted into the Instance. A Service mounting one is pinned to
    /// that Volume's Machine.
    #[serde(default)]
    pub mounts: Vec<Mount>,
    /// The Machine this Service is assigned to.
    pub machine: Option<String>,
    pub state: ServiceStateView,
    /// Restarts performed by the Keeper for the current Instance.
    pub restarts: u32,
}

/// What `volume ls` shows for one Volume.
#[derive(Debug, Serialize, Deserialize)]
pub struct VolumeView {
    pub name: String,
    /// The Machine whose disk holds the data.
    pub machine: String,
    /// Names of the Services that mount it.
    pub users: Vec<String>,
}

/// A Volume to declare: its name and the Machine it lives on.
#[derive(Debug, Serialize, Deserialize)]
pub struct VolumeRequest {
    pub name: String,
    pub machine: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ServiceStateView {
    Waiting { reason: String },
    Starting,
    Pulling,
    Running,
    Restarting { last_exit_code: Option<i64> },
}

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
}

/// What `machine ls` shows for one Machine.
#[derive(Debug, Serialize, Deserialize)]
pub struct MachineView {
    pub name: String,
    pub labels: BTreeMap<String, String>,
    /// Seconds since the last heartbeat, computed by the Coordinator.
    pub heartbeat_age_secs: Option<u64>,
    pub stale: bool,
    /// Names of Services assigned to this Machine.
    pub services: Vec<String>,
    /// The Machine's slice of the cluster subnet space: its Instances live on
    /// `10.<subnet_index>.0/24` (ADR 0006).
    pub subnet_index: Option<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LabelsRequest {
    #[serde(default)]
    pub add: BTreeMap<String, String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
}

// ---- HTTP layer -------------------------------------------------------------
// Thin adapters: parse the request, call an application service method,
// wrap the result. All cluster logic lives in `domain.rs`.

pub fn router(coord: CoordinatorAppServiceRef) -> Router {
    Router::new()
        .route("/api/v1/join", post(join))
        .route("/api/v1/machines", get(list_machines))
        .route("/api/v1/machines/{name}/heartbeat", post(handle_heartbeat))
        .route("/api/v1/machines/{name}/labels", post(update_labels))
        .route("/api/v1/services", get(list_services).post(create_service))
        .route(
            "/api/v1/services/{name}",
            get(get_service).put(update_service).delete(delete_service),
        )
        .route("/api/v1/volumes", get(list_volumes).post(create_volume))
        .route("/api/v1/volumes/{name}", delete(delete_volume))
        .with_state(coord)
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
    c.join(req.name, req.labels).await?;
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
        .handle_heartbeat(name, req.labels, req.instances, req.lan_ip)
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
    }))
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
