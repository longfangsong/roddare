//! The certificate API: a program that knows this Service asks for the
//! certificate of one host and gets the chain and the private key in one PEM.
//!
//! A host asked for the first time is issued on demand: the request waits for
//! the certificate to be issued and is answered `503` only when it still is not
//! there, or the attempt failed. From then on the host keeps being renewed while
//! it is asked for. The answer carries an `ETag`, and a caller that already
//! holds that one gets `304` until the certificate changes.
//!
//! It hands out private keys, so it needs the shared token; without a token it
//! is not served at all.

use crate::hostname;
use crate::runtime::{CertsState, Waited};
use axum::Json;
use axum::extract::{Path, State as AxumState};
use axum::http::header::{
    AUTHORIZATION, CONTENT_TYPE, ETAG, IF_NONE_MATCH, RETRY_AFTER, WWW_AUTHENTICATE,
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;

/// Where a host's certificate is fetched: `GET /certs/<host>`.
pub const PATH: &str = "/certs/{host}";

/// How long a request for a host without a certificate waits for the issuance to
/// finish before it is answered "not ready". HTTP-01 takes seconds; DNS-01 can
/// take longer, and the caller comes back for it.
const ISSUANCE_WAIT: Duration = Duration::from_secs(30);

pub async fn get_cert(
    AxumState(state): AxumState<Arc<CertsState>>,
    Path(host): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&state, &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            [(WWW_AUTHENTICATE, "Bearer")],
            Json(json!({"error": "missing or invalid token"})),
        )
            .into_response();
    }
    let host = match hostname::normalize_domain(&host) {
        Ok(host) => host,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("{e:#}")})),
            )
                .into_response();
        }
    };
    if let Err(e) = state.request(&host) {
        log!("cannot record the request for {host}: {e:#}");
    }
    let pair = match state.cert(&host) {
        Some(pair) => pair,
        None => match state.wait_for_cert(&host, ISSUANCE_WAIT).await {
            Waited::Ready(pair) => pair,
            Waited::Failed(reason) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(RETRY_AFTER, "10")],
                    Json(json!({"error": format!("no certificate for {host} yet: {reason}")})),
                )
                    .into_response();
            }
            Waited::TimedOut => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(RETRY_AFTER, "10")],
                    Json(json!({"error": format!("no certificate for {host} yet")})),
                )
                    .into_response();
            }
        },
    };
    let pem = pair.pem();
    let etag = etag(&pem);
    let held = headers
        .get(IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|tag| tag.trim() == etag || tag.trim() == "*")
        });
    if held {
        return (StatusCode::NOT_MODIFIED, [(ETAG, etag)]).into_response();
    }
    (
        StatusCode::OK,
        [
            (CONTENT_TYPE, "application/x-pem-file".to_string()),
            (ETAG, etag),
        ],
        pem,
    )
        .into_response()
}

fn authorized(state: &CertsState, headers: &HeaderMap) -> bool {
    let Some(token) = state.token() else {
        return false;
    };
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .is_some_and(|presented| presented == token)
}

