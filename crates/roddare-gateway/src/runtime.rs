//! The running gateway: listeners, HTTP/TCP/UDP routing, certificate reloading
//! and ACME certificate management.

use crate::acme::{self, ChallengeMap};
use crate::certs::{
    CertMap, SniResolver, load_manual, load_stored, load_stored_any, lookup_cert,
    parse_certified_key, save_cert,
};
use crate::config::{self, ResolvedConfig, ResolvedHttpRoute, ResolvedTls};
use crate::dns::DnsProvider;
use anyhow::{Context, Result};
use bytes::Bytes;
use http::{Request, Response, StatusCode, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::server::ResolvesServerCert;
use std::collections::{BTreeSet, HashMap};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream, UdpSocket, lookup_host};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

type HttpClient = HyperClient<HttpConnector, Full<Bytes>>;

pub struct Shared {
    pub config: RwLock<Arc<ResolvedConfig>>,
    pub certs: CertMap,
    pub challenges: ChallengeMap,
    pub client: HttpClient,
    pub tls: TlsAcceptor,
    pub cert_notify: Notify,
    pub http_port: u16,
    pub https_port: u16,
}

impl Shared {
    pub fn new(config: ResolvedConfig, http_port: u16, https_port: u16) -> Result<Self> {
        let certs: CertMap = Arc::new(RwLock::new(build_cert_map(&config, None)?));
        let challenges: ChallengeMap = Arc::new(RwLock::new(HashMap::new()));
        let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let resolver = Arc::new(SniResolver {
            certs: certs.clone(),
        }) as Arc<dyn ResolvesServerCert>;
        let tls_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("selecting TLS protocol versions")?
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        let client = HyperClient::builder(TokioExecutor::new()).build_http();
        Ok(Shared {
            config: RwLock::new(Arc::new(config)),
            certs,
            challenges,
            client,
            tls: TlsAcceptor::from(Arc::new(tls_config)),
            cert_notify: Notify::new(),
            http_port,
            https_port,
        })
    }
}

pub async fn run_with_ports(config_path: PathBuf, http_port: u16, https_port: u16) -> Result<()> {
    let initial = config::load(&config_path)?;
    let shared = Arc::new(Shared::new(initial.clone(), http_port, https_port)?);
    let mut listeners = ListenerSet::default();
    let desired = desired_keys(&initial, http_port, https_port);
    let bound = listeners.prepare(&initial, http_port, https_port).await?;
    listeners.commit(desired, bound, &shared);
    spawn_cnames(&initial);
    eprintln!(
        "roddare-gateway: started with {} HTTP route(s), {} TCP route(s), {} UDP route(s)",
        initial.http_routes.len(),
        initial.tcp_routes.len(),
        initial.udp_routes.len()
    );
    log_routes(&initial);

    let cert_shared = shared.clone();
    tokio::spawn(async move {
        cert_loop(cert_shared).await;
    });
    shared.cert_notify.notify_one();

    let mut last_text = std::fs::read_to_string(&config_path)
        .with_context(|| format!("reading gateway config {}", config_path.display()))?;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let Ok(text) = std::fs::read_to_string(&config_path) else {
            continue;
        };
        if text == last_text {
            continue;
        }
        last_text = text;
        match config::load(&config_path) {
            Ok(new_config) => match apply_config(&shared, &mut listeners, new_config).await {
                Ok(()) => {
                    let cfg = shared.config.read().unwrap().clone();
                    eprintln!(
                        "roddare-gateway: config reloaded: {} HTTP route(s), {} TCP route(s), {} UDP route(s)",
                        cfg.http_routes.len(),
                        cfg.tcp_routes.len(),
                        cfg.udp_routes.len()
                    );
                    log_routes(&cfg);
                }
                Err(e) => {
                    eprintln!("roddare-gateway: config rejected, keeping previous routes: {e:#}");
                }
            },
            Err(e) => {
                eprintln!("roddare-gateway: config rejected, keeping previous routes: {e:#}");
            }
        }
    }
}

