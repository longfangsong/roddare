//! Certificate storage, PEM parsing and the SNI certificate resolver.

use anyhow::{Context, Result, bail};
use base64::Engine;
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

pub type CertMap = Arc<RwLock<HashMap<String, Arc<CertifiedKey>>>>;

/// ACME certificates are renewed when the stored file is older than this.
const RENEW_AFTER: Duration = Duration::from_secs(60 * 24 * 60 * 60);

pub fn parse_certified_key(cert_pem: &str, key_pem: &str) -> Result<Arc<CertifiedKey>> {
    let certs: Vec<CertificateDer<'static>> = pem_blocks(cert_pem, "CERTIFICATE")
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    if certs.is_empty() {
        bail!("no CERTIFICATE block in certificate PEM");
    }
    let key = if let Some(bytes) = pem_blocks(key_pem, "PRIVATE KEY").into_iter().next() {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(bytes))
    } else if let Some(bytes) = pem_blocks(key_pem, "RSA PRIVATE KEY").into_iter().next() {
        PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(bytes))
    } else if let Some(bytes) = pem_blocks(key_pem, "EC PRIVATE KEY").into_iter().next() {
        PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(bytes))
    } else {
        bail!("no private key block in key PEM");
    };
    let signing_key = rustls::crypto::aws_lc_rs::sign::any_supported_type(&key)
        .context("unsupported private key type")?;
    Ok(Arc::new(CertifiedKey::new(certs, signing_key)))
}

pub fn load_manual(cert_path: &Path, key_path: &Path) -> Result<Arc<CertifiedKey>> {
    let cert = std::fs::read_to_string(cert_path)
        .with_context(|| format!("reading certificate {}", cert_path.display()))?;
    let key = std::fs::read_to_string(key_path)
        .with_context(|| format!("reading private key {}", key_path.display()))?;
    parse_certified_key(&cert, &key)
        .with_context(|| format!("loading certificate {}", cert_path.display()))
}

pub fn cert_file_paths(dir: &Path, host: &str) -> (PathBuf, PathBuf) {
    let safe: String = host
        .chars()
        .map(|c| match c {
            '*' => '_',
            c if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' => c,
            _ => '_',
        })
        .collect();
    (
        dir.join(format!("{safe}.crt")),
        dir.join(format!("{safe}.key")),
    )
}

pub fn save_cert(dir: &Path, host: &str, cert_pem: &str, key_pem: &str) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating certificate directory {}", dir.display()))?;
    let (cert_path, key_path) = cert_file_paths(dir, host);
    std::fs::write(&cert_path, cert_pem)
        .with_context(|| format!("writing {}", cert_path.display()))?;
    std::fs::write(&key_path, key_pem)
        .with_context(|| format!("writing {}", key_path.display()))?;
    Ok(())
}

/// Load a stored ACME certificate if it exists and is not yet due for renewal.
pub fn load_stored(dir: &Path, host: &str) -> Option<Arc<CertifiedKey>> {
    let (cert_path, key_path) = cert_file_paths(dir, host);
    let modified = std::fs::metadata(&cert_path).ok()?.modified().ok()?;
    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default();
    if age > RENEW_AFTER {
        return None;
    }
    let cert = std::fs::read_to_string(cert_path).ok()?;
    let key = std::fs::read_to_string(key_path).ok()?;
    parse_certified_key(&cert, &key).ok()
}

/// Load any stored certificate regardless of age (used to keep serving while
/// a renewal is in progress).
pub fn load_stored_any(dir: &Path, host: &str) -> Option<Arc<CertifiedKey>> {
    let (cert_path, key_path) = cert_file_paths(dir, host);
    let cert = std::fs::read_to_string(cert_path).ok()?;
    let key = std::fs::read_to_string(key_path).ok()?;
    parse_certified_key(&cert, &key).ok()
}

pub fn lookup_cert(
    map: &HashMap<String, Arc<CertifiedKey>>,
    host: &str,
) -> Option<Arc<CertifiedKey>> {
    let host = host.to_ascii_lowercase();
    if let Some(cert) = map.get(&host) {
        return Some(cert.clone());
    }
    // One-label wildcard match (TLS wildcards cover exactly one label).
    if let Some((_, rest)) = host.split_once('.') {
        let wildcard = format!("*.{rest}");
        if let Some(cert) = map.get(&wildcard) {
            return Some(cert.clone());
        }
    }
    None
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

pub fn pem_blocks(pem: &str, label: &str) -> Vec<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let mut blocks = Vec::new();
    let mut rest = pem;
    while let Some(start) = rest.find(&begin) {
        rest = &rest[start + begin.len()..];
        let Some(stop) = rest.find(&end) else {
            break;
        };
        let body: String = rest[..stop]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(body) {
            blocks.push(bytes);
        }
        rest = &rest[stop + end.len()..];
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_blocks_extract_multiple_certificates() {
        let pem = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n\
                   -----BEGIN CERTIFICATE-----\nBAUG\n-----END CERTIFICATE-----\n";
        let blocks = pem_blocks(pem, "CERTIFICATE");
        assert_eq!(blocks, vec![vec![1, 2, 3], vec![4, 5, 6]]);
    }

    #[test]
    fn wildcard_lookup_matches_one_label() {
        // Only checks the key lookup logic; the certified key value is a dummy.
        let key = dummy_key();
        let mut map = HashMap::new();
        map.insert("*.example.com".to_string(), key.clone());
        assert!(lookup_cert(&map, "a.example.com").is_some());
        assert!(lookup_cert(&map, "a.b.example.com").is_none());
    }

    fn dummy_key() -> Arc<CertifiedKey> {
        let cert = rcgen_self_signed();
        parse_certified_key(&cert.0, &cert.1).unwrap()
    }

    fn rcgen_self_signed() -> (String, String) {
        // Minimal self-signed cert generated via openssl would be heavier; use
        // rcgen through instant-acme's transitive dependency isn't direct, so
        // skip the actual key test if unavailable.
        let cert = include_str!("../tests/fixtures/localhost.crt");
        let key = include_str!("../tests/fixtures/localhost.key");
        (cert.to_string(), key.to_string())
    }
}
