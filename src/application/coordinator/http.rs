//! The Coordinator's HTTP/JSON API. Thin adapters: parse the request, call the
//! application service, wrap the result.

use super::streams::ExecEvent;
use super::{AppError, CoordinatorAppServiceRef};
use crate::application::keeper::{
    CoordinatorMessage, ExecOutputStream, HeartbeatRequest, HeartbeatResponse, JoinRequest,
    KeeperMessage,
};
use crate::domain::{Refusal, ServiceSpec};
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
    AccessKeyRequest, AccessKeyView, DeclarationDiff, ErrorResponse, ExecRequest, ExecResult,
    ExecStreamMessage, LabelsRequest, MachineView, SecretRequest, SecretView, ServiceView,
    VolumeRequest, VolumeView, parse_declarations,
};
use std::net::SocketAddr;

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

impl From<AppError> for ApiError {
    fn from(e: AppError) -> Self {
        let status = match &e {
            AppError::Refused(Refusal::Invalid(_)) => StatusCode::BAD_REQUEST,
            AppError::Refused(Refusal::NotFound(_)) => StatusCode::NOT_FOUND,
            AppError::Refused(Refusal::Conflict(_)) => StatusCode::CONFLICT,
            AppError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ApiError::new(status, e.to_string())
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
        unreported_services: reply.unreported_services,
        unreported_subnets: reply.unreported_subnets,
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
    let connection_id = c.streams.register(name.clone(), tx.clone()).await;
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
                    Ok(message) => app.streams.handle(&machine, message).await,
                    Err(e) => {
                        eprintln!("roddare: bad Keeper stream message from {machine}: {e}")
                    }
                }
            }
        }
        if !buffer.is_empty()
            && let Ok(message) = serde_json::from_slice::<KeeperMessage>(&buffer)
        {
            app.streams.handle(&machine, message).await;
        }
        app.streams.unregister(&machine, connection_id).await;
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

/// Add or remove operator-set labels. `os` and `arch` are detected by the Keeper
/// and cannot be set by hand.
async fn update_labels(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(req): Json<LabelsRequest>,
) -> Result<StatusCode, ApiError> {
    c.update_labels(name, req.add, req.remove).await?;
    Ok(StatusCode::OK)
}

async fn list_services(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<ServiceView>> {
    Json(c.list_services().await)
}

async fn get_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<Json<ServiceView>, ApiError> {
    Ok(Json(c.get_service(name).await?))
}

/// Create a Service. A duplicate name is rejected (story 19); updating an
/// existing Service goes through `PUT /services/{name}`.
async fn create_service(
    State(c): State<CoordinatorAppServiceRef>,
    Json(spec): Json<ServiceSpec>,
) -> Result<impl IntoResponse, ApiError> {
    Ok((StatusCode::CREATED, Json(c.create_service(spec).await?)))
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
    let logs = c.logs_service(name, query.previous, query.tail).await?;
    Response::builder()
        .header(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )
        .body(axum::body::Body::from(logs))
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// Run a one-off command inside a Service's Instance. Non-interactive: returns
/// the command's exit code and captured output.
async fn exec_service(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(req): Json<ExecRequest>,
) -> Result<Json<ExecResult>, ApiError> {
    Ok(Json(c.exec_service(name, req.command).await?))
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
            let _ = app.streams.send_exec_stdin(id, buffer.clone()).await;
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
                                let _ = app.streams.send_exec_stdin(id, bytes.to_vec()).await;
                            }
                        }
                        _ => {
                            body_done = true;
                            app.streams.close_exec_stdin(id).await;
                        }
                    }
                }
            }
        }
        if !finished {
            app.streams.cancel_exec(id).await;
        }
        if !body_done {
            app.streams.close_exec_stdin(id).await;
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
    let view = c.create_volume(req.name, req.machine).await?;
    Ok((StatusCode::CREATED, Json(view)))
}

/// Remove a Volume (story 43). A Volume still mounted by a Service is refused:
/// the data loss would be invisible to that Service.
async fn delete_volume(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    c.delete_volume(name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_secrets(State(c): State<CoordinatorAppServiceRef>) -> Json<Vec<SecretView>> {
    Json(c.list_secrets().await)
}

async fn get_secret(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<Json<SecretView>, ApiError> {
    Ok(Json(c.get_secret(name).await?))
}

async fn create_secret(
    State(c): State<CoordinatorAppServiceRef>,
    Json(req): Json<SecretRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if req.name.trim().is_empty() {
        return Err(ApiError::bad_request("secret name must not be empty"));
    }
    let view = c.create_secret(req.name, req.value).await?;
    Ok((StatusCode::CREATED, Json(view)))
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
    Ok(Json(c.update_secret(name, req.value).await?))
}

async fn delete_secret(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    c.delete_secret(name).await?;
    Ok(StatusCode::NO_CONTENT)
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
    Ok(Json(
        c.apply_declarations(declarations, query.dry_run).await?,
    ))
}

/// Remove what a declaration file names.
async fn delete_declarations(
    State(c): State<CoordinatorAppServiceRef>,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let declarations = parse_declarations(&body).map_err(ApiError::bad_request)?;
    c.delete_declarations(declarations).await?;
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
    Ok((
        StatusCode::CREATED,
        Json(c.create_access_key(req.name).await?),
    ))
}

async fn revoke_key(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    c.revoke_access_key(name).await?;
    Ok(StatusCode::NO_CONTENT)
}
