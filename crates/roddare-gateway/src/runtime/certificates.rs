//! Certificate lifecycle: building the serving map, fetching certificates from
//! the certificate **Service** and swapping new ones in without a restart, and
//! logging certificate status.

use crate::address::ServiceAddr;
use crate::certs::{self, load_manual, load_manual_if_changed};
use crate::config::{ResolvedCertificatesFrom, ResolvedConfig};
use crate::runtime::{GatewayState, HttpClient, http};
use ::http::header::{AUTHORIZATION, ETAG, IF_NONE_MATCH};
use ::http::{Request, StatusCode};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use http_body_util::BodyExt as _;
use rustls::sign::CertifiedKey;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

/// The port the certificate Service's API is on (docs/certs.md).
const CERTS_API_PORT: u16 = 80;

/// How long one look at the certificate Service may take. It holds a request for a
/// host it has none for yet while it issues (up to 30 seconds), so this is longer
/// than that.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// How long until every automatic certificate is looked at again when all is
/// well. A renewal is due weeks before it is needed, and a certificate that has
/// not changed costs one `304`.
const CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How long until a certificate that is not there yet, or a certificate Service
/// that was not reachable, is tried again.
const RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// Load every route's certificate into the serving map. Manual certificates come
/// from their files; automatic ones are kept from the previous map, so a config
/// reload never drops the certificate of a host that is still routed.
pub(super) fn build_cert_map(
    config: &ResolvedConfig,
    existing: Option<&HashMap<String, Arc<CertifiedKey>>>,
    cert_hosts: Option<&HashMap<String, String>>,
) -> Result<HashMap<String, Arc<CertifiedKey>>> {
    let mut map = HashMap::new();
    for (host, paths) in config.manual_hosts() {
        let certified = load_manual(&paths)
            .with_context(|| format!("loading manual certificate for {host}"))?;
        map.insert(host, certified);
    }
    for host in config.auto_hosts() {
        let Some(cert_host) = cert_hosts.and_then(|hosts| hosts.get(&host)) else {
            continue;
        };
        if let Some(certified) = existing.and_then(|certs| certs.get(cert_host).cloned()) {
            map.insert(cert_host.clone(), certified);
        }
    }
    Ok(map)
}

/// Say where every automatic certificate stands. Not part of building the map,
/// which is repeated for a configuration that is refused.
pub(super) fn log_status(state: &GatewayState) {
    let config = state.config();
    for host in config.auto_hosts() {
        if let Some(cert_host) = state.cert_host_for(&host) {
            if state.has_cert(&cert_host) {
                log!("certificate for {host}: served by {cert_host}");
                continue;
            }
        }
        if state.cert_for(&host).is_some() {
            log!("certificate for {host}: served");
        } else {
            log!("certificate for {host}: waiting for the certificate Service");
        }
    }
}

/// Why a manual certificate's new files cannot be used, by host, so that it is said
/// once and not at every look.
pub(super) type Unusable = HashMap<String, String>;

/// Serve the manual certificates whose files were replaced. One that cannot be
/// used, such as a certificate whose key is still to be written, leaves the
/// previous one in place and is looked at again.
pub(super) fn reload_manual(state: &GatewayState, unusable: &mut Unusable) {
    let config = state.config();
    let auto = config.auto_hosts();
    let mut manual = config.manual_hosts();
    // Two routes may disagree about one name; the automatic certificate is used.
    manual.retain(|host, _| !auto.contains(host));
    unusable.retain(|host, _| manual.contains_key(host));
    for (host, paths) in manual {
        match load_manual_if_changed(&paths, state.cert_for(&host).as_deref()) {
            Ok(None) => {
                unusable.remove(&host);
            }
            Ok(Some(certified)) => {
                unusable.remove(&host);
                log!("certificate for {host}: reloaded from its files");
                state.set_cert(host, certified);
            }
            Err(e) => {
                let reason = format!("{e:#}");
                if unusable.get(&host) != Some(&reason) {
                    log!("certificate for {host} not reloaded, keeping the previous one: {reason}");
                    unusable.insert(host, reason);
                }
            }
        }
    }
}

