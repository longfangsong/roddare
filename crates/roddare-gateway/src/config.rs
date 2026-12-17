//! The gateway's declarative configuration file and its validation.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_PATH: &str = "/etc/roddare-gateway/config.yaml";
pub const DEFAULT_CERT_DIR: &str = "/etc/roddare-gateway/certs";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub base_domain: Option<String>,
    #[serde(default)]
    pub acme: AcmeConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub tcp: TcpConfig,
    #[serde(default)]
    pub udp: UdpConfig,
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
    #[serde(default)]
    pub dns_provider: Option<DnsProviderConfig>,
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
        #[serde(default)]
        ensure_cname: Option<Vec<String>>,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    #[serde(default)]
    pub redirect_https: Option<bool>,
    #[serde(default)]
    pub routes: Vec<HttpRoute>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpRoute {
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub subdomain: Option<bool>,
    pub service: String,
    pub port: u16,
    #[serde(default)]
    pub tls: Option<TlsSpec>,
    #[serde(default)]
    pub redirect_https: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum TlsSpec {
    Word(TlsWord),
    Manual(ManualTls),
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TlsWord {
    Auto,
    Off,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualTls {
    pub mode: ManualMode,
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ManualMode {
    Manual,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TcpConfig {
    #[serde(default)]
    pub routes: Vec<TcpRoute>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TcpRoute {
    pub listen: u16,
    #[serde(default)]
    pub sni: Option<String>,
    #[serde(default)]
    pub subdomain: Option<bool>,
    pub service: String,
    pub port: u16,
    #[serde(default)]
    pub tls: Option<TlsSpec>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdpConfig {
    #[serde(default)]
    pub routes: Vec<UdpRoute>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UdpRoute {
    pub listen: u16,
    pub service: String,
    pub port: u16,
}

// ---- Resolved configuration -------------------------------------------------

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub base_domain: Option<String>,
    pub acme: ResolvedAcme,
    pub http_routes: Vec<ResolvedHttpRoute>,
    pub tcp_routes: Vec<ResolvedTcpRoute>,
    pub udp_routes: Vec<ResolvedUdpRoute>,
}

#[derive(Debug, Clone)]
pub struct ResolvedAcme {
    pub email: Option<String>,
    pub challenge: ChallengeMode,
    pub storage_dir: PathBuf,
    pub directory_url: String,
    pub dns_provider: Option<ResolvedDnsProvider>,
}

#[derive(Debug, Clone)]
pub enum ResolvedDnsProvider {
    Dynu {
        api_key: String,
    },
    Exec {
        present: Vec<String>,
        cleanup: Vec<String>,
        ensure_cname: Option<Vec<String>>,
    },
}

#[derive(Debug, Clone)]
pub struct ResolvedHttpRoute {
    pub host: String,
    pub service: String,
    pub port: u16,
    pub tls: ResolvedTls,
    pub redirect_https: bool,
    pub subdomain: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedTcpRoute {
    pub listen: u16,
    /// `Some` means HostSNI with TLS termination; `None` is raw TCP.
    pub sni: Option<String>,
    pub service: String,
    pub port: u16,
    pub tls: ResolvedTls,
    pub subdomain: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedUdpRoute {
    pub listen: u16,
    pub service: String,
    pub port: u16,
}

#[derive(Debug, Clone)]
pub enum ResolvedTls {
    Auto,
    Off,
    Manual { cert: PathBuf, key: PathBuf },
}

impl ResolvedConfig {
    /// Every host whose certificate is managed automatically.
    pub fn auto_hosts(&self) -> BTreeSet<String> {
        let mut hosts = BTreeSet::new();
        for route in &self.http_routes {
            if matches!(route.tls, ResolvedTls::Auto) {
                hosts.insert(route.host.clone());
            }
        }
        for route in &self.tcp_routes {
            if let Some(sni) = &route.sni
                && matches!(route.tls, ResolvedTls::Auto)
            {
                hosts.insert(sni.clone());
            }
        }
        hosts
    }

    /// Hosts with manually supplied certificates.
    pub fn manual_hosts(&self) -> BTreeMap<String, (PathBuf, PathBuf)> {
        let mut hosts = BTreeMap::new();
        for route in &self.http_routes {
            if let ResolvedTls::Manual { cert, key } = &route.tls {
                hosts.insert(route.host.clone(), (cert.clone(), key.clone()));
            }
        }
        for route in &self.tcp_routes {
            if let Some(sni) = &route.sni
                && let ResolvedTls::Manual { cert, key } = &route.tls
            {
                hosts.insert(sni.clone(), (cert.clone(), key.clone()));
            }
        }
        hosts
    }
}

pub fn load(path: &Path) -> Result<ResolvedConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading gateway config {}", path.display()))?;
    let config: Config =
        serde_yaml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    resolve(config, base_dir)
}

pub fn resolve(config: Config, base_dir: &Path) -> Result<ResolvedConfig> {
    let base_domain = config
        .base_domain
        .map(|d| {
            let domain = normalize_domain(&d)?;
            if domain.starts_with("*.") {
                bail!("base_domain must not be a wildcard");
            }
            Ok(domain)
        })
        .transpose()?;

    let acme = resolve_acme(config.acme, base_dir)?;
    let http = config.http;
    let http_redirect = http.redirect_https.unwrap_or(true);

    let mut http_routes = Vec::new();
    let mut hosts = BTreeSet::new();
    for route in http.routes {
        let subdomain = route.subdomain.unwrap_or(false);
        let host = resolve_host(
            route.host,
            subdomain,
            &route.service,
            base_domain.as_deref(),
        )?;
        if !hosts.insert(host.clone()) {
            bail!("duplicate HTTP host '{host}'");
        }
        if route.port == 0 {
            bail!("HTTP route for '{host}' needs a port between 1 and 65535");
        }
        let tls = resolve_tls(route.tls, base_dir)?;
        http_routes.push(ResolvedHttpRoute {
            host,
            service: validate_service(&route.service)?,
            port: route.port,
            tls,
            redirect_https: route.redirect_https.unwrap_or(http_redirect),
            subdomain,
        });
    }

    let mut tcp_routes = Vec::new();
    let mut tcp_seen: BTreeMap<u16, bool> = BTreeMap::new(); // listen -> is_tls
    for route in config.tcp.routes {
        if route.listen == 0 || route.port == 0 {
            bail!("TCP route needs listen and port between 1 and 65535");
        }
        if route.listen == 80 {
            bail!("TCP route cannot listen on port 80 (the HTTP listener owns it)");
        }
        let subdomain = route.subdomain.unwrap_or(false);
        let sni = match (route.sni, subdomain) {
            (Some(_), true) => bail!("a TCP route cannot set both 'sni' and 'subdomain: true'"),
            (Some(sni), false) => Some(normalize_domain(&sni)?),
            (None, true) => {
                let base = base_domain
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("subdomain: true requires base_domain"))?;
                Some(format!("{}.{}", service_label(&route.service)?, base))
            }
            (None, false) => None,
        };
        let tls = match route.tls {
            Some(spec) => resolve_tls(Some(spec), base_dir)?,
            None if sni.is_some() => ResolvedTls::Auto,
            None => ResolvedTls::Off,
        };
        if sni.is_none() {
            if !matches!(tls, ResolvedTls::Off) {
                bail!(
                    "plain TCP route on port {} cannot terminate TLS without 'sni'",
                    route.listen
                );
            }
            if route.listen == 443 {
                bail!("TCP route on port 443 requires 'sni' (it shares the HTTPS listener)");
            }
        }
        let is_tls = sni.is_some();
        match tcp_seen.get(&route.listen) {
            Some(previous) if *previous != is_tls => {
                bail!(
                    "TCP port {} mixes HostSNI routes and plain TCP routes",
                    route.listen
                );
            }
            Some(_) => {}
            None => {
                tcp_seen.insert(route.listen, is_tls);
            }
        }
        if is_tls && matches!(tls, ResolvedTls::Off) {
            bail!(
                "HostSNI route on port {} needs tls: auto or a manual certificate",
                route.listen
            );
        }
        tcp_routes.push(ResolvedTcpRoute {
            listen: route.listen,
            sni,
            service: validate_service(&route.service)?,
            port: route.port,
            tls,
            subdomain,
        });
    }
    // Within one listen port, each SNI (or the single plain route) must be unique.
    let mut tcp_targets = BTreeSet::new();
    for route in &tcp_routes {
        let key = (route.listen, route.sni.clone());
        if !tcp_targets.insert(key) {
            bail!(
                "duplicate TCP route on port {} for {:?}",
                route.listen,
                route.sni
            );
        }
    }

    let mut udp_routes = Vec::new();
    let mut udp_seen = BTreeSet::new();
    for route in config.udp.routes {
        if route.listen == 0 || route.port == 0 {
            bail!("UDP route needs listen and port between 1 and 65535");
        }
        if !udp_seen.insert(route.listen) {
            bail!("duplicate UDP route on port {}", route.listen);
        }
        udp_routes.push(ResolvedUdpRoute {
            listen: route.listen,
            service: validate_service(&route.service)?,
            port: route.port,
        });
    }

    Ok(ResolvedConfig {
        base_domain,
        acme,
        http_routes,
        tcp_routes,
        udp_routes,
    })
}

fn resolve_acme(acme: AcmeConfig, base_dir: &Path) -> Result<ResolvedAcme> {
    let storage_dir = acme
        .storage_dir
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CERT_DIR));
    let storage_dir = if storage_dir.is_absolute() {
        storage_dir
    } else {
        base_dir.join(storage_dir)
    };
    let directory_url = acme
        .directory_url
        .unwrap_or_else(|| "https://acme-v02.api.letsencrypt.org/directory".to_string());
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
                let file = if file.is_absolute() {
                    file
                } else {
                    base_dir.join(file)
                };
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
        Some(DnsProviderConfig::Exec {
            present,
            cleanup,
            ensure_cname,
        }) => {
            if present.is_empty() || cleanup.is_empty() {
                bail!("exec DNS provider needs non-empty 'present' and 'cleanup' commands");
            }
            if present.iter().any(|s| s.trim().is_empty())
                || cleanup.iter().any(|s| s.trim().is_empty())
            {
                bail!("exec DNS provider commands must not be empty");
            }
            Some(ResolvedDnsProvider::Exec {
                present,
                cleanup,
                ensure_cname,
            })
        }
    };
    Ok(ResolvedAcme {
        email: acme.email,
        challenge: acme.challenge.unwrap_or(ChallengeMode::Auto),
        storage_dir,
        directory_url,
        dns_provider,
    })
}

fn resolve_tls(spec: Option<TlsSpec>, base_dir: &Path) -> Result<ResolvedTls> {
    match spec {
        None => Ok(ResolvedTls::Auto),
        Some(TlsSpec::Word(TlsWord::Auto)) => Ok(ResolvedTls::Auto),
        Some(TlsSpec::Word(TlsWord::Off)) => Ok(ResolvedTls::Off),
        Some(TlsSpec::Manual(manual)) => {
            let _ = manual.mode;
            let cert = absolute_or(base_dir, manual.cert);
            let key = absolute_or(base_dir, manual.key);
            Ok(ResolvedTls::Manual { cert, key })
        }
    }
}

fn absolute_or(base: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn resolve_host(
    host: Option<String>,
    subdomain: bool,
    service: &str,
    base_domain: Option<&str>,
) -> Result<String> {
    match (host, subdomain) {
        (Some(_), true) => bail!("a route cannot set both 'host' and 'subdomain: true'"),
        (Some(host), false) => normalize_domain(&host),
        (None, true) => {
            let base = base_domain
                .ok_or_else(|| anyhow::anyhow!("subdomain: true requires base_domain"))?;
            Ok(format!("{}.{}", service_label(service)?, base))
        }
        (None, false) => bail!("a route needs 'host' or 'subdomain: true'"),
    }
}

fn validate_service(service: &str) -> Result<String> {
    let service = service.trim();
    if service.is_empty() {
        bail!("service name must not be empty");
    }
    if service.chars().any(|c| c.is_whitespace() || c == '/') {
        bail!("invalid service name {service:?}");
    }
    Ok(service.to_string())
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

fn normalize_domain(domain: &str) -> Result<String> {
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

    fn parse(yaml: &str) -> Result<ResolvedConfig> {
        let config: Config = serde_yaml::from_str(yaml)?;
        resolve(config, Path::new("/etc/roddare-gateway"))
    }

    #[test]
    fn example_config_parses_and_resolves() {
        // SAFETY: this test sets a process environment variable read only here.
        unsafe { std::env::set_var("DYNU_API_KEY", "test-key") };
        let yaml = include_str!("../config.example.yaml");
        let resolved = parse(yaml).unwrap();
        assert_eq!(resolved.base_domain.as_deref(), Some("apps.example.com"));
        let generated = resolved.http_routes.iter().find(|r| r.subdomain).unwrap();
        assert_eq!(generated.host, "web.apps.example.com");
        assert!(
            resolved
                .tcp_routes
                .iter()
                .any(|r| { r.listen == 8443 && r.sni.as_deref() == Some("db.apps.example.com") })
        );
        assert!(resolved.udp_routes.iter().any(|r| r.listen == 5353));
    }

    #[test]
    fn subdomain_replaces_underscores_and_lowercases() {
        assert_eq!(service_label("My_Service").unwrap(), "my-service");
    }

    #[test]
    fn invalid_configs_are_rejected() {
        assert!(
            parse("http:\n  routes:\n    - subdomain: true\n      service: web\n      port: 80\n")
                .is_err()
        );
        assert!(parse("base_domain: example.com\nhttp:\n  routes:\n    - host: a.example.com\n      subdomain: true\n      service: web\n      port: 80\n").is_err());
        assert!(
            parse("tcp:\n  routes:\n    - listen: 443\n      service: db\n      port: 5432\n")
                .is_err()
        );
        assert!(parse("base_domain: example.com\nhttp:\n  routes:\n    - subdomain: true\n      service: coordinator\n      port: 80\n").is_ok());
    }
}
