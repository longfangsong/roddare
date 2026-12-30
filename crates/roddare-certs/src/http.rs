//! The HTTP listener: the ACME HTTP-01 challenges, and the certificate API
//! when a token is configured.
//!
//! One port serves both. The CA looks for the challenge at the host's port 80,
//! reached through the gateway's route or this Service's own Machine port; a
//! Service in the cluster reaches the API at the same port.

use crate::api;
use crate::runtime::CertsState;
use axum::Router;
use axum::extract::State as AxumState;
use axum::http::header::CONTENT_TYPE;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::sync::Arc;
use tokio::net::TcpListener;

pub async fn serve(state: Arc<CertsState>, listener: TcpListener) {
    let mut router = Router::new().fallback(challenge);
    if state.token().is_some() {
        router = router.route(api::PATH, get(api::get_cert));
    }
    if let Err(e) = axum::serve(listener, router.with_state(state)).await {
        log!("the HTTP listener stopped: {e:#}");
    }
}

/// Answer an ACME HTTP-01 challenge, and nothing else.
async fn challenge(AxumState(state): AxumState<Arc<CertsState>>, uri: Uri) -> Response {
    match state.challenges().lookup(uri.path()) {
        Some(key_authorization) => (
            StatusCode::OK,
            [(CONTENT_TYPE, "text/plain")],
            key_authorization,
        )
            .into_response(),
        None => (StatusCode::NOT_FOUND, "no such challenge").into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ChallengeMode, ResolvedAcme, ResolvedConfig};
    use crate::volume::Volume;
    use roddare_sdk::Client;
    use std::path::PathBuf;

    fn state(name: &str, token: Option<&str>) -> (Arc<CertsState>, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("roddare-certs-http-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = ResolvedConfig {
            acme: ResolvedAcme {
                email: None,
                challenge: ChallengeMode::Auto,
                storage_dir: dir.clone(),
                directory_url: String::new(),
                root_cert: None,
                dns_provider: None,
                wildcard: crate::config::WildcardMode::Auto,
            },
            token: token.map(str::to_string),
            certificates: Vec::new(),
        };
        let volume = Arc::new(Volume::open(dir.clone()).unwrap());
        (
            Arc::new(CertsState::new(config, volume, Client::at("127.0.0.1:1"))),
            dir,
        )
    }

    #[tokio::test]
    async fn a_challenge_is_answered_and_the_rest_is_not_found() {
        let (state, dir) = state("challenge", None);
        state
            .challenges()
            .set("tok".to_string(), "tok.thumbprint".to_string());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(state, listener));

        let get = |path: &'static str| async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            stream
                .write_all(
                    format!(
                        "GET {path} HTTP/1.1\r\nHost: hy.example.com\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            response
        };
        assert!(
            get("/.well-known/acme-challenge/tok")
                .await
                .ends_with("tok.thumbprint")
        );
        assert!(
            get("/.well-known/acme-challenge/other")
                .await
                .contains("404")
        );
        // No token: the certificate API is not served.
        assert!(get("/certs/hy.example.com").await.contains("404"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_certificate_api_answers_when_a_token_is_configured() {
        let (state, dir) = state("api", Some("s3cret"));
        state.set_cert(
            "hy.example.com",
            crate::certs::PemPair {
                cert: include_str!("../tests/fixtures/localhost.crt").to_string(),
                key: include_str!("../tests/fixtures/localhost.key").to_string(),
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(state, listener));

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        stream
            .write_all(
                b"GET /certs/hy.example.com HTTP/1.1\r\nHost: certs\r\n\
                  Authorization: Bearer s3cret\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.contains("200"), "{response}");
        assert!(response.contains("BEGIN CERTIFICATE"), "{response}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
