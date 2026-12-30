//! The certificate Service's declarative configuration file and its validation.

use crate::hostname;
use anyhow::{Context, Result, bail};

pub use crate::acme::certificate_host;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_PATH: &str = "/etc/roddare-certs/config.yaml";
pub const DEFAULT_STORAGE_DIR: &str = "/var/lib/roddare-certs";
pub const DEFAULT_DIRECTORY_URL: &str = "https://acme-v02.api.letsencrypt.org/directory";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub acme: AcmeConfig,
    #[serde(default)]
    pub api: ApiConfig,
    #[serde(default)]
    pub certificates: Vec<CertificateConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcmeConfig {
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub challenge: Option<ChallengeMode>,
    #[serde(default)]
    pub storage_dir: Option<PathBuf>,
    #[serde(default)]
    pub directory_url: Option<String>,
    /// A PEM certificate to trust for the ACME server, for a CA that is not in
    /// the image's root store.
    #[serde(default)]
    pub root_cert: Option<PathBuf>,
    #[serde(default)]
    pub dns_provider: Option<DnsProviderConfig>,
    /// Whether a certificate for a host may be a wildcard of its parent domain.
    #[serde(default)]
    pub wildcard: WildcardMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ChallengeMode {
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "http-01")]
    Http01,
    #[serde(rename = "dns-01")]
    Dns01,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub enum WildcardMode {
    /// Use `*.parent` when DNS-01 can issue a wildcard.
    #[serde(rename = "auto")]
    #[default]
    Auto,
    /// Always issue the host itself.
    #[serde(rename = "off")]
    Off,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum DnsProviderConfig {
    Dynu {
        #[serde(default)]
        api_key_env: Option<String>,
        #[serde(default)]
        api_key_file: Option<PathBuf>,
    },
    Exec {
        present: Vec<String>,
        cleanup: Vec<String>,
    },
}

/// The commands an `exec` DNS provider runs. Shared by the raw config, the
/// resolved config and the runtime provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecHooks {
    pub present: Vec<String>,
    pub cleanup: Vec<String>,
}

/// The API other programs fetch certificates from. Without a token it is off:
/// it hands out private keys.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiConfig {
    #[serde(default)]
    pub token_env: Option<String>,
}

/// One certificate to keep in a **Secret**.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertificateConfig {
    pub host: String,
    pub secret: String,
}

// ---- Resolved configuration -------------------------------------------------

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub acme: ResolvedAcme,
    /// The shared token of the certificate API; `None` leaves the API off.
    pub token: Option<String>,
    pub certificates: Vec<Certificate>,
}

#[derive(Debug, Clone)]
pub struct ResolvedAcme {
    pub email: Option<String>,
    pub challenge: ChallengeMode,
    pub storage_dir: PathBuf,
    pub directory_url: String,
    pub root_cert: Option<PathBuf>,
    pub dns_provider: Option<ResolvedDnsProvider>,
    pub wildcard: WildcardMode,
}

#[derive(Debug, Clone)]
pub enum ResolvedDnsProvider {
    Dynu { api_key: String },
    Exec(ExecHooks),
}

/// A host whose certificate is written to a **Secret**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Certificate {
    pub host: String,
    pub secret: String,
}

pub fn load(path: &Path) -> Result<ResolvedConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading certs config {}", path.display()))?;
    let config: Config =
        serde_yaml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    resolve(config, base_dir)
}

pub fn resolve(config: Config, base_dir: &Path) -> Result<ResolvedConfig> {
    let acme = resolve_acme(config.acme, base_dir)?;
    let token = resolve_token(config.api)?;
    let certificates = resolve_certificates(config.certificates, &acme)?;
    Ok(ResolvedConfig {
        acme,
        token,
        certificates,
    })
}

