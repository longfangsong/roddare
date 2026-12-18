//! HTTP reverse proxying, routing and ACME HTTP-01 challenge responses.

use crate::acme::ChallengeLookup;
use crate::address::ServiceAddr;
use crate::config::ResolvedHttpRoute;
use crate::runtime::GatewayState;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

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
        .await
    {
        log!("HTTP connection ended: {e}");
    }
}

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<GatewayState>,
    is_https: bool,
) -> Response<Full<Bytes>> {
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
        let location = format!("https://{host}{path}");
        return Response::builder()
            .status(StatusCode::MOVED_PERMANENTLY)
            .header(header::LOCATION, location)
            .body(Full::new(Bytes::from_static(b"")))
            .unwrap_or_else(|_| {
                text_response(StatusCode::INTERNAL_SERVER_ERROR, "redirect".into())
            });
    }

    proxy_http(req, route, &path, &state).await
}

async fn proxy_http(
    req: Request<Incoming>,
    route: &ResolvedHttpRoute,
    path: &str,
    state: &GatewayState,
) -> Response<Full<Bytes>> {
    let (parts, body) = req.into_parts();
    let body_bytes = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => {
            return text_response(
                StatusCode::BAD_REQUEST,
                format!("reading request body: {e}"),
            );
        }
    };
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
    let body_len = body_bytes.len();
    let mut upstream_req = match Request::builder()
        .method(parts.method.clone())
        .uri(upstream_uri)
        .body(Full::new(body_bytes))
    {
        Ok(req) => req,
        Err(e) => {
            return text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("building upstream request: {e}"),
            );
        }
    };
    *upstream_req.headers_mut() = end_to_end_headers(&parts.headers, body_len);

    let upstream_response = match state.client().request(upstream_req).await {
        Ok(resp) => resp,
        Err(e) => {
            return text_response(
                StatusCode::BAD_GATEWAY,
                format!("upstream {target} unreachable: {e}"),
            );
        }
    };
    let status = upstream_response.status();
    let headers = upstream_response.headers().clone();
    let body = match upstream_response.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => {
            return text_response(
                StatusCode::BAD_GATEWAY,
                format!("reading upstream response: {e}"),
            );
        }
    };
    let body_len = body.len();
    let mut response = match Response::builder().status(status).body(Full::new(body)) {
        Ok(response) => response,
        Err(_) => return text_response(StatusCode::INTERNAL_SERVER_ERROR, "response".into()),
    };
    *response.headers_mut() = end_to_end_headers(&headers, body_len);
    response
}

/// The headers to forward in either direction: everything but hop-by-hop
/// headers and the original Content-Length, with the new body length.
fn end_to_end_headers(headers: &HeaderMap, content_length: usize) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        if is_hop_by_hop(name.as_str()) || name == header::CONTENT_LENGTH {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&content_length.to_string()).expect("a decimal length is a header"),
    );
    out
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

fn text_response(status: StatusCode, text: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from(text)))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hop_by_hop_headers_are_detected() {
        assert!(is_hop_by_hop("Connection"));
        assert!(is_hop_by_hop("transfer-encoding"));
        assert!(!is_hop_by_hop("host"));
    }

    #[test]
    fn end_to_end_headers_drop_hop_by_hop_and_set_the_length() {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("999"));
        headers.insert(header::HOST, HeaderValue::from_static("a.example.com"));
        let out = end_to_end_headers(&headers, 5);
        assert!(!out.contains_key(header::CONNECTION));
        assert_eq!(out.get(header::HOST).unwrap(), "a.example.com");
        assert_eq!(out.get(header::CONTENT_LENGTH).unwrap(), "5");
    }
}
