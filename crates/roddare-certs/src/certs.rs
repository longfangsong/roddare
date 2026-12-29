//! A certificate and its key: what is written to a **Secret**, and when it is
//! due for renewal.
//!
//! Nothing here touches the disk or the clock: the caller passes `now`.

use anyhow::{Context, Result};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A certificate chain and its private key in PEM form, as ACME returns them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PemPair {
    pub cert: String,
    pub key: String,
}

impl PemPair {
    /// The one value a **Secret** holds: the chain first, then the key, so that
    /// `tls.LoadX509KeyPair` and its like read it as one file.
    pub fn pem(&self) -> String {
        let mut pem = String::with_capacity(self.cert.len() + self.key.len() + 2);
        pem.push_str(self.cert.trim_end());
        pem.push('\n');
        pem.push_str(self.key.trim_end());
        pem.push('\n');
        pem
    }

    /// The leaf certificate's validity window.
    pub fn validity(&self) -> Result<(SystemTime, SystemTime)> {
        cert_validity(&self.cert)
    }

    /// Whether the certificate should be issued again: it is unreadable, or
    /// less than a third of its validity is left.
    pub fn needs_renewal(&self, now: SystemTime) -> bool {
        match self.validity() {
            Ok((not_before, not_after)) => renewal_due(not_before, not_after, now),
            Err(_) => true,
        }
    }
}

/// Renew once less than a third of the validity period remains: for a 90-day
/// Let's Encrypt certificate that is after 60 days, and short-lived
/// certificates still renew before they expire.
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

#[cfg(test)]
mod tests {
    use super::*;

    const LOCALHOST: &str = include_str!("../tests/fixtures/localhost.crt");
    const LOCALHOST_KEY: &str = include_str!("../tests/fixtures/localhost.key");

    fn localhost() -> PemPair {
        PemPair {
            cert: LOCALHOST.to_string(),
            key: LOCALHOST_KEY.to_string(),
        }
    }

    #[test]
    fn the_secret_value_is_the_chain_followed_by_the_key() {
        let pair = PemPair {
            cert: "CERT\n".to_string(),
            key: "KEY\n".to_string(),
        };
        assert_eq!(pair.pem(), "CERT\nKEY\n");
        // Whatever the CA's trailing newlines, the two blocks stay apart.
        let pair = PemPair {
            cert: "CERT".to_string(),
            key: "KEY".to_string(),
        };
        assert_eq!(pair.pem(), "CERT\nKEY\n");
    }

    #[test]
    fn fixture_certificate_validity_is_read_from_the_leaf() {
        let (not_before, not_after) = localhost().validity().unwrap();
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
    fn a_damaged_certificate_is_due_for_renewal() {
        let pair = PemPair {
            cert: "not a certificate".to_string(),
            key: String::new(),
        };
        assert!(pair.needs_renewal(UNIX_EPOCH));
    }
}