fn resolve_acme(acme: AcmeConfig, base_dir: &Path) -> Result<ResolvedAcme> {
    let storage_dir = absolute_or(
        base_dir,
        acme.storage_dir
            .unwrap_or_else(|| PathBuf::from(DEFAULT_STORAGE_DIR)),
    );
    let directory_url = acme
        .directory_url
        .unwrap_or_else(|| DEFAULT_DIRECTORY_URL.to_string());
    let root_cert = acme.root_cert.map(|path| absolute_or(base_dir, path));
    if let Some(path) = &root_cert
        && !path.is_file()
    {
        bail!("ACME root certificate {} does not exist", path.display());
    }
    let dns_provider = match acme.dns_provider {
        None => None,
        Some(DnsProviderConfig::Dynu {
            api_key_env,
            api_key_file,
        }) => {
            let api_key = if let Some(var) = api_key_env {
                std::env::var(&var).with_context(|| {
                    format!("Dynu API key environment variable {var} is not set")
                })?
            } else if let Some(file) = api_key_file {
                let file = absolute_or(base_dir, file);
                std::fs::read_to_string(&file)
                    .with_context(|| format!("reading Dynu API key {}", file.display()))?
                    .trim()
                    .to_string()
            } else {
                bail!("Dynu provider needs api_key_env or api_key_file");
            };
            if api_key.is_empty() {
                bail!("Dynu API key must not be empty");
            }
            Some(ResolvedDnsProvider::Dynu { api_key })
        }
        Some(DnsProviderConfig::Exec { present, cleanup }) => {
            if present.is_empty() || cleanup.is_empty() {
                bail!("exec DNS provider needs non-empty 'present' and 'cleanup' commands");
            }
            if present.iter().any(|s| s.trim().is_empty())
                || cleanup.iter().any(|s| s.trim().is_empty())
            {
                bail!("exec DNS provider commands must not be empty");
            }
            Some(ResolvedDnsProvider::Exec(ExecHooks { present, cleanup }))
        }
    };
    Ok(ResolvedAcme {
        email: acme.email,
        challenge: acme.challenge.unwrap_or(ChallengeMode::Auto),
        storage_dir,
        directory_url,
        root_cert,
        dns_provider,
        wildcard: acme.wildcard,
    })
}

fn resolve_token(api: ApiConfig) -> Result<Option<String>> {
    let Some(var) = api.token_env else {
        return Ok(None);
    };
    let token = std::env::var(&var)
        .with_context(|| format!("certificate API token environment variable {var} is not set"))?;
    if token.trim().is_empty() {
        bail!("certificate API token from {var} must not be empty");
    }
    Ok(Some(token))
}

fn resolve_certificates(
    certificates: Vec<CertificateConfig>,
    acme: &ResolvedAcme,
) -> Result<Vec<Certificate>> {
    let mut hosts = BTreeSet::new();
    let mut secrets = BTreeSet::new();
    let mut resolved = Vec::new();
    for certificate in certificates {
        let host = hostname::normalize_domain(&certificate.host)?;
        if host.starts_with("*.") {
            crate::acme::challenge_for(acme, &host)?;
        }
        let secret = certificate.secret;
        if !is_valid_name(&secret) {
            bail!("invalid Secret name {secret:?}: must match [a-zA-Z0-9][a-zA-Z0-9_-]*");
        }
        if !hosts.insert(host.clone()) {
            bail!("certificate for host '{host}' is declared twice");
        }
        if !secrets.insert(secret.clone()) {
            bail!("Secret '{secret}' is the value of two certificates");
        }
        resolved.push(Certificate { host, secret });
    }
    Ok(resolved)
}

