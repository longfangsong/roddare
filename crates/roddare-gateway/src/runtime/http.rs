//! HTTP reverse proxying, routing and ACME HTTP-01 challenge responses.

use crate::acme::ChallengeLookup;
use crate::address::ServiceAddr;
use crate::config::ResolvedHttpRoute;
use crate::runtime::{GatewayBody, GatewayState};
use bytes::Bytes;
use http::{HeaderMap, Request, Response, StatusCode, Uri, header};
use http_body::{Body, Frame, SizeHint};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::error::Error;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

/// How long an upstream may take to accept a connection, or to acknowledge what
/// was sent on one: after this its Machine is taken to be gone.
const UPSTREAM_REACHABLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long either side may stay silent when it is its turn: an upstream that owes
/// a response, or whoever is sending a body.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Connects to upstreams, and notices when one vanishes without closing its
/// connections: a kept-alive connection to it would otherwise look usable.
pub(super) fn upstream_connector() -> HttpConnector {
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(UPSTREAM_REACHABLE_TIMEOUT));
    connector.set_keepalive(Some(UPSTREAM_REACHABLE_TIMEOUT));
    connector.set_keepalive_interval(Some(Duration::from_secs(10)));
    #[cfg(target_os = "linux")]
    connector.set_tcp_user_timeout(Some(UPSTREAM_REACHABLE_TIMEOUT));
    connector
}

pub(super) async fn serve_connection<S>(io: S, state: Arc<GatewayState>, is_https: bool)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |req: Request<Incoming>| {
        let state = state.clone();
        async move {
            let response = handle_request(req, state, is_https).await;
            Ok::<_, Infallible>(response)
        }
    });
    if let Err(e) = http1::Builder::new()
        .serve_connection(TokioIo::new(io), service)
        .with_upgrades()
        .await
    {
        log!("HTTP connection ended: {e}");
    }
}

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<GatewayState>,
    is_https: bool,
) -> Response<GatewayBody> {
    let path = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());

    // ACME HTTP-01 challenges take precedence over all routes.
    match state.challenges().lookup(&path) {
        ChallengeLookup::NotAChallenge => {}
        ChallengeLookup::UnknownToken => {
            return text_response(StatusCode::NOT_FOUND, "unknown ACME challenge".to_string());
        }
        ChallengeLookup::KeyAuthorization(value) => {
            return text_response(StatusCode::OK, value);
        }
    }

    let host = match request_host(&req) {
        Some(host) => host,
        None => return text_response(StatusCode::BAD_REQUEST, "missing Host header".to_string()),
    };

    let config = state.config();
    let Some(route) = config.http_route_for(&host) else {
        return text_response(StatusCode::NOT_FOUND, format!("no route for {host}"));
    };

    if !is_https && !route.tls.is_off() && route.redirect_https && state.cert_for(&host).is_some() {
        let location = https_redirect_location(&host, &path, config.ports.https);
        return Response::builder()
            .status(StatusCode::MOVED_PERMANENTLY)
            .header(header::LOCATION, location)
            .body(full_body(Bytes::new()))
            .unwrap_or_else(|_| {
                text_response(StatusCode::INTERNAL_SERVER_ERROR, "redirect".into())
            });
    }

    proxy_http(req, route, &path, &state).await
}