async fn apply_config(
    shared: &Arc<Shared>,
    listeners: &mut ListenerSet,
    new_config: ResolvedConfig,
) -> Result<()> {
    let existing = shared.certs.read().unwrap().clone();
    let new_certs = build_cert_map(&new_config, Some(&existing))?;
    let bound = listeners
        .prepare(&new_config, shared.http_port, shared.https_port)
        .await?;
    *shared.config.write().unwrap() = Arc::new(new_config.clone());
    *shared.certs.write().unwrap() = new_certs;
    listeners.commit(
        desired_keys(&new_config, shared.http_port, shared.https_port),
        bound,
        shared,
    );
    spawn_cnames(&new_config);
    shared.cert_notify.notify_one();
    Ok(())
}

fn build_cert_map(
    config: &ResolvedConfig,
    existing: Option<&HashMap<String, Arc<rustls::sign::CertifiedKey>>>,
) -> Result<HashMap<String, Arc<rustls::sign::CertifiedKey>>> {
    let mut map = HashMap::new();
    for (host, (cert, key)) in config.manual_hosts() {
        let certified = load_manual(&cert, &key)
            .with_context(|| format!("loading manual certificate for {host}"))?;
        map.insert(host, certified);
    }
    for host in config.auto_hosts() {
        if let Some(certified) = load_stored_any(&config.acme.storage_dir, &host)
            .or_else(|| existing.and_then(|m| m.get(&host).cloned()))
        {
            map.insert(host, certified);
        }
    }
    Ok(map)
}

fn log_routes(config: &ResolvedConfig) {
    for route in &config.http_routes {
        eprintln!(
            "roddare-gateway:   http {}://{} -> {}.roddare:{}",
            match route.tls {
                ResolvedTls::Off => "http",
                _ => "https",
            },
            route.host,
            route.service,
            route.port
        );
    }
    for route in &config.tcp_routes {
        eprintln!(
            "roddare-gateway:   tcp :{}{} -> {}.roddare:{}",
            route.listen,
            route
                .sni
                .as_ref()
                .map(|s| format!(" (sni {s})"))
                .unwrap_or_default(),
            route.service,
            route.port
        );
    }
    for route in &config.udp_routes {
        eprintln!(
            "roddare-gateway:   udp :{} -> {}.roddare:{}",
            route.listen, route.service, route.port
        );
    }
}

// ---- Certificate management -------------------------------------------------

async fn cert_loop(shared: Arc<Shared>) {
    loop {
        let cfg = shared.config.read().unwrap().clone();
        let provider = DnsProvider::from_config(&cfg.acme.dns_provider);
        let mut failed = false;
        for host in cfg.auto_hosts() {
            if let Some(certified) = load_stored(&cfg.acme.storage_dir, &host) {
                let missing = !shared.certs.read().unwrap().contains_key(&host);
                if missing {
                    shared
                        .certs
                        .write()
                        .unwrap()
                        .insert(host.clone(), certified);
                }
                continue;
            }
            eprintln!("roddare-gateway: requesting certificate for {host}");
            match acme::issue_certificate(
                &cfg.acme,
                provider.as_ref(),
                shared.challenges.clone(),
                &host,
            )
            .await
            {
                Ok((cert_pem, key_pem)) => {
                    if let Err(e) = save_cert(&cfg.acme.storage_dir, &host, &cert_pem, &key_pem) {
                        eprintln!("roddare-gateway: saving certificate for {host} failed: {e:#}");
                        failed = true;
                        continue;
                    }
                    match parse_certified_key(&cert_pem, &key_pem) {
                        Ok(certified) => {
                            shared
                                .certs
                                .write()
                                .unwrap()
                                .insert(host.clone(), certified);
                            eprintln!("roddare-gateway: certificate for {host} issued");
                        }
                        Err(e) => {
                            eprintln!(
                                "roddare-gateway: parsing certificate for {host} failed: {e:#}"
                            );
                            failed = true;
                        }
                    }
                }
                Err(e) => {
                    eprintln!("roddare-gateway: certificate for {host} failed: {e:#}");
                    failed = true;
                }
            }
        }
        let wait = if failed {
            Duration::from_secs(600)
        } else {
            Duration::from_secs(3600)
        };
        tokio::select! {
            _ = shared.cert_notify.notified() => {},
            _ = tokio::time::sleep(wait) => {},
        }
    }
}

