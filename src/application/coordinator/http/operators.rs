//! What operators and their tools ask of the Coordinator, over the shapes of
//! `roddare_sdk`.

use super::{ApiError, ndjson_response};
use crate::application::coordinator::{CoordinatorAppServiceRef, exec_session};
use crate::domain::{ForwardingPlan, ServiceSpec};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use bytes::Bytes;
use roddare_sdk::{
    AccessKeyRequest, AccessKeyView, DeclarationDiff, ExecRequest, ExecResult, LabelsRequest,
    MachineView, SecretRequest, SecretView, ServiceView, VolumeRequest, VolumeView,
    parse_declarations,
};

pub(super) fn routes() -> Router<CoordinatorAppServiceRef> {
    Router::new()
        .route("/api/v1/machines", get(list_machines))
        .route("/api/v1/machines/{name}/labels", post(update_labels))
        .route("/api/v1/services", get(list_services).post(create_service))
        .route(
            "/api/v1/services/{name}",
            get(get_service).put(update_service).delete(delete_service),
        )
        .route(
            "/api/v1/services/{name}/forwarding",
            axum::routing::put(set_service_forwarding).delete(clear_service_forwarding),
        )
        .route(
            "/api/v1/forwarding",
            axum::routing::put(set_own_forwarding).delete(clear_own_forwarding),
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
}

/// Replace a Service's forwarding plan. Called by the Service itself, the
/// Service is whoever owns the source address.
async fn set_own_forwarding(
    State(c): State<CoordinatorAppServiceRef>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Json(plan): Json<ForwardingPlan>,
) -> Result<StatusCode, ApiError> {
    let service = c
        .service_at(addr.ip())
        .await
        .ok_or_else(|| ApiError::bad_request("request does not come from a Service Instance"))?;
    c.set_forwarding(service, plan.forwards).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn clear_own_forwarding(
    State(c): State<CoordinatorAppServiceRef>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
) -> Result<StatusCode, ApiError> {
    let service = c
        .service_at(addr.ip())
        .await
        .ok_or_else(|| ApiError::bad_request("request does not come from a Service Instance"))?;
    c.clear_forwarding(service).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Replace Service `name`'s forwarding plan, for an authenticated caller that
/// is not the Service's Instance.
async fn set_service_forwarding(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    Json(plan): Json<ForwardingPlan>,
) -> Result<StatusCode, ApiError> {
    c.set_forwarding(name, plan.forwards).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn clear_service_forwarding(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    c.clear_forwarding(name).await?;
    Ok(StatusCode::NO_CONTENT)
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
    Ok(Json(c.update_service(spec).await?))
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
    let input = body.into_data_stream();
    ndjson_response(exec_session::start(c, name, query.tty, input))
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
