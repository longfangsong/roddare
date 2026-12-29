//! Domain names: normalisation and validation, so that one host is one
//! certificate and one file in the **Volume**.

use anyhow::{Result, bail};

/// Normalise a host: trim, drop a trailing dot, lower-case and validate its
/// labels. A leading `*.` is allowed.
pub fn normalize_domain(domain: &str) -> Result<String> {
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if domain.is_empty() {
        bail!("domain must not be empty");
    }
    let labels: Vec<&str> = domain.split('.').collect();
    let mut start = 0;
    if labels.first() == Some(&"*") {
        if labels.len() < 2 {
            bail!("invalid wildcard domain {domain:?}");
        }
        start = 1;
    }
    for label in &labels[start..] {
        if !is_valid_label(label) {
            bail!("invalid domain {domain:?}");
        }
    }
    Ok(domain)
}

fn is_valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_normalised_before_it_is_used() {
        assert_eq!(
            normalize_domain(" Hy.Example.COM. ").unwrap(),
            "hy.example.com"
        );
        assert_eq!(normalize_domain("*.example.com").unwrap(), "*.example.com");
        assert_eq!(normalize_domain("localhost").unwrap(), "localhost");
        for bad in ["", "a..b", "a_b.example.com", "-a.example.com", "*."] {
            assert!(normalize_domain(bad).is_err(), "{bad} should be refused");
        }
    }
}