/// The certificate's identity as a caller holds it: the same value for the same
/// certificate, another one as soon as it is renewed.
fn etag(pem: &str) -> String {
    let digest = Sha256::digest(pem.as_bytes());
    format!("\"{}\"", hex(&digest))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::certs::PemPair;
    use crate::config::{ChallengeMode, ResolvedAcme, ResolvedConfig};
    use crate::volume::Volume;
    use roddare_sdk::Client;
    use std::path::PathBuf;

    const LOCALHOST: &str = include_str!("../tests/fixtures/localhost.crt");
    const LOCALHOST_KEY: &str = include_str!("../tests/fixtures/localhost.key");

    /// A state whose Volume is a fresh directory, returned so the test can
    /// remove it.
    fn state(name: &str, token: Option<&str>) -> (Arc<CertsState>, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("roddare-certs-api-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = ResolvedConfig {
            acme: ResolvedAcme {
                email: None,
                challenge: ChallengeMode::Auto,
                storage_dir: dir.clone(),
                directory_url: String::new(),
                root_cert: None,
                dns_provider: None,
            },
            token: token.map(str::to_string),
            certificates: Vec::new(),
        };
        let volume = Arc::new(Volume::open(config.acme.storage_dir.clone()).unwrap());
        (
            Arc::new(CertsState::new(config, volume, Client::at("127.0.0.1:1"))),
            dir,
        )
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        headers
    }

    async fn get(state: &Arc<CertsState>, host: &str, headers: HeaderMap) -> Response {
        get_cert(AxumState(state.clone()), Path(host.to_string()), headers).await
    }

    fn status(response: &Response) -> StatusCode {
        response.status()
    }

    fn etag_of(response: &Response) -> String {
        response
            .headers()
            .get(ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    }

    async fn body(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn pair(cert: &str, key: &str) -> PemPair {
        PemPair {
            cert: cert.to_string(),
            key: key.to_string(),
        }
    }

    #[tokio::test]
    async fn a_request_without_the_token_is_refused() {
        let (state, dir) = state("auth", Some("s3cret"));
        state.set_cert("hy.example.com", pair(LOCALHOST, LOCALHOST_KEY));
        assert_eq!(
            status(&get(&state, "hy.example.com", HeaderMap::new()).await),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(&get(&state, "hy.example.com", bearer("wrong")).await),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(&get(&state, "hy.example.com", bearer("s3cret")).await),
            StatusCode::OK
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_first_request_waits_for_the_certificate() {
        let (state, dir) = state("waiting", Some("s3cret"));
        // The certificate is issued while the request is held open.
        let issuing = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            issuing.set_cert("hy.example.com", pair(LOCALHOST, LOCALHOST_KEY));
        });
        let response = get(&state, "Hy.Example.com", bearer("s3cret")).await;
        assert_eq!(status(&response), StatusCode::OK);
        // The host is now one this Service issues for.
        assert_eq!(
            state.asked_hosts().into_keys().collect::<Vec<_>>(),
            vec!["hy.example.com".to_string()]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_request_that_waited_is_told_why_the_certificate_is_not_there() {
        let (state, dir) = state("failed", Some("s3cret"));
        let issuing = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            issuing.record_failure("hy.example.com", "the CA refused the challenge");
        });
        let response = get(&state, "hy.example.com", bearer("s3cret")).await;
        assert_eq!(status(&response), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().contains_key(RETRY_AFTER));
        assert!(
            body(response)
                .await
                .contains("the CA refused the challenge")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn waiting_for_a_certificate_gives_up_after_the_wait() {
        let (state, dir) = state("giveup", Some("s3cret"));
        let waited = state
            .wait_for_cert("hy.example.com", Duration::from_millis(20))
            .await;
        assert!(matches!(waited, Waited::TimedOut));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_certificate_that_has_not_changed_is_not_sent_again() {
        let (state, dir) = state("etag", Some("s3cret"));
        state.set_cert("hy.example.com", pair(LOCALHOST, LOCALHOST_KEY));
        let first = get(&state, "hy.example.com", bearer("s3cret")).await;
        assert_eq!(status(&first), StatusCode::OK);
        assert_eq!(
            first.headers().get(CONTENT_TYPE).unwrap(),
            "application/x-pem-file"
        );
        let etag = etag_of(&first);
        assert_eq!(body(first).await, pair(LOCALHOST, LOCALHOST_KEY).pem());

        let mut conditional = bearer("s3cret");
        conditional.insert(IF_NONE_MATCH, etag.parse().unwrap());
        let second = get(&state, "hy.example.com", conditional).await;
        assert_eq!(status(&second), StatusCode::NOT_MODIFIED);
        assert_eq!(etag_of(&second), etag);

        // A renewal changes it.
        state.set_cert(
            "hy.example.com",
            pair(LOCALHOST, include_str!("../tests/fixtures/other.key")),
        );
        let mut conditional = bearer("s3cret");
        conditional.insert(IF_NONE_MATCH, etag.parse().unwrap());
        let renewed = get(&state, "hy.example.com", conditional).await;
        assert_eq!(status(&renewed), StatusCode::OK);
        assert_ne!(etag_of(&renewed), etag);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