/// The shape the Coordinator accepts for a Secret name.
fn is_valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn absolute_or(base: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_yaml(yaml: &str) -> Result<ResolvedConfig> {
        let config: Config = serde_yaml::from_str(yaml)?;
        resolve(config, Path::new("/etc/roddare-certs"))
    }

    #[test]
    fn the_example_configuration_resolves() {
        let config = resolve_yaml(
            "acme:\n\
             \x20 email: ops@example.com\n\
             \x20 challenge: auto\n\
             \x20 dns_provider: {type: exec, present: [/bin/true], cleanup: [/bin/true]}\n\
             certificates: [{host: HY.Example.com., secret: hy-cert}]\n",
        )
        .unwrap();
        assert_eq!(
            config.certificates,
            vec![Certificate {
                host: "hy.example.com".to_string(),
                secret: "hy-cert".to_string(),
            }]
        );
        assert_eq!(config.acme.challenge, ChallengeMode::Auto);
        assert_eq!(
            config.acme.storage_dir,
            PathBuf::from("/var/lib/roddare-certs")
        );
    }

    #[test]
    fn a_host_and_a_secret_are_each_used_once() {
        let duplicate_host = resolve_yaml(
            "certificates: [{host: a.example.com, secret: one}, {host: A.example.com, secret: two}]",
        )
        .unwrap_err();
        assert!(
            duplicate_host.to_string().contains("declared twice"),
            "{duplicate_host}"
        );
        let duplicate_secret = resolve_yaml(
            "certificates: [{host: a.example.com, secret: one}, {host: b.example.com, secret: one}]",
        )
        .unwrap_err();
        assert!(
            duplicate_secret.to_string().contains("two certificates"),
            "{duplicate_secret}"
        );
    }

    #[test]
    fn a_bad_host_or_secret_name_is_refused() {
        for yaml in [
            "certificates: [{host: 'not a host', secret: one}]",
            "certificates: [{host: a.example.com, secret: 'has space'}]",
            "certificates: [{host: a.example.com, secret: '/path'}]",
        ] {
            assert!(resolve_yaml(yaml).is_err(), "{yaml} should be refused");
        }
    }

    #[test]
    fn wildcard_defaults_to_auto_and_can_be_off() {
        assert_eq!(
            resolve_yaml("acme: {}").unwrap().acme.wildcard,
            WildcardMode::Auto
        );
        assert_eq!(
            resolve_yaml("acme: {wildcard: off}").unwrap().acme.wildcard,
            WildcardMode::Off
        );
    }

    #[test]
    fn an_explicit_wildcard_without_a_dns_provider_is_refused_at_config_time() {
        let refused =
            resolve_yaml("certificates: [{host: '*.example.com', secret: hy-cert}]").unwrap_err();
        assert!(refused.to_string().contains("dns_provider"), "{refused:#}");
        assert!(
            resolve_yaml(
                "acme: {dns_provider: {type: exec, present: [/bin/true], cleanup: [/bin/true]}}\n\
                 certificates: [{host: '*.example.com', secret: hy-cert}]"
            )
            .is_ok()
        );
    }

    #[test]
    fn the_api_is_off_without_a_token() {
        assert_eq!(resolve_yaml("acme: {}").unwrap().token, None);
        assert_eq!(resolve_yaml("api: {}").unwrap().token, None);
    }

    #[test]
    fn a_token_comes_from_the_named_environment_variable() {
        // SAFETY: this test is the only one touching this variable.
        unsafe { std::env::set_var("RODDARE_CERTS_TEST_TOKEN", "s3cret") };
        let config = resolve_yaml("api: {token_env: RODDARE_CERTS_TEST_TOKEN}").unwrap();
        assert_eq!(config.token.as_deref(), Some("s3cret"));
        let missing =
            resolve_yaml("api: {token_env: RODDARE_CERTS_TEST_TOKEN_MISSING}").unwrap_err();
        assert!(missing.to_string().contains("is not set"), "{missing:#}");
        unsafe { std::env::set_var("RODDARE_CERTS_TEST_TOKEN", " ") };
        assert!(resolve_yaml("api: {token_env: RODDARE_CERTS_TEST_TOKEN}").is_err());
        unsafe { std::env::remove_var("RODDARE_CERTS_TEST_TOKEN") };
    }

    #[test]
    fn an_unknown_field_is_refused() {
        assert!(resolve_yaml("acme: {email: a@b.c, http_port: 80}").is_err());
    }
}