async fn proxy_http(
    mut req: Request<Incoming>,
    route: &ResolvedHttpRoute,
    path: &str,
    state: &GatewayState,
) -> Response<GatewayBody> {
    let wants_upgrade = is_upgrade_request(req.headers());
    let client_upgrade = wants_upgrade.then(|| hyper::upgrade::on(&mut req));
    let (parts, body) = req.into_parts();
    let target = ServiceAddr::new(&route.service, route.port);
    let upstream_uri = match target.http_url(path).parse::<Uri>() {
        Ok(uri) => uri,
        Err(e) => {
            return text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("bad upstream URI: {e}"),
            );
        }
    };
    let (turn_tx, turn_rx) = watch::channel(Turn::Upstream);
    let body = TurnBody {
        inner: timed_body(body, IDLE_TIMEOUT),
        turn: turn_tx,
    };
    let mut upstream_req = match Request::builder()
        .method(parts.method.clone())
        .uri(upstream_uri)
        .body(body.boxed_unsync())
    {
        Ok(req) => req,
        Err(e) => {
            return text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("building upstream request: {e}"),
            );
        }
    };
    *upstream_req.headers_mut() = end_to_end_headers(&parts.headers, wants_upgrade);

    let mut upstream_response =
        match await_response(state.client().request(upstream_req), turn_rx, IDLE_TIMEOUT).await {
            Some(Ok(resp)) => resp,
            Some(Err(e)) => {
                return text_response(
                    StatusCode::BAD_GATEWAY,
                    format!("upstream {target} unreachable: {e}"),
                );
            }
            None => {
                return text_response(
                    StatusCode::GATEWAY_TIMEOUT,
                    format!("upstream {target} timed out"),
                );
            }
        };
    let status = upstream_response.status();
    let headers = upstream_response.headers().clone();
    let is_upgrade_response = status == StatusCode::SWITCHING_PROTOCOLS;
    let upstream_upgrade = is_upgrade_response.then(|| hyper::upgrade::on(&mut upstream_response));
    let body = timed_body(upstream_response.into_body(), IDLE_TIMEOUT);
    let mut response = match Response::builder().status(status).body(body) {
        Ok(response) => response,
        Err(_) => return text_response(StatusCode::INTERNAL_SERVER_ERROR, "response".into()),
    };
    *response.headers_mut() = end_to_end_headers(&headers, is_upgrade_response);

    if let (Some(client_upgrade), Some(upstream_upgrade)) = (client_upgrade, upstream_upgrade) {
        tokio::spawn(tunnel_upgrade(client_upgrade, upstream_upgrade));
    }
    response
}

/// Whose move it is while a request is on its way.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Turn {
    /// The client owes the next part of the request body.
    Client,
    /// The upstream owes a response, or has to take in what was sent.
    Upstream,
}

/// Wait for `response` for as long as the upstream is not silent for `timeout`
/// when it is its turn. A slow upload is not the upstream's silence; that it does
/// not stall either is for the body's own timeout to see to. `None` means the
/// upstream took too long.
async fn await_response<T>(
    response: impl Future<Output = T>,
    mut turn: watch::Receiver<Turn>,
    timeout: Duration,
) -> Option<T> {
    let mut response = std::pin::pin!(response);
    let mut sending = true;
    loop {
        let upstream_owes = *turn.borrow_and_update() == Turn::Upstream || !sending;
        tokio::select! {
            result = &mut response => return Some(result),
            // An error means that the body is gone: nothing more will be sent.
            changed = turn.changed(), if sending => sending = changed.is_ok(),
            _ = tokio::time::sleep(timeout), if upstream_owes => return None,
        }
    }
}

/// A request body that tells whose turn it is as it is sent.
struct TurnBody {
    inner: GatewayBody,
    turn: watch::Sender<Turn>,
}

impl Body for TurnBody {
    type Data = Bytes;
    type Error = Box<dyn Error + Send + Sync>;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let frame = Pin::new(&mut this.inner).poll_frame(cx);
        this.turn.send_replace(match frame {
            Poll::Ready(_) => Turn::Upstream,
            Poll::Pending => Turn::Client,
        });
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

async fn tunnel_upgrade(client: hyper::upgrade::OnUpgrade, upstream: hyper::upgrade::OnUpgrade) {
    let (client, upstream) = match tokio::join!(client, upstream) {
        (Ok(client), Ok(upstream)) => (client, upstream),
        (Err(e), _) => {
            log!("client upgrade failed: {e}");
            return;
        }
        (_, Err(e)) => {
            log!("upstream upgrade failed: {e}");
            return;
        }
    };
    let mut client = TokioIo::new(client);
    let mut upstream = TokioIo::new(upstream);
    if let Err(e) = tokio::io::copy_bidirectional(&mut client, &mut upstream).await {
        log!("upgraded connection ended: {e}");
    }
}

/// The headers to forward in either direction: everything but hop-by-hop
/// headers and the original Content-Length, so Hyper frames the body from its
/// size hint (Content-Length or chunked) as it streams. Connection and Upgrade
/// are kept for protocol upgrades.
fn end_to_end_headers(headers: &HeaderMap, keep_upgrade: bool) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        if name == header::CONTENT_LENGTH {
            continue;
        }
        let is_upgrade_header = name == header::CONNECTION || name == header::UPGRADE;
        if is_hop_by_hop(name.as_str()) && !(keep_upgrade && is_upgrade_header) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

fn is_upgrade_request(headers: &HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE)
}

fn full_body(bytes: Bytes) -> GatewayBody {
    Full::new(bytes)
        .map_err(|e| -> Box<dyn Error + Send + Sync> { match e {} })
        .boxed_unsync()
}

fn timed_body(body: Incoming, timeout: Duration) -> GatewayBody {
    TimeoutBody::new(body, timeout).boxed_unsync()
}

