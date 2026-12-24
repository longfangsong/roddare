//! The Coordinator's HTTP/JSON API. Thin adapters: parse the request, call the
//! application service, wrap the result. Here is what every request shares — who
//! may ask, and how a refusal reads; the handlers are split by who calls them.
//!
//! - [`keepers`]: join, heartbeat and the stream;
//! - [`operators`]: everything the command line does.

mod keepers;
mod operators;

use super::{AppError, CoordinatorAppServiceRef};
use crate::domain::coordinator::Refusal;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use bytes::Bytes;
use roddare_sdk::ErrorResponse;
use std::net::SocketAddr;

pub fn router(coord: CoordinatorAppServiceRef) -> Router {
    keepers::routes()
        .merge(operators::routes())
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

/// Answer with every message `rx` yields, one JSON document per line.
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
