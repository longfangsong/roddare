//! The running gateway: startup and config reload, the gateway state the
//! listeners read, and certificate management.

mod certificates;
mod http;
mod listeners;
mod tcp;
mod udp;

use crate::address::ServiceAddr;
use crate::certs::{CertMap, SniResolver, lookup_cert};
use crate::config::{self, Ports, ResolvedConfig};
use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use rustls::server::ResolvesServerCert;
use rustls::sign::CertifiedKey;
use std::collections::{BTreeSet, HashMap};
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_rustls::TlsAcceptor;

pub(crate) type GatewayBody = UnsyncBoxBody<Bytes, Box<dyn Error + Send + Sync>>;
pub(crate) type HttpClient = HyperClient<HttpConnector, GatewayBody>;

/// How long until a refused configuration is tried again. What it lacked may have
/// come since without the file changing: a certificate, or a port that was taken.
const RETRY_REJECTED: Duration = Duration::from_secs(10);

/// The configuration file as it is now, which could not be applied.
struct Rejected {
    reason: String,
    at: Instant,
}

pub struct GatewayState {
    config: RwLock<Arc<ResolvedConfig>>,
    certs: CertMap,
    /// The certificate host each requested route host is served by.
    cert_hosts: RwLock<HashMap<String, String>>,
    client: HttpClient,
    tls: TlsAcceptor,
    cert_notify: Notify,
    config_notify: Notify,
}

impl GatewayState {
    pub fn new(config: ResolvedConfig) -> Result<Self> {
        let certs: CertMap = Arc::new(RwLock::new(certificates::build_cert_map(
            &config, None, None,
        )?));
        let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let resolver = Arc::new(SniResolver {
            certs: certs.clone(),
        }) as Arc<dyn ResolvesServerCert>;
        let tls_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("selecting TLS protocol versions")?
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        let client = HyperClient::builder(TokioExecutor::new()).build(http::upstream_connector());
        Ok(GatewayState {
            config: RwLock::new(Arc::new(config)),
            certs,
            cert_hosts: RwLock::new(HashMap::new()),
            client,
            tls: TlsAcceptor::from(Arc::new(tls_config)),
            cert_notify: Notify::new(),
            config_notify: Notify::new(),
        })
    }

    pub fn config(&self) -> Arc<ResolvedConfig> {
        self.config.read().unwrap().clone()
    }

    pub fn set_config(&self, config: ResolvedConfig, certs: HashMap<String, Arc<CertifiedKey>>) {
        let auto_hosts = config.auto_hosts();
        self.cert_hosts
            .write()
            .unwrap()
            .retain(|host, _| auto_hosts.contains(host));
        *self.config.write().unwrap() = Arc::new(config);
        *self.certs.write().unwrap() = certs;
    }

    pub fn certs_snapshot(&self) -> HashMap<String, Arc<CertifiedKey>> {
        self.certs.read().unwrap().clone()
    }

    pub fn cert_hosts_snapshot(&self) -> HashMap<String, String> {
        self.cert_hosts.read().unwrap().clone()
    }

    pub fn cert_host_for(&self, host: &str) -> Option<String> {
        self.cert_hosts.read().unwrap().get(host).cloned()
    }

    pub fn note_cert_host(&self, request_host: &str, cert_host: &str) {
        self.cert_hosts
            .write()
            .unwrap()
            .insert(request_host.to_string(), cert_host.to_string());
    }

    pub fn retain_cert_hosts(&self, auto_hosts: &BTreeSet<String>) {
        self.cert_hosts
            .write()
            .unwrap()
            .retain(|host, _| auto_hosts.contains(host));
    }

    /// Keep the certificates of the current automatic hosts and the manual
    /// hosts, dropping any key no request points to any more.
    pub fn retain_auto_certs(
        &self,
        auto_hosts: &BTreeSet<String>,
        manual_hosts: &BTreeSet<String>,
    ) {
        let desired: std::collections::HashSet<String> = {
            let cert_hosts = self.cert_hosts.read().unwrap();
            auto_hosts
                .iter()
                .map(|host| {
                    cert_hosts
                        .get(host)
                        .cloned()
                        .unwrap_or_else(|| host.clone())
                })
                .collect()
        };
        self.certs
            .write()
            .unwrap()
            .retain(|key, _| desired.contains(key) || manual_hosts.contains(key));
    }

    /// The certificate a client asking for `host` is served, a wildcard's
    /// included.
    pub fn cert_for(&self, host: &str) -> Option<Arc<CertifiedKey>> {
        lookup_cert(&self.certs.read().unwrap(), host)
    }

    /// The certificate stored under exactly this key.
    pub fn exact_cert(&self, host: &str) -> Option<Arc<CertifiedKey>> {
        self.certs.read().unwrap().get(host).cloned()
    }

