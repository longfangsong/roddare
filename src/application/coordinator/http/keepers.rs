//! What Keepers ask of the Coordinator, over the shapes of
//! [`crate::application::protocol`].

use super::{ApiError, ndjson_response};
use crate::application::coordinator::CoordinatorAppServiceRef;
use crate::application::protocol::{HeartbeatRequest, HeartbeatResponse, JoinRequest};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};

pub(super) fn routes() -> Router<CoordinatorAppServiceRef> {
    Router::new()
        .route("/api/v1/join", post(join))
        .route("/api/v1/machines/{name}/heartbeat", post(handle_heartbeat))
        .route("/api/v1/machines/{name}/stream", post(keeper_stream))
}

/// A Keeper joins under its Machine name.
async fn join(
    State(c): State<CoordinatorAppServiceRef>,
    Json(req): Json<JoinRequest>,
) -> Result<impl IntoResponse, ApiError> {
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
    let reply = c
        .handle_heartbeat(
            name,
            req.labels,
            req.instances,
            req.lan_ipv4,
            req.lan_ipv6,
            req.deleted_volumes,
        )
        .await?;
    reply
        .map(Json)
        .ok_or_else(|| ApiError::not_found("Machine has not joined"))
}

/// A Keeper opens a long-lived bidirectional stream: its request body carries
/// Keeper messages up, its response body carries Coordinator commands down.
async fn keeper_stream(
    State(c): State<CoordinatorAppServiceRef>,
    Path(name): Path<String>,
    body: axum::body::Body,
) -> Result<Response, ApiError> {
    ndjson_response(c.open_keeper_stream(name, body.into_data_stream()).await?)
}
