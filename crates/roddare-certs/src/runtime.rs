//! The running certificate Service: what it holds in memory, and the loop that
//! issues, renews and writes certificates out.
//!
//! One pass issues whatever is missing or due, then writes every configured
//! certificate into its **Secret**. Nothing waits for the Coordinator: a write
//! that fails is made again on the next pass.

use crate::acme::{self, dns};
use crate::certs::PemPair;
use crate::challenges::Http01Challenges;
use crate::config::ResolvedConfig;
use crate::http;
use crate::secrets::SecretWriter;
use crate::volume::Volume;
use anyhow::{Context, Result};
use roddare_sdk::Client;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, watch};

/// How long getting one certificate may take. Every step that is expected to
/// wait has its own, shorter limit; this one is for a CA that stops answering,
/// which would keep every other certificate from being issued.
const ISSUE_TIMEOUT: Duration = Duration::from_secs(1800);

/// How long until certificates are looked at again when all is well. A renewal
/// is due weeks before it is needed, so an hour of delay costs nothing.
const CHECK_INTERVAL: Duration = Duration::from_secs(3600);

/// How long until a failed pass is tried again: a CA that was down, or a
/// Coordinator that was not reachable.
const RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// A host the API was asked for keeps being renewed for this long after the
/// last request: a caller that stops asking has given the certificate up.
const REQUEST_KEEPS: Duration = Duration::from_secs(7 * 24 * 3600);

pub struct CertsState {
    config: ResolvedConfig,
    volume: Arc<Volume>,
    challenges: Http01Challenges,
    secrets: SecretWriter,
    /// The certificate of each host, as issued or as loaded from the Volume.
    certs: RwLock<HashMap<String, PemPair>>,
    /// When each host the API was asked for was last asked for.
    requested: Mutex<BTreeMap<String, u64>>,
    /// Why the last attempt to issue each host failed, until a new one starts or
    /// the certificate arrives.
    failures: Mutex<HashMap<String, String>>,
    /// Bumped whenever a certificate arrives or an attempt ends, so that a
    /// caller waiting for one looks again.
    changed: watch::Sender<u64>,
    notify: Notify,
}

/// What waiting for a certificate ended with.
pub enum Waited {
    /// The certificate is there.
    Ready(PemPair),
    /// Issuing it failed; this is why.
    Failed(String),
    /// It is still not there after the wait.
    TimedOut,
}

impl CertsState {
    pub(crate) fn new(config: ResolvedConfig, volume: Arc<Volume>, client: Client) -> Self {
        let mut requested = BTreeMap::new();
        for (host, at) in volume.requested_hosts() {
            let cert_host = acme::certificate_host(&host, &config.acme);
            let entry = requested.entry(cert_host).or_insert(0);
            *entry = (*entry).max(at);
        }
        let mut certs = HashMap::new();
        let hosts: BTreeSet<String> = config
            .certificates
            .iter()
            .map(|certificate| acme::certificate_host(&certificate.host, &config.acme))
            .chain(requested.keys().cloned())
            .collect();
        for host in hosts {
            if let Some(pair) = volume.load_cert(&host) {
                certs.insert(host, pair);
            }
        }
        CertsState {
            secrets: SecretWriter::new(client, volume.clone()),
            config,
            volume,
            challenges: Http01Challenges::new(),
            certs: RwLock::new(certs),
            requested: Mutex::new(requested),
            failures: Mutex::new(HashMap::new()),
            changed: watch::channel(0u64).0,
            notify: Notify::new(),
        }
    }

    /// The certificate host for a host a caller wants served.
    pub fn certificate_host(&self, host: &str) -> String {
        acme::certificate_host(host, &self.config.acme)
    }

    /// The certificate of `host`, if there is one now.
    pub fn cert(&self, host: &str) -> Option<PemPair> {
        self.certs.read().unwrap().get(host).cloned()
    }

    pub(crate) fn set_cert(&self, host: &str, pair: PemPair) {
        self.certs.write().unwrap().insert(host.to_string(), pair);
        self.failures.lock().unwrap().remove(host);
        self.announce();
    }

    /// Note that the last attempt to issue `host` failed, so that a caller
    /// waiting for its certificate hears it instead of waiting on.
    pub(crate) fn record_failure(&self, host: &str, reason: &str) {
        self.failures
            .lock()
            .unwrap()
            .insert(host.to_string(), reason.to_string());
        self.announce();
    }