    /// Whether there is a certificate for exactly this key.
    pub fn has_cert(&self, host: &str) -> bool {
        self.certs.read().unwrap().contains_key(host)
    }

    pub fn set_cert(&self, host: String, certified: Arc<CertifiedKey>) {
        self.certs.write().unwrap().insert(host, certified);
    }

    pub fn client(&self) -> &HttpClient {
        &self.client
    }

    pub fn tls(&self) -> TlsAcceptor {
        self.tls.clone()
    }

    pub fn notify_certs(&self) {
        self.cert_notify.notify_one();
    }

    pub async fn wait_for_cert_notify(&self) {
        self.cert_notify.notified().await;
    }

    pub fn notify_config(&self) {
        self.config_notify.notify_one();
    }

    pub async fn wait_for_config_notify(&self) {
        self.config_notify.notified().await;
    }
}

pub async fn run(config_path: PathBuf, ports: Ports) -> Result<()> {
    let initial = config::load(&config_path, ports)?;
    let state = Arc::new(GatewayState::new(initial.clone())?);
    let mut listeners = listeners::ListenerSet::default();
    let prepared = listeners.prepare(&initial).await?;
    listeners.commit(prepared, &state);
    log!(
        "started with {} HTTP route(s), {} TCP route(s), {} UDP route(s)",
        initial.http_routes.len(),
        initial.tcp_routes.len(),
        initial.udp_routes.len()
    );
    log_routes(&initial);
    certificates::log_status(&state);

    let cert_shared = state.clone();
    tokio::spawn(async move {
        certificates::cert_loop(cert_shared).await;
    });
    state.notify_certs();
    let forwarding_state = state.clone();
    tokio::spawn(async move {
        crate::forwarding::run(forwarding_state).await;
    });

    let mut last_text = std::fs::read_to_string(&config_path)
        .with_context(|| format!("reading gateway config {}", config_path.display()))?;
    let mut rejected: Option<Rejected> = None;
    let mut unusable = certificates::Unusable::new();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        certificates::reload_manual(&state, &mut unusable);
        let Ok(text) = std::fs::read_to_string(&config_path) else {
            continue;
        };
        let changed = text != last_text;
        let retry = rejected
            .as_ref()
            .is_some_and(|rejected| rejected.at.elapsed() >= RETRY_REJECTED);
        if !changed && !retry {
            continue;
        }
        last_text = text;
        let applied = match config::load(&config_path, ports) {
            Ok(new_config) => apply_config(&state, &mut listeners, new_config).await,
            Err(e) => Err(e),
        };
        match applied {
            Ok(()) => {
                rejected = None;
                let cfg = state.config();
                log!(
                    "config reloaded: {} HTTP route(s), {} TCP route(s), {} UDP route(s)",
                    cfg.http_routes.len(),
                    cfg.tcp_routes.len(),
                    cfg.udp_routes.len()
                );
                log_routes(&cfg);
                certificates::log_status(&state);
            }
            Err(e) => {
                let reason = format!("{e:#}");
                if changed || rejected.is_none_or(|rejected| rejected.reason != reason) {
                    log!("config rejected, keeping previous routes: {reason}");
                }
                rejected = Some(Rejected {
                    reason,
                    at: Instant::now(),
                });
            }
        }
    }
}

async fn apply_config(
    state: &Arc<GatewayState>,
    listeners: &mut listeners::ListenerSet,
    new_config: ResolvedConfig,
) -> Result<()> {
    let existing = state.certs_snapshot();
    let cert_hosts = state.cert_hosts_snapshot();
    let new_certs = certificates::build_cert_map(&new_config, Some(&existing), Some(&cert_hosts))?;
    let prepared = listeners.prepare(&new_config).await?;
    state.set_config(new_config.clone(), new_certs);
    listeners.commit(prepared, state);
    state.notify_certs();
    state.notify_config();
    Ok(())
}

fn log_routes(config: &ResolvedConfig) {
    for route in &config.http_routes {
        log!(
            "  http {}://{}{} -> {}",
            route.tls.scheme(),
            route.host,
            route.path.as_deref().unwrap_or_default(),
            ServiceAddr::new(&route.service, route.port)
        );
    }
    for route in &config.tcp_routes {
        log!(
            "  tcp :{}{} -> {}",
            route.listen,
            route
                .sni
                .as_ref()
                .map(|s| format!(" (sni {s})"))
                .unwrap_or_default(),
            ServiceAddr::new(&route.service, route.port)
        );
    }
    for route in &config.udp_routes {
        log!(
            "  udp :{} -> {}",
            route.listen,
            ServiceAddr::new(&route.service, route.port)
        );
    }
}
