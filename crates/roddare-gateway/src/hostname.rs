//! Domain-name patterns: normalisation and one-label wildcard matching.
//!
//! Routes, certificates and config validation all go through this module so
//! the wildcard rule lives in one place.

use anyhow::{Result, bail};

/// A route host that covers every name.
pub const ANY_HOST: &str = "*";

/// Normalise a route host or base domain: trim, drop a trailing dot, lower-case
/// and validate labels. A leading `*.` is allowed for route hosts.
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

/// The DNS label for a Service name: lowercased, `_` replaced by `-`.
pub fn service_label(service: &str) -> Result<String> {
    let label: String = service
        .trim()
        .chars()
        .map(|c| match c {
            'A'..='Z' => c.to_ascii_lowercase(),
            '_' => '-',
            other => other,
        })
        .collect();
    if !is_valid_label(&label) {
        bail!("service name {service:?} does not make a valid DNS label");
    }
    Ok(label)
}

/// Whether a route pattern (an exact host, `*.suffix`, or `*` for any name)
/// covers `host`. A `*.suffix` wildcard covers exactly one label.
pub fn matches(pattern: &str, host: &str) -> bool {
    if pattern == host || pattern == ANY_HOST {
        return true;
    }
    let Some(rest) = pattern.strip_prefix("*.") else {
        return false;
    };
    host.strip_suffix(rest)
        .and_then(|prefix| prefix.strip_suffix('.'))
        .is_some_and(|label| !label.is_empty() && !label.contains('.'))
}

/// The one-label wildcard pattern that covers `host`, e.g. `a.example.com` ->
/// `*.example.com`.
pub fn wildcard_for(host: &str) -> Option<String> {
    let (_, rest) = host.split_once('.')?;
    Some(format!("*.{rest}"))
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
    fn subdomain_replaces_underscores_and_lowercases() {
        assert_eq!(service_label("My_Service").unwrap(), "my-service");
    }

    #[test]
    fn matching_supports_one_label_wildcards() {
        assert!(matches("example.com", "example.com"));
        assert!(matches("*.example.com", "a.example.com"));
        assert!(!matches("*.example.com", "a.b.example.com"));
        assert!(!matches("*.example.com", "example.com"));
        assert!(!matches("example.com", "www.example.com"));
        assert!(matches(ANY_HOST, "www.example.com"));
        assert!(matches(ANY_HOST, "example.com"));
    }

    #[test]
    fn wildcard_for_covers_exactly_the_first_label() {
        assert_eq!(
            wildcard_for("a.example.com").as_deref(),
            Some("*.example.com")
        );
        assert_eq!(wildcard_for("localhost"), None);
        assert!(matches(
            &wildcard_for("a.example.com").unwrap(),
            "a.example.com"
        ));
        assert!(!matches(
            &wildcard_for("a.example.com").unwrap(),
            "a.b.example.com"
        ));
    }
}