fn spawn_cnames(config: &ResolvedConfig) {
    let Some(provider) = DnsProvider::from_config(&config.acme.dns_provider) else {
        return;
    };
    if !provider.supports_cname() {
        return;
    }
    let Some(base) = config.base_domain.clone() else {
        return;
    };
    let mut hosts = Vec::new();
    for route in &config.http_routes {
        if route.subdomain {
            hosts.push(route.host.clone());
        }
    }
    for route in &config.tcp_routes {
        if route.subdomain
            && let Some(sni) = &route.sni
        {
            hosts.push(sni.clone());
        }
    }
    if hosts.is_empty() {
        return;
    }
    tokio::spawn(async move {
        for host in hosts {
            if let Err(e) = provider.ensure_cname(&host, &base).await {
                eprintln!("roddare-gateway: ensuring CNAME for {host} failed: {e:#}");
            }
        }
    });
}

// ---- Listeners --------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum ListenerKey {
    Tcp(u16),
    Udp(u16),
}

enum Bound {
    Tcp(u16, TcpListener),
    Udp(u16, UdpSocket),
}

#[derive(Default)]
struct ListenerSet {
    tasks: HashMap<ListenerKey, JoinHandle<()>>,
}

impl ListenerSet {
    async fn prepare(
        &self,
        config: &ResolvedConfig,
        http_port: u16,
        https_port: u16,
    ) -> Result<Vec<(ListenerKey, Bound)>> {
        let mut bound = Vec::new();
        for key in desired_keys(config, http_port, https_port) {
            if self.tasks.contains_key(&key) {
                continue;
            }
            match key {
                ListenerKey::Tcp(port) => {
                    let listener = TcpListener::bind(("0.0.0.0", port))
                        .await
                        .with_context(|| format!("binding TCP port {port}"))?;
                    bound.push((key, Bound::Tcp(port, listener)));
                }
                ListenerKey::Udp(port) => {
                    let socket = UdpSocket::bind(("0.0.0.0", port))
                        .await
                        .with_context(|| format!("binding UDP port {port}"))?;
                    bound.push((key, Bound::Udp(port, socket)));
                }
            }
        }
        Ok(bound)
    }

    fn commit(
        &mut self,
        desired: BTreeSet<ListenerKey>,
        bound: Vec<(ListenerKey, Bound)>,
        shared: &Arc<Shared>,
    ) {
        let removed: Vec<ListenerKey> = self
            .tasks
            .keys()
            .filter(|key| !desired.contains(key))
            .copied()
            .collect();
        for key in removed {
            if let Some(handle) = self.tasks.remove(&key) {
                handle.abort();
            }
        }
        for (key, listener) in bound {
            let handle = match listener {
                Bound::Tcp(port, listener) => {
                    let shared = shared.clone();
                    tokio::spawn(async move { tcp_accept_loop(port, listener, shared).await })
                }
                Bound::Udp(port, socket) => {
                    let shared = shared.clone();
                    tokio::spawn(async move { udp_loop(port, socket, shared).await })
                }
            };
            self.tasks.insert(key, handle);
        }
    }
}

fn desired_keys(config: &ResolvedConfig, http_port: u16, https_port: u16) -> BTreeSet<ListenerKey> {
    let mut keys = BTreeSet::new();
    keys.insert(ListenerKey::Tcp(http_port));
    keys.insert(ListenerKey::Tcp(https_port));
    for route in &config.tcp_routes {
        keys.insert(ListenerKey::Tcp(route.listen));
    }
    for route in &config.udp_routes {
        keys.insert(ListenerKey::Udp(route.listen));
    }
    keys
}

