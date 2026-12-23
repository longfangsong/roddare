//! Certificate storage, PEM parsing and the SNI certificate resolver.

use crate::config::CertPaths;
use crate::domain;
use anyhow::{Context, Result, bail};
use roddare_wire::pem;
use roddare_wire::private_file::{make_private, write_private};
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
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

/// A stored certificate with the leaf's validity window.
#[derive(Debug, Clone)]
pub struct StoredCert {
    pub certified: Arc<CertifiedKey>,
    pub not_before: SystemTime,
    pub not_after: SystemTime,
}

impl StoredCert {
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

pub fn parse_certified_key(cert_pem: &str, key_pem: &str) -> Result<Arc<CertifiedKey>> {
    let certs: Vec<CertificateDer<'static>> = pem::blocks(cert_pem, "CERTIFICATE")
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    if certs.is_empty() {
        bail!("no CERTIFICATE block in certificate PEM");
    }
    let key = [
        ("PRIVATE KEY", 0u8),
        ("RSA PRIVATE KEY", 1),
        ("EC PRIVATE KEY", 2),
    ]
    .into_iter()
    .find_map(|(label, kind)| {
        pem::blocks(key_pem, label)
            .into_iter()
            .next()
            .map(|bytes| (kind, bytes))
    })
    .map(|(kind, bytes)| match kind {
        0 => PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(bytes)),
        1 => PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(bytes)),
        _ => PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(bytes)),
    })
    .ok_or_else(|| anyhow::anyhow!("no private key block in key PEM"))?;
    let signing_key = rustls::crypto::aws_lc_rs::sign::any_supported_type(&key)
        .context("unsupported private key type")?;
    Ok(Arc::new(CertifiedKey::new(certs, signing_key)))
}

/// The leaf certificate's validity window.
pub fn cert_validity(cert_pem: &str) -> Result<(SystemTime, SystemTime)> {
    let der = pem::blocks(cert_pem, "CERTIFICATE")
        .into_iter()
        .next()
        .context("no CERTIFICATE block in certificate PEM")?;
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
    let cert = std::fs::read_to_string(&paths.cert)
        .with_context(|| format!("reading certificate {}", paths.cert.display()))?;
    let key = std::fs::read_to_string(&paths.key)
        .with_context(|| format!("reading private key {}", paths.key.display()))?;
    parse_certified_key(&cert, &key)
        .with_context(|| format!("loading certificate {}", paths.cert.display()))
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

/// Persist a freshly issued certificate and return it ready for serving.
pub fn save_cert(dir: &Path, host: &str, pair: &PemPair) -> Result<StoredCert> {
    let certified = parse_certified_key(&pair.cert, &pair.key)?;
    let (not_before, not_after) = cert_validity(&pair.cert)?;
    ensure_dir(dir)?;
    let (cert_path, key_path) = cert_file_paths(dir, host);
    std::fs::write(&cert_path, &pair.cert)
        .with_context(|| format!("writing {}", cert_path.display()))?;
    write_private(&key_path, pair.key.as_bytes())
        .with_context(|| format!("writing {}", key_path.display()))?;
    Ok(StoredCert {
        certified,
        not_before,
        not_after,
    })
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
    let certified = parse_certified_key(&cert, &key).ok()?;
    let (not_before, not_after) = cert_validity(&cert).ok()?;
    Some(StoredCert {
        certified,
        not_before,
        not_after,
    })
}

pub fn lookup_cert(
    map: &HashMap<String, Arc<CertifiedKey>>,
    host: &str,
) -> Option<Arc<CertifiedKey>> {
    let host = host.to_ascii_lowercase();
    if let Some(cert) = map.get(&host) {
        return Some(cert.clone());
    }
    domain::wildcard_for(&host).and_then(|wildcard| map.get(&wildcard).cloned())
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
