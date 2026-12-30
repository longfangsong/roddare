//! Certificate PEM parsing and the SNI certificate resolver.

use crate::config::CertPaths;
use crate::hostname;
use anyhow::{Context, Result, bail};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

pub type CertMap = Arc<RwLock<HashMap<String, Arc<CertifiedKey>>>>;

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

/// The certificate Service's answer: the chain first and the key after it, in
/// one PEM. Each is read out of it by its own PEM label.
pub fn parse_pem_file(pem: &str) -> Result<Arc<CertifiedKey>> {
    parse_certified_key(pem, pem).context("reading the certificate Service's PEM")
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

    const LOCALHOST: &str = include_str!("../tests/fixtures/localhost.crt");
    const LOCALHOST_KEY: &str = include_str!("../tests/fixtures/localhost.key");

    fn localhost_key() -> Arc<CertifiedKey> {
        parse_certified_key(LOCALHOST, LOCALHOST_KEY).unwrap()
    }

    #[test]
    fn a_private_key_of_another_certificate_is_rejected() {
        let other = include_str!("../tests/fixtures/other.key");
        let error = parse_certified_key(LOCALHOST, other).unwrap_err();
        assert!(format!("{error:#}").contains("KeyMismatch"), "{error:#}");
    }

    #[test]
    fn a_damaged_certificate_in_the_chain_is_an_error() {
        let chain = format!(
            "{}-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n",
            LOCALHOST
        );
        assert!(parse_certified_key(&chain, LOCALHOST_KEY).is_err());
    }

    #[test]
    fn a_chain_and_its_key_are_read_from_one_pem() {
        let pem = format!("{LOCALHOST}{LOCALHOST_KEY}");
        let certified = parse_pem_file(&pem).unwrap();
        assert_eq!(certified.cert, localhost_key().cert);
        assert!(parse_pem_file("not a certificate").is_err());
    }

    #[test]
    fn wildcard_lookup_matches_one_label() {
        let key = localhost_key();
        let mut map = HashMap::new();
        map.insert("*.example.com".to_string(), key);
        assert!(lookup_cert(&map, "a.example.com").is_some());
        assert!(lookup_cert(&map, "a.b.example.com").is_none());
    }
}
