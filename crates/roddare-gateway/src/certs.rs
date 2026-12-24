//! Certificate storage, PEM parsing and the SNI certificate resolver.

use crate::config::CertPaths;
use crate::hostname;
use crate::private_file::{make_private, write_private};
use anyhow::{Context, Result, bail};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use sanitise_file_name::{Options, sanitise_with_options};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type CertMap = Arc<RwLock<HashMap<String, Arc<CertifiedKey>>>>;

/// A certificate and its key in PEM form, as ACME returns them.
#[derive(Debug, Clone)]
pub struct PemPair {
    pub cert: String,
    pub key: String,
}

/// A certificate with the leaf's validity window.
#[derive(Debug, Clone)]
pub struct StoredCert {
    pub certified: Arc<CertifiedKey>,
    pub not_before: SystemTime,
    pub not_after: SystemTime,
}

impl StoredCert {
    pub fn from_pem(pair: &PemPair) -> Result<Self> {
        let certified = parse_certified_key(&pair.cert, &pair.key)?;
        let (not_before, not_after) = cert_validity(&pair.cert)?;
        Ok(StoredCert {
            certified,
            not_before,
            not_after,
        })
    }

    /// Renew once less than a third of the validity period remains: for a
    /// 90-day Let's Encrypt certificate that is after 60 days, and short-lived
    /// certificates still renew before they expire.
    pub fn needs_renewal(&self, now: SystemTime) -> bool {
        renewal_due(self.not_before, self.not_after, now)
    }

    pub fn expires_at_unix(&self) -> u64 {
        self.not_after
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }
}

pub fn renewal_due(not_before: SystemTime, not_after: SystemTime, now: SystemTime) -> bool {
    if now >= not_after {
        return true;
    }
    let total = not_after
        .duration_since(not_before)
        .unwrap_or(Duration::ZERO);
    let remaining = not_after.duration_since(now).unwrap_or(Duration::ZERO);
    remaining < total / 3
}

/// A certificate chain and its private key, ready for serving. A key that does
/// not belong to the certificate is an error here, not at a client's handshake.
pub fn parse_certified_key(cert_pem: &str, key_pem: &str) -> Result<Arc<CertifiedKey>> {
    let certs = parse_chain(cert_pem)?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).context("reading key PEM")?;
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    let certified = CertifiedKey::from_der(certs, key, &provider)
        .context("using the private key with its certificate")?;
    Ok(Arc::new(certified))
}

fn parse_chain(cert_pem: &str) -> Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .context("reading certificate PEM")?;
    if certs.is_empty() {
        bail!("no CERTIFICATE block in certificate PEM");
    }
    Ok(certs)
}

/// The leaf certificate's validity window.
pub fn cert_validity(cert_pem: &str) -> Result<(SystemTime, SystemTime)> {
    let der =
        CertificateDer::from_pem_slice(cert_pem.as_bytes()).context("reading certificate PEM")?;
    let (_, cert) = x509_parser::parse_x509_certificate(&der).context("parsing certificate")?;
    let validity = cert.validity();
    Ok((
        unix_time(validity.not_before.timestamp())?,
        unix_time(validity.not_after.timestamp())?,
    ))
}

fn unix_time(timestamp: i64) -> Result<SystemTime> {
    if timestamp >= 0 {
        Ok(UNIX_EPOCH + Duration::from_secs(timestamp as u64))
    } else {
        Ok(UNIX_EPOCH - Duration::from_secs(timestamp.unsigned_abs()))
    }
}

pub fn load_manual(paths: &CertPaths) -> Result<Arc<CertifiedKey>> {
    let cert = read_manual_cert(paths)?;
    let key = std::fs::read_to_string(&paths.key)
        .with_context(|| format!("reading private key {}", paths.key.display()))?;
    parse_certified_key(&cert, &key)
        .with_context(|| format!("loading certificate {}", paths.cert.display()))
}

/// The certificate now in the files, if it is another one than `served`. The key is
/// not looked at otherwise: a new one comes with a new certificate.
pub fn load_manual_if_changed(
    paths: &CertPaths,
    served: Option<&CertifiedKey>,
) -> Result<Option<Arc<CertifiedKey>>> {
    let chain = parse_chain(&read_manual_cert(paths)?)
        .with_context(|| format!("loading certificate {}", paths.cert.display()))?;
    if served.is_some_and(|served| served.cert == chain) {
        return Ok(None);
    }
    load_manual(paths).map(Some)
}

fn read_manual_cert(paths: &CertPaths) -> Result<String> {
    std::fs::read_to_string(&paths.cert)
        .with_context(|| format!("reading certificate {}", paths.cert.display()))
}

pub fn cert_file_paths(dir: &Path, host: &str) -> (PathBuf, PathBuf) {
    // Keep a leading underscore: a wildcard `*.example.com` must not collide
    // with the plain `example.com` certificate.
    let options = Options {
        extension_cleverness: false,
        trim_more_punctuation: false,
        ..Options::DEFAULT
    };
    let safe = sanitise_with_options(host, &options);
    (
        dir.join(format!("{safe}.crt")),
        dir.join(format!("{safe}.key")),
    )
}

