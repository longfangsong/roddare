//! Certificate lifecycle: building the serving map, ACME renewal, and logging
//! certificate status.

use crate::acme;
use crate::address::ServiceAddr;
use crate::certs::{
    PemPair, StoredCert, load_manual, load_manual_if_changed, load_stored, save_cert,
};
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
/// stops during a renewal; whether one is due is left to the cert loop.
pub(super) fn build_cert_map(
    config: &ResolvedConfig,
    existing: Option<&HashMap<String, Arc<CertifiedKey>>>,
) -> Result<HashMap<String, Arc<CertifiedKey>>> {
    let mut map = HashMap::new();
    for (host, paths) in config.manual_hosts() {
        let certified = load_manual(&paths)
            .with_context(|| format!("loading manual certificate for {host}"))?;
        map.insert(host, certified);
    }
    for host in config.auto_hosts() {
        let certified = load_stored(&config.acme.storage_dir, &host)
            .map(|stored| stored.certified)
            .or_else(|| existing.and_then(|certs| certs.get(&host).cloned()));
        if let Some(certified) = certified {
            map.insert(host, certified);
        }
    }
    Ok(map)
}

/// Say where every automatic certificate stands. Not part of building the map,
/// which is repeated for a configuration that is refused.
pub(super) fn log_status(state: &GatewayState) {
    let config = state.config();
    let now = SystemTime::now();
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
            }
            None if state.has_cert(&host) => {
                log!("certificate for {host}: in memory (no stored file)");
            }
            None => log!("certificate for {host}: none yet"),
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
    fn a_replaced_manual_certificate_is_served_once_it_is_complete() {
        const LOCALHOST: &str = include_str!("../../tests/fixtures/localhost.crt");
        const LOCALHOST_KEY: &str = include_str!("../../tests/fixtures/localhost.key");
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