    fn announce(&self) {
        self.changed
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// Wait until `host` has a certificate, an attempt to issue it fails, or
    /// `wait` has passed.
    pub async fn wait_for_cert(&self, host: &str, wait: Duration) -> Waited {
        let deadline = tokio::time::Instant::now() + wait;
        let mut changed = self.changed.subscribe();
        loop {
            if let Some(pair) = self.cert(host) {
                return Waited::Ready(pair);
            }
            if let Some(reason) = self.failures.lock().unwrap().get(host).cloned() {
                return Waited::Failed(reason);
            }
            match tokio::time::timeout_at(deadline, changed.changed()).await {
                Ok(Ok(())) => {}
                // The wait is over, or there is nothing left to hear from.
                _ => return Waited::TimedOut,
            }
        }
    }

    /// The token the certificate API asks for; `None` leaves the API off.
    pub fn token(&self) -> Option<&str> {
        self.config.token.as_deref()
    }

    pub fn challenges(&self) -> &Http01Challenges {
        &self.challenges
    }

    /// Every host the API was asked for, with when it was last asked for.
    #[cfg(test)]
    pub fn asked_hosts(&self) -> BTreeMap<String, u64> {
        self.requested.lock().unwrap().clone()
    }

    /// A caller asked for `host`'s certificate: it is issued if it is missing,
    /// and kept renewed while it is asked for. Requests are recorded by the
    /// certificate host, so hosts sharing one wildcard share its renewal.
    pub fn request(&self, host: &str) -> Result<()> {
        let host = self.certificate_host(host);
        let now = unix_now();
        self.requested.lock().unwrap().insert(host.clone(), now);
        self.volume.record_request(&host, now)?;
        // Another attempt is about to be made: the last failure no longer
        // speaks for this host.
        self.failures.lock().unwrap().remove(&host);
        self.notify.notify_one();
        Ok(())
    }

    /// Every host that should have a certificate now.
    fn hosts(&self, now: SystemTime) -> BTreeSet<String> {
        let mut hosts: BTreeSet<String> = self
            .config
            .certificates
            .iter()
            .map(|certificate| self.certificate_host(&certificate.host))
            .collect();
        let kept_since = unix_secs(now).saturating_sub(REQUEST_KEEPS.as_secs());
        for (host, asked_at) in self.requested.lock().unwrap().iter() {
            if *asked_at >= kept_since {
                hosts.insert(host.clone());
            }
        }
        hosts
    }

    /// Say where every configured certificate stands.
    fn log_status(&self) {
        let now = SystemTime::now();
        for certificate in &self.config.certificates {
            let host = self.certificate_host(&certificate.host);
            match self.cert(&host) {
                Some(pair) if pair.needs_renewal(now) => {
                    log!("certificate for {host}: stored, renewal due");
                }
                Some(pair) => match pair.validity() {
                    Ok((_, not_after)) => log!(
                        "certificate for {host}: stored, expires at {}",
                        unix_secs(not_after)
                    ),
                    Err(e) => log!("certificate for {host}: stored, unreadable: {e:#}"),
                },
                None => log!("certificate for {host}: none yet"),
            }
        }
    }
}

/// Start the certificate Service: the HTTP listener on `listener`, and the loop
/// that issues and renews.
pub async fn run(
    config: ResolvedConfig,
    listener: tokio::net::TcpListener,
    client: Client,
) -> Result<()> {
    let volume = Arc::new(Volume::open(config.acme.storage_dir.clone())?);
    let state = Arc::new(CertsState::new(config, volume, client));
    state.log_status();
    tokio::spawn(http::serve(state.clone(), listener));
    cert_loop(state).await;
    Ok(())
}

async fn cert_loop(state: Arc<CertsState>) {
    loop {
        let failed = reconcile(&state).await;
        let wait = if failed {
            RETRY_INTERVAL
        } else {
            CHECK_INTERVAL
        };
        tokio::select! {
            _ = state.notify.notified() => {},
            _ = tokio::time::sleep(wait) => {},
        }
    }
}

/// One pass: issue what is missing or due, then write the certificates out.
/// Whether anything failed and should be tried again soon.
async fn reconcile(state: &CertsState) -> bool {
    let mut failed = false;
    for host in state.hosts(SystemTime::now()) {
        if let Err(e) = ensure_certificate(state, &host).await {
            let reason = format!("{e:#}");
            log!("certificate for {host} failed: {reason}");
            state.record_failure(&host, &reason);
            failed = true;
        }
    }
    for certificate in &state.config.certificates {
        let cert_host = state.certificate_host(&certificate.host);
        let Some(pair) = state.cert(&cert_host) else {
            continue;
        };
        if let Err(e) = state.secrets.write(&certificate.secret, &pair.pem()).await {
            log!(
                "writing Secret {} for {} failed: {e:#}",
                certificate.secret,
                certificate.host
            );
            failed = true;
        }
    }
    failed
}

async fn ensure_certificate(state: &CertsState, host: &str) -> Result<()> {
    let now = SystemTime::now();
    if let Some(pair) = state.cert(host) {
        if !pair.needs_renewal(now) {
            return Ok(());
        }
        log!("renewing certificate for {host}");
    } else {
        log!("requesting certificate for {host}");
    }
    let acme = &state.config.acme;
    let provider = dns::provider_from_config(&acme.dns_provider);
    let issue = acme::issue_certificate(acme, provider.as_deref(), &state.challenges, host);
    let pair = tokio::time::timeout(ISSUE_TIMEOUT, issue)
        .await
        .context("the CA did not finish in time")??;
    log!("certificate for {host} issued");
    state.set_cert(host, pair.clone());
    if let Err(e) = state.volume.save_cert(host, &pair) {
        log!("certificate for {host} could not be saved: {e:#}");
    }
    Ok(())
}

fn unix_now() -> u64 {
    unix_secs(SystemTime::now())
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Certificate, ChallengeMode, ResolvedAcme};