/// Wraps a body so that a stalled sender yields a timeout error instead of
/// keeping the connection open forever. Each frame resets the timeout.
struct TimeoutBody<B> {
    inner: B,
    timeout: Duration,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<B> TimeoutBody<B> {
    fn new(inner: B, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            sleep: None,
        }
    }
}

impl<B> Body for TimeoutBody<B>
where
    B: Body + Unpin,
    B::Error: Error + Send + Sync + 'static,
{
    type Data = B::Data;
    type Error = Box<dyn Error + Send + Sync>;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(frame) => {
                this.sleep = None;
                Poll::Ready(frame.map(|frame| frame.map_err(|e| Box::new(e) as Self::Error)))
            }
            Poll::Pending => {
                let timeout = this.timeout;
                let sleep = this
                    .sleep
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
                let expired = match sleep.as_mut().poll(cx) {
                    Poll::Ready(()) => true,
                    Poll::Pending => false,
                };
                if expired {
                    this.sleep = None;
                    Poll::Ready(Some(Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "body timed out",
                    )) as Self::Error)))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

fn https_redirect_location(host: &str, path: &str, https_port: u16) -> String {
    let authority = if https_port == 443 {
        host.to_string()
    } else {
        format!("{host}:{https_port}")
    };
    format!("https://{authority}{path}")
}

fn request_host(req: &Request<Incoming>) -> Option<String> {
    let raw = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.to_string()))?;
    let host = raw.split(':').next().unwrap_or(&raw).trim_end_matches('.');
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

fn text_response(status: StatusCode, text: String) -> Response<GatewayBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(full_body(Bytes::from(text)))
        .unwrap_or_else(|_| Response::new(full_body(Bytes::new())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    const TIMEOUT: Duration = Duration::from_secs(30);

    #[tokio::test(start_paused = true)]
    async fn a_slow_upload_does_not_use_up_the_upstreams_time() {
        let (turn, turns) = watch::channel(Turn::Upstream);
        let response = async {
            for _ in 0..10 {
                turn.send_replace(Turn::Client);
                tokio::time::sleep(TIMEOUT * 2).await;
                turn.send_replace(Turn::Upstream);
                tokio::time::sleep(TIMEOUT / 2).await;
            }
            drop(turn);
            tokio::time::sleep(TIMEOUT / 2).await;
            "answer"
        };
        assert_eq!(
            await_response(response, turns, TIMEOUT).await,
            Some("answer")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_upstream_that_does_not_answer_is_given_up() {
        for last_turn in [Turn::Upstream, Turn::Client] {
            let (turn, turns) = watch::channel(last_turn);
            drop(turn);
            let started = tokio::time::Instant::now();
            let response = std::future::pending::<()>();
            assert_eq!(await_response(response, turns, TIMEOUT).await, None);
            assert_eq!(started.elapsed(), TIMEOUT);
        }
    }

    #[test]
    fn https_redirect_omits_default_port() {
        assert_eq!(
            https_redirect_location("magpie.example.com", "/path?q=1", 443),
            "https://magpie.example.com/path?q=1"
        );
    }

    #[test]
    fn https_redirect_includes_non_default_port() {
        assert_eq!(
            https_redirect_location("magpie.example.com", "/path?q=1", 8443),
            "https://magpie.example.com:8443/path?q=1"
        );
    }

    #[test]
    fn hop_by_hop_headers_are_detected() {
        assert!(is_hop_by_hop("Connection"));
        assert!(is_hop_by_hop("transfer-encoding"));
        assert!(!is_hop_by_hop("host"));
    }

    #[test]
    fn end_to_end_headers_drop_hop_by_hop_and_content_length() {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("999"));
        headers.insert(header::HOST, HeaderValue::from_static("a.example.com"));
        let out = end_to_end_headers(&headers, false);
        assert!(!out.contains_key(header::CONNECTION));
        assert!(!out.contains_key(header::CONTENT_LENGTH));
        assert_eq!(out.get(header::HOST).unwrap(), "a.example.com");
    }

    #[test]
    fn end_to_end_headers_keep_upgrade_headers_when_requested() {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        let out = end_to_end_headers(&headers, true);
        assert_eq!(out.get(header::CONNECTION).unwrap(), "Upgrade");
        assert_eq!(out.get(header::UPGRADE).unwrap(), "websocket");
        assert!(!out.contains_key(header::CONTENT_LENGTH));
        assert!(is_upgrade_request(&headers));
    }
}
