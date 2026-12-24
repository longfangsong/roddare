//! Certificate lifecycle: building the serving map, ACME renewal, and logging
//! certificate status.

use crate::acme;
use crate::address::ServiceAddr;
use crate::certs::{PemPair, StoredCert, load_manual, load_stored, save_cert};
use crate::config::{ResolvedAcme, ResolvedConfig};
use crate::dns::{self, DnsHooks};
use crate::runtime::GatewayState;
use anyhow::{Context, Result};
use rustls::sign::CertifiedKey;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// How long getting one certificate may take. Every step that is expected to wait
/// has its own, shorter limit; this one is for a CA that stops answering, which
/// would keep every other certificate from being renewed.
const ISSUE_TIMEOUT: Duration = Duration::from_secs(1800);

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

/// Certificates that were issued but could not be stored, by host. They are served
/// from memory and stored later: a CA issues only a few for the same name before it
/// refuses, so asking for another each time would soon leave the host with none.
type Unsaved = HashMap<String, PemPair>;

pub(super) async fn cert_loop(state: Arc<GatewayState>) {
    let mut unsaved = Unsaved::new();
    loop {
        let cfg = state.config();
        let provider = dns::provider_from_config(&cfg.acme.dns_provider);
        let hosts = cfg.auto_hosts();
        unsaved.retain(|host, _| hosts.contains(host));
        let mut failed = false;
        for host in hosts {
            if let Err(e) =
                ensure_certificate(&state, &cfg.acme, provider.as_deref(), &host, &mut unsaved)
                    .await
            {
                log!("certificate for {host} failed: {e:#}");
                failed = true;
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

/// Serve a certificate for `host` that is not due for renewal, asking the CA for
/// one only when there is none.
async fn ensure_certificate(
    state: &GatewayState,
    acme: &ResolvedAcme,
    provider: Option<&dyn DnsHooks>,
    host: &str,
    unsaved: &mut Unsaved,
) -> Result<()> {
    let now = SystemTime::now();
    if let Some(pair) = unsaved.remove(host)
        && !StoredCert::from_pem(&pair)?.needs_renewal(now)
    {
        return serve_and_save(state, &acme.storage_dir, host, pair, unsaved);
    }
    match load_stored(&acme.storage_dir, host) {
        Some(stored) if !stored.needs_renewal(now) => {
            if !state.has_cert(host) {
                state.set_cert(host.to_string(), stored.certified);
            }
            return Ok(());
        }
        Some(stored) => log!(
            "renewing certificate for {host} (expires at {})",
            stored.expires_at_unix()
        ),
        None => log!("requesting certificate for {host}"),
    }
    let issue = acme::issue_certificate(acme, provider, state.challenges(), host);
    let pair = tokio::time::timeout(ISSUE_TIMEOUT, issue)
        .await
        .context("the CA did not finish in time")??;
    log!("certificate for {host} issued");
    serve_and_save(state, &acme.storage_dir, host, pair, unsaved)
}

fn serve_and_save(
    state: &GatewayState,
    storage_dir: &Path,
    host: &str,
    pair: PemPair,
    unsaved: &mut Unsaved,
) -> Result<()> {
    let issued = StoredCert::from_pem(&pair)?;
    state.set_cert(host.to_string(), issued.certified);
    save_cert(storage_dir, host, &pair)
        .inspect_err(|_| {
            unsaved.insert(host.to_string(), pair);
        })
        .context("serving it from memory, because it could not be stored")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Ports, resolve};

    #[test]
    fn a_certificate_that_could_not_be_stored_is_served_and_kept() {
        let dir =
            std::env::temp_dir().join(format!("roddare-gateway-unsaved-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = resolve(Default::default(), &dir, Ports::default()).unwrap();
        let state = GatewayState::new(config).unwrap();
        let pair = PemPair {
            cert: include_str!("../../tests/fixtures/localhost.crt").to_string(),
            key: include_str!("../../tests/fixtures/localhost.key").to_string(),
        };
        let mut unsaved = Unsaved::new();

        // A file where the directory should be.
        let storage = dir.join("certs");
        std::fs::write(&storage, "").unwrap();
        serve_and_save(&state, &storage, "localhost", pair, &mut unsaved).unwrap_err();
        assert!(state.has_cert("localhost"));
        let pair = unsaved.remove("localhost").expect("kept for later");

        std::fs::remove_file(&storage).unwrap();
        serve_and_save(&state, &storage, "localhost", pair, &mut unsaved).unwrap();
        assert!(unsaved.is_empty());
        assert!(load_stored(&storage, "localhost").is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