    fn state_with(name: &str, certificates: Vec<Certificate>) -> CertsState {
        let dir = std::env::temp_dir().join(format!("roddare-certs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = ResolvedConfig {
            acme: ResolvedAcme {
                email: None,
                challenge: ChallengeMode::Auto,
                storage_dir: dir,
                directory_url: String::new(),
                root_cert: None,
                dns_provider: None,
                wildcard: crate::config::WildcardMode::Auto,
            },
            token: None,
            certificates,
        };
        let volume = Arc::new(Volume::open(config.acme.storage_dir.clone()).unwrap());
        CertsState::new(config, volume, Client::at("127.0.0.1:1"))
    }

    /// The same Service, started again on the same Volume.
    fn restarted(state: CertsState) -> CertsState {
        let dir = state.volume.dir().to_path_buf();
        let config = state.config.clone();
        drop(state);
        let volume = Arc::new(Volume::open(dir).unwrap());
        CertsState::new(config, volume, Client::at("127.0.0.1:1"))
    }

    fn localhost() -> PemPair {
        PemPair {
            cert: include_str!("../tests/fixtures/localhost.crt").to_string(),
            key: include_str!("../tests/fixtures/localhost.key").to_string(),
        }
    }

    fn hy() -> Certificate {
        Certificate {
            host: "hy.example.com".to_string(),
            secret: "hy-cert".to_string(),
        }
    }

    #[test]
    fn a_configured_host_and_a_recently_asked_for_one_are_both_kept() {
        let state = state_with("hosts", vec![hy()]);
        state.request("asked.example.com").unwrap();
        let now = SystemTime::now();
        assert_eq!(
            state.hosts(now),
            BTreeSet::from([
                "asked.example.com".to_string(),
                "hy.example.com".to_string()
            ])
        );
        // Long after the last request, only the configured host is left.
        let much_later = now + REQUEST_KEEPS + Duration::from_secs(1);
        assert_eq!(
            state.hosts(much_later),
            BTreeSet::from(["hy.example.com".to_string()])
        );
        std::fs::remove_dir_all(state.volume.dir()).unwrap();
    }

    #[test]
    fn a_host_asked_for_once_is_still_kept_after_a_restart() {
        let state = state_with("asked", Vec::new());
        state.request("asked.example.com").unwrap();
        let reopened = restarted(state);
        assert_eq!(
            reopened.hosts(SystemTime::now()),
            BTreeSet::from(["asked.example.com".to_string()])
        );
        std::fs::remove_dir_all(reopened.volume.dir()).unwrap();
    }

    #[test]
    fn a_stored_certificate_is_there_from_the_start() {
        let state = state_with("stored", vec![hy()]);
        let pair = localhost();
        state.volume.save_cert("hy.example.com", &pair).unwrap();
        let reopened = restarted(state);
        assert_eq!(reopened.cert("hy.example.com"), Some(pair));
        std::fs::remove_dir_all(reopened.volume.dir()).unwrap();
    }
}