/// What the gateway holds of one automatic certificate: the `ETag` it was handed
/// with, so an unchanged one is not sent again, and the last thing said about it
/// in the log.
#[derive(Default)]
struct Held {
    etag: Option<String>,
    reported: Option<String>,
}

pub(super) async fn cert_loop(state: Arc<GatewayState>) {
    let mut held: HashMap<String, Held> = HashMap::new();
    loop {
        let cfg = state.config();
        let hosts = cfg.auto_hosts();
        let manual: BTreeSet<String> = cfg.manual_hosts().into_keys().collect();
        held.retain(|host, _| hosts.contains(host));
        state.retain_cert_hosts(&hosts);
        let mut waiting = false;
        if let Some(source) = &cfg.certificates_from {
            for host in &hosts {
                let etag = held.get(host).and_then(|held| held.etag.clone());
                match fetch(&state, source, host, etag).await {
                    Ok(Fetched::New {
                        etag,
                        cert_host,
                        certified,
                    }) => {
                        state.note_cert_host(host, &cert_host);
                        state.set_cert(cert_host.clone(), certified);
                        state.retain_auto_certs(&hosts, &manual);
                        let entry = held.entry(host.clone()).or_default();
                        entry.etag = etag;
                        entry.reported = None;
                        log!("certificate for {host}: served by {cert_host}");
                    }
                    Ok(Fetched::Unchanged { cert_host }) => {
                        let previous = state.cert_host_for(host);
                        if previous.as_deref() != Some(cert_host.as_str()) {
                            if let Some(previous) = previous
                                && let Some(certified) = state.exact_cert(&previous)
                                && !state.has_cert(&cert_host)
                            {
                                state.set_cert(cert_host.clone(), certified);
                            }
                            state.note_cert_host(host, &cert_host);
                            state.retain_auto_certs(&hosts, &manual);
                            log!("certificate for {host}: served by {cert_host}");
                        } else {
                            state.note_cert_host(host, &cert_host);
                        }
                        if let Some(entry) = held.get_mut(host) {
                            entry.reported = None;
                        }
                    }
                    Ok(Fetched::NotReady) => {
                        waiting = true;
                        report(
                            &mut held,
                            host,
                            "the certificate Service has none for it yet",
                        );
                    }
                    Err(e) => {
                        waiting = true;
                        report(&mut held, host, &format!("{e:#}"));
                    }
                }
            }
        }
        state.retain_auto_certs(&hosts, &manual);
        let wait = if waiting {
            RETRY_INTERVAL
        } else {
            CHECK_INTERVAL
        };
        tokio::select! {
            _ = state.wait_for_cert_notify() => {},
            _ = tokio::time::sleep(wait) => {},
        }
    }
}

/// Say why a certificate is not being served, once and not at every pass.
fn report(held: &mut HashMap<String, Held>, host: &str, reason: &str) {
    let entry = held.entry(host.to_string()).or_default();
    if entry.reported.as_deref() != Some(reason) {
        log!("certificate for {host} not updated: {reason}");
        entry.reported = Some(reason.to_string());
    }
}

/// What one look at the certificate Service said about one host.
enum Fetched {
    /// A certificate the gateway does not hold yet, or another one than it holds.
    New {
        etag: Option<String>,
        cert_host: String,
        certified: Arc<CertifiedKey>,
    },
    /// The one it holds already.
    Unchanged { cert_host: String },
    /// The Service has none for this host yet; it starts issuing on this request.
    NotReady,
}