async fn tcp_accept_loop(port: u16, listener: TcpListener, shared: Arc<Shared>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let shared = shared.clone();
                tokio::spawn(async move {
                    handle_tcp_connection(stream, port, shared).await;
                });
            }
            Err(e) => {
                eprintln!("roddare-gateway: TCP accept on port {port} failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn handle_tcp_connection(stream: TcpStream, port: u16, shared: Arc<Shared>) {
    if port == shared.http_port {
        serve_http_connection(stream, shared, false).await;
        return;
    }
    let config = shared.config.read().unwrap().clone();
    let tls_port = port == shared.https_port
        || config
            .tcp_routes
            .iter()
            .any(|r| r.listen == port && r.sni.is_some());
    if !tls_port {
        if let Some(route) = config
            .tcp_routes
            .iter()
            .find(|r| r.listen == port && r.sni.is_none())
        {
            proxy_raw(stream, &route.service, route.port).await;
        }
        return;
    }

    let tls = match shared.tls.clone().accept(stream).await {
        Ok(tls) => tls,
        Err(e) => {
            eprintln!("roddare-gateway: TLS handshake on port {port} failed: {e}");
            return;
        }
    };
    let sni = tls
        .get_ref()
        .1
        .server_name()
        .map(|name| name.to_ascii_lowercase());
    if let Some(route) = config
        .tcp_routes
        .iter()
        .find(|r| r.listen == port && r.sni.as_deref() == sni.as_deref())
    {
        proxy_raw(tls, &route.service, route.port).await;
    } else if port == shared.https_port {
        serve_http_connection(tls, shared, true).await;
    }
}

async fn proxy_raw<S>(mut client: S, service: &str, port: u16)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let target = format!("{service}.roddare:{port}");
    let mut upstream = match TcpStream::connect(&target).await {
        Ok(stream) => stream,
        Err(e) => {
            eprintln!("roddare-gateway: cannot connect to {target}: {e}");
            return;
        }
    };
    if let Err(e) = tokio::io::copy_bidirectional(&mut client, &mut upstream).await {
        eprintln!("roddare-gateway: proxy {target} ended: {e}");
    }
}

