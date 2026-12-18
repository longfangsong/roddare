//! Certificate lifecycle: building the serving map, ACME renewal, logging
//! certificate status, and generated-subdomain CNAMEs.

use crate::acme;
use crate::address::ServiceAddr;
use crate::certs::{load_manual, load_stored, save_cert};
use crate::config::ResolvedConfig;
use crate::dns;
use crate::runtime::GatewayState;
use anyhow::{Context, Result};
use rustls::sign::CertifiedKey;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Load every route's certificate into the serving map. Stored ACME
/// certificates are always served (even when renewal is due) so traffic never
/// stops during a renewal; whether one is due is logged and left to the
/// cert loop.
pub(super) fn build_cert_map(
    config: &ResolvedConfig,
    existing: Option<&HashMap<String, Arc<CertifiedKey>>>,
) -> Result<HashMap<String, Arc<CertifiedKey>>> {
    let now = SystemTime::now();
    let mut map = HashMap::new();
    for (host, paths) in config.manual_hosts() {
        let certified = load_manual(&paths)
            .with_context(|| format!("loading manual certificate for {host}"))?;
        map.insert(host, certified);
    }
    for host in config.auto_hosts() {
        match load_stored(&config.acme.storage_dir, &host) {
            Some(stored) => {
                let status = if stored.needs_renewal(now) {
                    "renewal due"
                } else {
                    "not due for renewal"
                };
                log!(
                    "certificate for {host}: stored, expires at {} ({status})",
                    stored.expires_at_unix()
                );
                map.insert(host, stored.certified);
            }
            None => match existing.and_then(|certs| certs.get(&host).cloned()) {
                Some(certified) => {
                    log!("certificate for {host}: in memory (no stored file)");
                    map.insert(host, certified);
                }
                None => log!("certificate for {host}: none yet"),
            },
        }
    }
    Ok(map)
}

pub(super) fn log_routes(config: &ResolvedConfig) {
    for route in &config.http_routes {
        log!(
            "  http {}://{} -> {}",
            route.tls.scheme(),
            route.host,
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

pub(super) async fn cert_loop(state: Arc<GatewayState>) {
    loop {
        let cfg = state.config();
        let provider = dns::provider_from_config(&cfg.acme.dns_provider);
        let mut failed = false;
        for host in cfg.auto_hosts() {
            if let Some(stored) = load_stored(&cfg.acme.storage_dir, &host) {
                if !stored.needs_renewal(SystemTime::now()) {
                    if !state.has_cert(&host) {
                        state.set_cert(host.clone(), stored.certified);
                    }
                    continue;
                }
                log!(
                    "renewing certificate for {host} (expires at {})",
                    stored.expires_at_unix()
                );
            } else {
                log!("requesting certificate for {host}");
            }
            match acme::issue_certificate(&cfg.acme, provider.as_deref(), state.challenges(), &host)
                .await
            {
                Ok(pair) => match save_cert(&cfg.acme.storage_dir, &host, &pair) {
                    Ok(stored) => {
                        log!(
                            "certificate for {host} issued, expires at {}",
                            stored.expires_at_unix()
                        );
                        state.set_cert(host.clone(), stored.certified);
                    }
                    Err(e) => {
                        log!("saving certificate for {host} failed: {e:#}");
                        failed = true;
                    }
                },
                Err(e) => {
                    log!("certificate for {host} failed: {e:#}");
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
            _ = state.wait_for_cert_notify() => {},
            _ = tokio::time::sleep(wait) => {},
        }
    }
}

pub(super) fn spawn_cnames(config: &ResolvedConfig) {
    let Some(provider) = dns::provider_from_config(&config.acme.dns_provider) else {
        return;
    };
    if !provider.supports_cname() {
        return;
    }
    let Some(base) = config.base_domain.clone() else {
        return;
    };
    let hosts = config.cname_hosts();
    if hosts.is_empty() {
        return;
    }
    tokio::spawn(async move {
        for host in hosts {
            if let Err(e) = provider.ensure_cname(&host, &base).await {
                log!("ensuring CNAME for {host} failed: {e:#}");
            }
        }
    });
}