pub fn ensure_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating certificate directory {}", dir.display()))
}

/// Persist a freshly issued certificate.
pub fn save_cert(dir: &Path, host: &str, pair: &PemPair) -> Result<()> {
    ensure_dir(dir)?;
    let (cert_path, key_path) = cert_file_paths(dir, host);
    std::fs::write(&cert_path, &pair.cert)
        .with_context(|| format!("writing {}", cert_path.display()))?;
    write_private(&key_path, pair.key.as_bytes())
        .with_context(|| format!("writing {}", key_path.display()))
}

/// Load a stored certificate, whatever its age, so serving never stops while a
/// renewal is in progress. Whether it needs renewal is `StoredCert`'s call.
pub fn load_stored(dir: &Path, host: &str) -> Option<StoredCert> {
    let (cert_path, key_path) = cert_file_paths(dir, host);
    let cert = std::fs::read_to_string(cert_path).ok()?;
    let key = std::fs::read_to_string(&key_path).ok()?;
    if let Err(e) = make_private(&key_path) {
        log!("other users may read {}: {e}", key_path.display());
    }
    StoredCert::from_pem(&PemPair { cert, key }).ok()
}

pub fn lookup_cert(
    map: &HashMap<String, Arc<CertifiedKey>>,
    host: &str,
) -> Option<Arc<CertifiedKey>> {
    let host = host.to_ascii_lowercase();
    if let Some(cert) = map.get(&host) {
        return Some(cert.clone());
    }
    hostname::wildcard_for(&host).and_then(|wildcard| map.get(&wildcard).cloned())
}

#[derive(Debug)]
pub struct SniResolver {
    pub certs: CertMap,
}

impl ResolvesServerCert for SniResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let name = client_hello.server_name()?;
        let map = self.certs.read().ok()?;
        lookup_cert(&map, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn localhost_fixture() -> PemPair {
        PemPair {
            cert: include_str!("../tests/fixtures/localhost.crt").to_string(),
            key: include_str!("../tests/fixtures/localhost.key").to_string(),
        }
    }

    fn localhost_key() -> Arc<CertifiedKey> {
        let pair = localhost_fixture();
        parse_certified_key(&pair.cert, &pair.key).unwrap()
    }

    #[test]
    fn a_private_key_of_another_certificate_is_rejected() {
        let other = include_str!("../tests/fixtures/other.key");
        let error = parse_certified_key(&localhost_fixture().cert, other).unwrap_err();
        assert!(format!("{error:#}").contains("KeyMismatch"), "{error:#}");
    }

    #[test]
    fn a_damaged_certificate_in_the_chain_is_an_error() {
        let pair = localhost_fixture();
        let chain = format!(
            "{}-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n",
            pair.cert
        );
        assert!(parse_certified_key(&chain, &pair.key).is_err());
    }

    #[test]
    fn cert_file_paths_are_stable_for_wildcards() {
        let (cert, key) = cert_file_paths(Path::new("/certs"), "*.example.com");
        assert!(cert.ends_with("_.example.com.crt"));
        assert!(key.ends_with("_.example.com.key"));
        let (plain, _) = cert_file_paths(Path::new("/certs"), "example.com");
        assert!(plain.ends_with("example.com.crt"));
        assert_ne!(cert, plain);
    }

    #[test]
    fn wildcard_lookup_matches_one_label() {
        let key = localhost_key();
        let mut map = HashMap::new();
        map.insert("*.example.com".to_string(), key);
        assert!(lookup_cert(&map, "a.example.com").is_some());
        assert!(lookup_cert(&map, "a.b.example.com").is_none());
    }

    #[test]
    fn fixture_certificate_validity_is_read_from_the_leaf() {
        let pair = localhost_fixture();
        let (not_before, not_after) = cert_validity(&pair.cert).unwrap();
        assert!(not_after > not_before);
        assert!(not_after > UNIX_EPOCH);
    }

    #[test]
    fn renewal_is_due_after_two_thirds_of_the_validity() {
        let start = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let end = start + Duration::from_secs(90 * 24 * 3600);
        assert!(!renewal_due(
            start,
            end,
            start + Duration::from_secs(59 * 24 * 3600)
        ));
        assert!(renewal_due(
            start,
            end,
            start + Duration::from_secs(61 * 24 * 3600)
        ));
        assert!(renewal_due(start, end, end + Duration::from_secs(1)));
    }

    #[test]
    fn a_stored_private_key_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("roddare-gateway-key-{}", std::process::id()));
        save_cert(&dir, "localhost", &localhost_fixture()).unwrap();
        let (_, key) = cert_file_paths(&dir, "localhost");
        let mode = || key.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o600);

        // One that was stored readable is closed when it is loaded.
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_stored(&dir, "localhost").is_some());
        assert_eq!(mode(), 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