async fn udp_loop(port: u16, socket: UdpSocket, shared: Arc<Shared>) {
    let socket = Arc::new(socket);
    let mut buf = vec![0u8; 65535];
    loop {
        match socket.recv_from(&mut buf).await {
            Ok((len, from)) => {
                let data = buf[..len].to_vec();
                let socket = socket.clone();
                let shared = shared.clone();
                tokio::spawn(async move {
                    let config = shared.config.read().unwrap().clone();
                    let Some(route) = config.udp_routes.iter().find(|r| r.listen == port) else {
                        return;
                    };
                    let target = format!("{}.roddare:{}", route.service, route.port);
                    let Ok(mut addrs) = lookup_host(&target).await else {
                        return;
                    };
                    let Some(addr) = addrs.next() else {
                        return;
                    };
                    let Ok(upstream) = UdpSocket::bind("0.0.0.0:0").await else {
                        return;
                    };
                    if upstream.connect(addr).await.is_err() || upstream.send(&data).await.is_err()
                    {
                        return;
                    }
                    let mut reply = vec![0u8; 65535];
                    if let Ok(Ok(n)) =
                        tokio::time::timeout(Duration::from_secs(5), upstream.recv(&mut reply))
                            .await
                    {
                        let _ = socket.send_to(&reply[..n], from).await;
                    }
                });
            }
            Err(e) => {
                eprintln!("roddare-gateway: UDP receive on port {port} failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

// ---- HTTP -------------------------------------------------------------------

async fn serve_http_connection<S>(io: S, shared: Arc<Shared>, is_https: bool)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |req: Request<Incoming>| {
        let shared = shared.clone();
        async move {
            let response = handle_http_request(req, shared, is_https).await;
            Ok::<_, Infallible>(response)
        }
    });
    if let Err(e) = http1::Builder::new()
        .serve_connection(TokioIo::new(io), service)
        .await
    {
        eprintln!("roddare-gateway: HTTP connection ended: {e}");
    }
}

async fn handle_http_request(
    req: Request<Incoming>,
    shared: Arc<Shared>,
    is_https: bool,
) -> Response<Full<Bytes>> {
    let path = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());

    // ACME HTTP-01 challenges take precedence over all routes.
    if let Some(token) = path.strip_prefix("/.well-known/acme-challenge/") {
        let token = token.split('?').next().unwrap_or(token);
        if let Some(value) = shared.challenges.read().unwrap().get(token).cloned() {
            return text_response(StatusCode::OK, value);
        }
        return text_response(StatusCode::NOT_FOUND, "unknown ACME challenge".to_string());
    }

    let host = match request_host(&req) {
        Some(host) => host,
        None => return text_response(StatusCode::BAD_REQUEST, "missing Host header".to_string()),
    };

    let config = shared.config.read().unwrap().clone();
    let Some(route) = config
        .http_routes
        .iter()
        .find(|route| host_matches(&route.host, &host))
    else {
        return text_response(StatusCode::NOT_FOUND, format!("no route for {host}"));
    };

    if !is_https
        && !matches!(route.tls, ResolvedTls::Off)
        && route.redirect_https
        && lookup_cert(&shared.certs.read().unwrap(), &host).is_some()
    {
        let location = format!("https://{host}{path}");
        return Response::builder()
            .status(StatusCode::MOVED_PERMANENTLY)
            .header(header::LOCATION, location)
            .body(Full::new(Bytes::from_static(b"")))
            .unwrap_or_else(|_| {
                text_response(StatusCode::INTERNAL_SERVER_ERROR, "redirect".into())
            });
    }

    proxy_http(req, route, &path, &shared).await
}

async fn proxy_http(
    req: Request<Incoming>,
    route: &ResolvedHttpRoute,
    path: &str,
    shared: &Shared,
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
    let upstream_uri =
        match format!("http://{}.roddare:{}{}", route.service, route.port, path).parse::<Uri>() {
            Ok(uri) => uri,
            Err(e) => {
                return text_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("bad upstream URI: {e}"),
                );
            }
        };
    let mut builder = Request::builder()
        .method(parts.method.clone())
        .uri(upstream_uri);
    for (name, value) in &parts.headers {
        if is_hop_by_hop(name.as_str()) || name == header::CONTENT_LENGTH {
            continue;
        }
        builder = builder.header(name, value);
    }
    builder = builder.header(header::CONTENT_LENGTH, body_bytes.len());
    let upstream_req = match builder.body(Full::new(body_bytes)) {
        Ok(req) => req,
        Err(e) => {
            return text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("building upstream request: {e}"),
            );
        }
    };

    let upstream_response = match shared.client.request(upstream_req).await {
        Ok(resp) => resp,
        Err(e) => {
            return text_response(
                StatusCode::BAD_GATEWAY,
                format!(
                    "upstream {}.roddare:{} unreachable: {e}",
                    route.service, route.port
                ),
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
    let mut builder = Response::builder().status(status);
    for (name, value) in &headers {
        if is_hop_by_hop(name.as_str()) || name == header::CONTENT_LENGTH {
            continue;
        }
        builder = builder.header(name, value);
    }
    builder
        .header(header::CONTENT_LENGTH, body.len())
        .body(Full::new(body))
        .unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "response".into()))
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

fn host_matches(route_host: &str, host: &str) -> bool {
    if route_host == host {
        return true;
    }
    if let Some(suffix) = route_host.strip_prefix("*.")
        && let Some(prefix) = host.strip_suffix(suffix)
    {
        return prefix.ends_with('.') && !prefix[..prefix.len() - 1].contains('.');
    }
    false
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
    use crate::certs::cert_file_paths;
    use std::path::Path;

    #[test]
    fn host_matching_supports_one_label_wildcards() {
        assert!(host_matches("example.com", "example.com"));
        assert!(host_matches("*.example.com", "a.example.com"));
        assert!(!host_matches("*.example.com", "a.b.example.com"));
        assert!(!host_matches("example.com", "www.example.com"));
    }

    #[test]
    fn hop_by_hop_headers_are_detected() {
        assert!(is_hop_by_hop("Connection"));
        assert!(is_hop_by_hop("transfer-encoding"));
        assert!(!is_hop_by_hop("host"));
    }

    #[test]
    fn cert_file_paths_are_stable_for_wildcards() {
        let (cert, key) = cert_file_paths(Path::new("/certs"), "*.example.com");
        assert!(cert.ends_with("_.example.com.crt"));
        assert!(key.ends_with("_.example.com.key"));
    }

    #[test]
    fn manual_certificate_loads_from_fixture() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let cert = load_manual(&dir.join("localhost.crt"), &dir.join("localhost.key")).unwrap();
        assert!(!cert.cert.is_empty());
    }
}