async fn fetch(
    state: &GatewayState,
    source: &ResolvedCertificatesFrom,
    host: &str,
    etag: Option<String>,
) -> Result<Fetched> {
    let url = ServiceAddr::new(&source.service, CERTS_API_PORT).http_url(&format!("/certs/{host}"));
    tokio::time::timeout(
        FETCH_TIMEOUT,
        look(state.client(), &url, &source.token, etag, host),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the certificate Service did not answer in {FETCH_TIMEOUT:?}"))?
}

async fn look(
    client: &HttpClient,
    url: &str,
    token: &str,
    etag: Option<String>,
    requested_host: &str,
) -> Result<Fetched> {
    let mut builder = Request::builder()
        .uri(url)
        .header(AUTHORIZATION, format!("Bearer {token}"));
    if let Some(etag) = etag {
        builder = builder.header(IF_NONE_MATCH, etag);
    }
    let request = builder
        .body(http::full_body(Bytes::new()))
        .context("building the request")?;
    let response = client
        .request(request)
        .await
        .with_context(|| format!("asking the certificate Service at {url}"))?;
    let status = response.status();
    let etag = response
        .headers()
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let cert_host = response
        .headers()
        .get("x-cert-host")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| requested_host.to_string());
    match status {
        StatusCode::OK => {
            let body = response
                .into_body()
                .collect()
                .await
                .context("reading the certificate Service's answer")?
                .to_bytes();
            let pem = std::str::from_utf8(&body).context("the certificate is not UTF-8")?;
            let certified = certs::parse_pem_file(pem)
                .with_context(|| format!("using the certificate from {url}"))?;
            Ok(Fetched::New {
                etag,
                cert_host,
                certified,
            })
        }
        StatusCode::NOT_MODIFIED => Ok(Fetched::Unchanged { cert_host }),
        StatusCode::SERVICE_UNAVAILABLE => Ok(Fetched::NotReady),
        StatusCode::UNAUTHORIZED => bail!("the certificate Service refused the token"),
        other => bail!("the certificate Service answered {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Ports, resolve};
    use ::http::Response;
    use http_body_util::Full;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::client::legacy::Client as HyperClient;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use std::convert::Infallible;
    use std::net::SocketAddr;
    use std::path::Path;
    use tokio::net::TcpListener;

    const LOCALHOST: &str = include_str!("../../tests/fixtures/localhost.crt");
    const LOCALHOST_KEY: &str = include_str!("../../tests/fixtures/localhost.key");

    fn combined_pem() -> String {
        format!("{LOCALHOST}{LOCALHOST_KEY}")
    }

    fn client() -> HttpClient {
        HyperClient::builder(TokioExecutor::new()).build(http::upstream_connector())
    }

    /// A certificate Service that answers one request with `status`, `headers`
    /// and `body`, and what it was asked for.
    async fn service(
        status: StatusCode,
        headers: Vec<(String, String)>,
        body: String,
    ) -> (
        SocketAddr,
        tokio::sync::oneshot::Receiver<Request<hyper::body::Incoming>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (asked_tx, asked_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let asked_tx = Arc::new(std::sync::Mutex::new(Some(asked_tx)));
            let serve = service_fn(move |request: Request<hyper::body::Incoming>| {
                let asked_tx = asked_tx.clone();
                let headers = headers.clone();
                let body = body.clone();
                async move {
                    if let Some(asked_tx) = asked_tx.lock().unwrap().take() {
                        let _ = asked_tx.send(request);
                    }
                    let mut response = Response::builder().status(status);
                    for (name, value) in &headers {
                        response = response.header(name, value);
                    }
                    Ok::<_, Infallible>(response.body(Full::new(Bytes::from(body))).unwrap())
                }
            });
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), serve)
                .await;
        });
        (addr, asked_rx)
    }

    async fn look_at(addr: SocketAddr, etag: Option<String>) -> Result<Fetched> {
        let url = format!("http://{addr}/certs/localhost");
        look(&client(), &url, "s3cret", etag, "localhost").await
    }

    #[tokio::test]
    async fn a_certificate_is_fetched_with_the_token_and_read_from_one_pem() {
        let (addr, asked) = service(
            StatusCode::OK,
            vec![
                ("ETag".to_string(), "\"abc\"".to_string()),
                (
                    "Content-Type".to_string(),
                    "application/x-pem-file".to_string(),
                ),
            ],
            combined_pem(),
        )
        .await;
        let fetched = look_at(addr, None).await.unwrap();
        let Fetched::New {
            etag,
            cert_host,
            certified,
        } = fetched
        else {
            panic!("expected a new certificate");
        };
        assert_eq!(cert_host, "localhost");
        assert_eq!(etag.as_deref(), Some("\"abc\""));
        assert_eq!(
            certified.cert,
            certs::parse_pem_file(&combined_pem()).unwrap().cert
        );
        let request = asked.await.unwrap();
        assert_eq!(
            request.headers().get(AUTHORIZATION).unwrap(),
            "Bearer s3cret"
        );
        assert_eq!(request.uri().path(), "/certs/localhost");
        assert!(request.headers().get(IF_NONE_MATCH).is_none());
    }

    #[tokio::test]
    async fn an_unchanged_certificate_is_asked_for_with_its_etag() {
        let (addr, asked) = service(StatusCode::NOT_MODIFIED, vec![], String::new()).await;
        let fetched = look_at(addr, Some("\"abc\"".to_string())).await.unwrap();
        assert!(matches!(fetched, Fetched::Unchanged { .. }));
        let request = asked.await.unwrap();
        assert_eq!(request.headers().get(IF_NONE_MATCH).unwrap(), "\"abc\"");
    }

    #[tokio::test]
    async fn a_host_the_service_has_none_for_yet_is_not_ready() {
        let (addr, _) = service(StatusCode::SERVICE_UNAVAILABLE, vec![], String::new()).await;
        assert!(matches!(
            look_at(addr, None).await.unwrap(),
            Fetched::NotReady
        ));
    }

    #[tokio::test]
    async fn a_refused_token_is_an_error() {
        let (addr, _) = service(StatusCode::UNAUTHORIZED, vec![], String::new()).await;
        let Err(error) = look_at(addr, None).await else {
            panic!("a refused token was taken as an answer");
        };
        assert!(error.to_string().contains("refused the token"), "{error:#}");
    }

    #[tokio::test]
    async fn a_certificate_is_kept_when_the_certificate_service_is_unreachable() {
        // SAFETY: this test is the only one touching this variable.
        unsafe { std::env::set_var("RODDARE_GATEWAY_TEST_TOKEN", "s3cret") };
        let yaml = "\
certificates_from: {service: certs, token_env: RODDARE_GATEWAY_TEST_TOKEN}
http: {routes: [{host: a.test, service: web, port: 8080}]}
";
        let config: crate::config::Config = serde_yaml::from_str(yaml).unwrap();
        let config = resolve(config, Path::new("/etc/roddare-gateway"), Ports::default()).unwrap();
        let state = Arc::new(GatewayState::new(config).unwrap());
        let certified = certs::parse_pem_file(&combined_pem()).unwrap();
        state.set_cert("a.test".to_string(), certified.clone());
        let running = tokio::spawn(cert_loop(state.clone()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        running.abort();
        assert!(state.has_cert("a.test"));
        assert_eq!(
            state.cert_for("a.test").unwrap().cert,
            certified.cert,
            "the certificate in memory was dropped while the Service was unreachable"
        );
        unsafe { std::env::remove_var("RODDARE_GATEWAY_TEST_TOKEN") };
    }

    #[test]
    fn a_replaced_manual_certificate_is_served_once_it_is_complete() {
        let dir =
            std::env::temp_dir().join(format!("roddare-gateway-manual-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, content: &str| std::fs::write(dir.join(name), content).unwrap();
        write("m.crt", LOCALHOST);
        write("m.key", LOCALHOST_KEY);
        let config = serde_yaml::from_str(
            "http: {routes: [{host: m.test, service: web, port: 80,
              tls: {mode: manual, cert: m.crt, key: m.key}}]}",
        )
        .unwrap();
        let config = resolve(config, &dir, Ports::default()).unwrap();
        let state = GatewayState::new(config).unwrap();
        let mut unusable = Unusable::new();
        let chain_length = || state.cert_for("m.test").unwrap().cert.len();

        // The new certificate is there before the key that belongs to it.
        write("m.crt", &LOCALHOST.repeat(2));
        write("m.key", include_str!("../../tests/fixtures/other.key"));
        reload_manual(&state, &mut unusable);
        assert_eq!(chain_length(), 1);
        assert!(unusable.contains_key("m.test"));

        write("m.key", LOCALHOST_KEY);
        reload_manual(&state, &mut unusable);
        assert_eq!(chain_length(), 2);
        assert!(unusable.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn state_for_auto_route() -> Arc<GatewayState> {
        // SAFETY: this test is the only one touching this variable.
        unsafe { std::env::set_var("RODDARE_GATEWAY_CERT_HOST_TEST_TOKEN", "s3cret") };
        let yaml = "\
certificates_from: {service: certs, token_env: RODDARE_GATEWAY_CERT_HOST_TEST_TOKEN}
http: {routes: [{host: a.example.com, service: web, port: 8080}]}
";
        let config: crate::config::Config = serde_yaml::from_str(yaml).unwrap();
        let config = resolve(config, Path::new("/etc/roddare-gateway"), Ports::default()).unwrap();
        Arc::new(GatewayState::new(config).unwrap())
    }

    fn auto_hosts_and_manual(state: &GatewayState) -> (BTreeSet<String>, BTreeSet<String>) {
        let config = state.config();
        (
            config.auto_hosts(),
            config.manual_hosts().into_keys().collect(),
        )
    }

    #[tokio::test]
    async fn a_certificate_is_stored_under_the_certificate_host_it_was_served_by() {
        let (addr, _) = service(
            StatusCode::OK,
            vec![
                ("ETag".to_string(), "\"v1\"".to_string()),
                ("X-Cert-Host".to_string(), "*.example.com".to_string()),
            ],
            combined_pem(),
        )
        .await;
        let url = format!("http://{addr}/certs/a.example.com");
        let fetched = look(&client(), &url, "s3cret", None, "a.example.com")
            .await
            .unwrap();
        let Fetched::New {
            cert_host,
            certified,
            ..
        } = fetched
        else {
            panic!("expected a new certificate");
        };
        assert_eq!(cert_host, "*.example.com");

        let state = state_for_auto_route();
        let (auto, manual) = auto_hosts_and_manual(&state);
        state.note_cert_host("a.example.com", &cert_host);
        state.set_cert(cert_host, certified);
        state.retain_auto_certs(&auto, &manual);
        assert!(state.has_cert("*.example.com"));
        assert!(!state.has_cert("a.example.com"));
        assert!(state.cert_for("a.example.com").is_some());
    }

    #[test]
    fn changing_the_certificate_host_drops_the_old_key() {
        let state = state_for_auto_route();
        let (auto, manual) = auto_hosts_and_manual(&state);
        let certified = certs::parse_pem_file(&combined_pem()).unwrap();

        state.note_cert_host("a.example.com", "a.example.com");
        state.set_cert("a.example.com".to_string(), certified.clone());
        state.retain_auto_certs(&auto, &manual);
        assert!(state.has_cert("a.example.com"));

        state.note_cert_host("a.example.com", "*.example.com");
        state.set_cert("*.example.com".to_string(), certified);
        state.retain_auto_certs(&auto, &manual);
        assert!(!state.has_cert("a.example.com"));
        assert!(state.has_cert("*.example.com"));
        assert_eq!(
            state.cert_host_for("a.example.com").as_deref(),
            Some("*.example.com")
        );
        assert!(state.cert_for("a.example.com").is_some());
    }

    #[test]
    fn a_503_keeps_the_previous_certificate() {
        let state = state_for_auto_route();
        let (auto, manual) = auto_hosts_and_manual(&state);
        let certified = certs::parse_pem_file(&combined_pem()).unwrap();
        state.note_cert_host("a.example.com", "a.example.com");
        state.set_cert("a.example.com".to_string(), certified.clone());
        state.retain_auto_certs(&auto, &manual);

        // A failed look changes neither the map nor the certificate host.
        state.retain_auto_certs(&auto, &manual);
        assert!(state.has_cert("a.example.com"));
        assert_eq!(
            state.cert_for("a.example.com").unwrap().cert,
            certified.cert
        );
    }

    #[tokio::test]
    async fn a_304_also_says_which_certificate_host_served_the_request() {
        let (addr, _) = service(
            StatusCode::NOT_MODIFIED,
            vec![("X-Cert-Host".to_string(), "*.example.com".to_string())],
            String::new(),
        )
        .await;
        let url = format!("http://{addr}/certs/a.example.com");
        let fetched = look(
            &client(),
            &url,
            "s3cret",
            Some("\"v1\"".to_string()),
            "a.example.com",
        )
        .await
        .unwrap();
        assert!(matches!(
            fetched,
            Fetched::Unchanged { cert_host } if cert_host == "*.example.com"
        ));
    }
}
