//! The gateway's declarative configuration file and its validation.

use crate::domain;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_PATH: &str = "/etc/roddare-gateway/config.yaml";
pub const DEFAULT_CERT_DIR: &str = "/etc/roddare-gateway/certs";

/// The ports the HTTP and HTTPS listeners bind. Defaults to 80/443; overridable
/// for tests and non-root runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ports {
    pub http: u16,
    pub https: u16,
}

impl Default for Ports {
    fn default() -> Self {
        Ports {
            http: 80,
            https: 443,
        }
    }
}

/// A listener the gateway must keep bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Listener {
    Tcp(u16),
    Udp(u16),
}

/// What a TCP listener port speaks, decided when the config is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpRole {
    /// Plain HTTP on the configured HTTP port.
    Http,
    /// TLS-terminating HTTP plus any HostSNI routes on the HTTPS port.
    Https,
    /// HostSNI routes on a port other than the HTTPS port.
    HostSni,
    /// A plain raw-TCP route.
    Raw,
}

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
    },
}

/// The commands an `exec` DNS provider runs. Shared by the raw config, the
/// resolved config and the runtime provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecHooks {
    pub present: Vec<String>,
    pub cleanup: Vec<String>,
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
    /// Required tag: only `mode: manual` is accepted for the object form.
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
    pub ports: Ports,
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
    Dynu { api_key: String },
    Exec(ExecHooks),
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
    Manual(CertPaths),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertPaths {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl ResolvedTls {
    pub fn is_off(&self) -> bool {
        matches!(self, ResolvedTls::Off)
    }

    pub fn scheme(&self) -> &'static str {
        if self.is_off() { "http" } else { "https" }
    }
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
    pub fn manual_hosts(&self) -> BTreeMap<String, CertPaths> {
        let mut hosts = BTreeMap::new();
        for route in &self.http_routes {
            if let ResolvedTls::Manual(paths) = &route.tls {
                hosts.insert(route.host.clone(), paths.clone());
            }
        }
        for route in &self.tcp_routes {
            if let Some(sni) = &route.sni
                && let ResolvedTls::Manual(paths) = &route.tls
            {
                hosts.insert(sni.clone(), paths.clone());
            }
        }
        hosts
    }

    /// Every listener the gateway must keep bound.
    pub fn listeners(&self) -> BTreeSet<Listener> {
        let mut keys = BTreeSet::new();
        keys.insert(Listener::Tcp(self.ports.http));
        keys.insert(Listener::Tcp(self.ports.https));
        for route in &self.tcp_routes {
            keys.insert(Listener::Tcp(route.listen));
        }
        for route in &self.udp_routes {
            keys.insert(Listener::Udp(route.listen));
        }
        keys
    }

    /// What a TCP port speaks, derived once from the resolved routes.
    pub fn tcp_role(&self, port: u16) -> Option<TcpRole> {
        if port == self.ports.http {
            return Some(TcpRole::Http);
        }
        if port == self.ports.https {
            return Some(TcpRole::Https);
        }
        let mut has_sni = false;
        let mut has_plain = false;
        for route in self.tcp_routes.iter().filter(|route| route.listen == port) {
            if route.sni.is_some() {
                has_sni = true;
            } else {
                has_plain = true;
            }
        }
        if has_sni {
            Some(TcpRole::HostSni)
        } else if has_plain {
            Some(TcpRole::Raw)
        } else {
            None
        }
    }

    /// The route for a request to `host`. An exact name wins over a wildcard,
    /// wherever the two are in the file.
    pub fn http_route_for(&self, host: &str) -> Option<&ResolvedHttpRoute> {
        let routes = || self.http_routes.iter();
        routes()
            .find(|route| route.host == host)
            .or_else(|| routes().find(|route| domain::matches(&route.host, host)))
    }

    /// The route for a connection to `port`. An exact name wins over a wildcard,
    /// also when the exact name is an HTTP route on the shared HTTPS port.
    pub fn tcp_route_for(&self, port: u16, sni: Option<&str>) -> Option<&ResolvedTcpRoute> {
        let on_port = || self.tcp_routes.iter().filter(|route| route.listen == port);
        if let Some(exact) = on_port().find(|route| route.sni.as_deref() == sni) {
            return Some(exact);
        }
        let name = sni?;
        if port == self.ports.https && self.http_routes.iter().any(|route| route.host == name) {
            return None;
        }
        on_port().find(|route| {
            route
                .sni
                .as_deref()
                .is_some_and(|pattern| domain::matches(pattern, name))
        })
    }

    pub fn udp_route(&self, port: u16) -> Option<&ResolvedUdpRoute> {
        self.udp_routes.iter().find(|route| route.listen == port)
    }
}

pub fn load(path: &Path, ports: Ports) -> Result<ResolvedConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading gateway config {}", path.display()))?;
    let config: Config =
        serde_yaml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    resolve(config, base_dir, ports)
}

pub fn resolve(config: Config, base_dir: &Path, ports: Ports) -> Result<ResolvedConfig> {
    if ports.http == ports.https {
        bail!("HTTP and HTTPS ports must differ (both are {})", ports.http);
    }
    let base_domain = config
        .base_domain
        .map(|d| {
            let domain = domain::normalize_domain(&d)?;
            if domain.starts_with("*.") {
                bail!("base_domain must not be a wildcard");
            }
            Ok(domain)
        })
        .transpose()?;

    let acme = resolve_acme(config.acme, base_dir)?;
    let http_routes = resolve_http_routes(config.http, base_dir, base_domain.as_deref())?;
    let tcp_routes = resolve_tcp_routes(config.tcp, base_dir, base_domain.as_deref(), ports)?;
    let udp_routes = resolve_udp_routes(config.udp)?;

    Ok(ResolvedConfig {
        ports,
        base_domain,
        acme,
        http_routes,
        tcp_routes,
        udp_routes,
    })
}

fn resolve_http_routes(
    http: HttpConfig,
    base_dir: &Path,
    base_domain: Option<&str>,
) -> Result<Vec<ResolvedHttpRoute>> {
    let http_redirect = http.redirect_https.unwrap_or(true);
    let mut http_routes = Vec::new();
    let mut hosts = BTreeSet::new();
    for route in http.routes {
        let subdomain = route.subdomain.unwrap_or(false);
        let host = resolve_host(route.host, subdomain, &route.service, base_domain)?;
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
    Ok(http_routes)
}

fn resolve_tcp_routes(
    tcp: TcpConfig,
    base_dir: &Path,
    base_domain: Option<&str>,
    ports: Ports,
) -> Result<Vec<ResolvedTcpRoute>> {
    let mut tcp_routes = Vec::new();
    let mut listen_is_tls: BTreeMap<u16, bool> = BTreeMap::new();
    for route in tcp.routes {
        if route.listen == 0 || route.port == 0 {
            bail!("TCP route needs listen and port between 1 and 65535");
        }
        if route.listen == ports.http {
            bail!(
                "TCP route cannot listen on port {} (the HTTP listener owns it)",
                ports.http
            );
        }
        let subdomain = route.subdomain.unwrap_or(false);
        let sni = match (route.sni, subdomain) {
            (Some(_), true) => bail!("a TCP route cannot set both 'sni' and 'subdomain: true'"),
            (Some(sni), false) => Some(domain::normalize_domain(&sni)?),
            (None, true) => Some(subdomain_host(&route.service, base_domain)?),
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
            if route.listen == ports.https {
                bail!(
                    "TCP route on port {} requires 'sni' (it shares the HTTPS listener)",
                    ports.https
                );
            }
        }
        let is_tls = sni.is_some();
        match listen_is_tls.get(&route.listen) {
            Some(previous) if *previous != is_tls => {
                bail!(
                    "TCP port {} mixes HostSNI routes and plain TCP routes",
                    route.listen
                );
            }
            Some(_) => {}
            None => {
                listen_is_tls.insert(route.listen, is_tls);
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
    Ok(tcp_routes)
}

fn resolve_udp_routes(udp: UdpConfig) -> Result<Vec<ResolvedUdpRoute>> {
    let mut udp_routes = Vec::new();
    let mut udp_ports = BTreeSet::new();
    for route in udp.routes {
        if route.listen == 0 || route.port == 0 {
            bail!("UDP route needs listen and port between 1 and 65535");
        }
        if !udp_ports.insert(route.listen) {
            bail!("duplicate UDP route on port {}", route.listen);
        }
        udp_routes.push(ResolvedUdpRoute {
            listen: route.listen,
            service: validate_service(&route.service)?,
            port: route.port,
        });
    }
    Ok(udp_routes)
}

fn resolve_acme(acme: AcmeConfig, base_dir: &Path) -> Result<ResolvedAcme> {
    let storage_dir = acme
        .storage_dir
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CERT_DIR));
    let storage_dir = absolute_or(base_dir, storage_dir);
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
        dns_provider,
    })
}

fn resolve_tls(spec: Option<TlsSpec>, base_dir: &Path) -> Result<ResolvedTls> {
    match spec {
        None => Ok(ResolvedTls::Auto),
        Some(TlsSpec::Word(TlsWord::Auto)) => Ok(ResolvedTls::Auto),
        Some(TlsSpec::Word(TlsWord::Off)) => Ok(ResolvedTls::Off),
        Some(TlsSpec::Manual(ManualTls {
            mode: ManualMode::Manual,
            cert,
            key,
        })) => Ok(ResolvedTls::Manual(CertPaths {
            cert: absolute_or(base_dir, cert),
            key: absolute_or(base_dir, key),
        })),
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
        (Some(host), false) => domain::normalize_domain(&host),
        (None, true) => subdomain_host(service, base_domain),
        (None, false) => bail!("a route needs 'host' or 'subdomain: true'"),
    }
}

fn subdomain_host(service: &str, base_domain: Option<&str>) -> Result<String> {
    let base =
        base_domain.ok_or_else(|| anyhow::anyhow!("subdomain: true requires base_domain"))?;
    Ok(format!("{}.{}", domain::service_label(service)?, base))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> Result<ResolvedConfig> {
        parse_with_ports(yaml, Ports::default())
    }

    fn parse_with_ports(yaml: &str, ports: Ports) -> Result<ResolvedConfig> {
        let config: Config = serde_yaml::from_str(yaml)?;
        resolve(config, Path::new("/etc/roddare-gateway"), ports)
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

    #[test]
    fn tcp_route_rules_follow_the_configured_ports() {
        let ports = Ports {
            http: 8080,
            https: 8443,
        };
        // Port 80 is free once HTTP moves to 8080.
        assert!(
            parse_with_ports(
                "tcp:\n  routes:\n    - listen: 80\n      service: db\n      port: 5432\n",
                ports
            )
            .is_ok()
        );
        // The plain route on the HTTPS port is rejected at the configured port.
        assert!(
            parse_with_ports(
                "tcp:\n  routes:\n    - listen: 8443\n      service: db\n      port: 5432\n",
                ports
            )
            .is_err()
        );
        // ... while 443 is now an ordinary raw TCP port.
        assert!(
            parse_with_ports(
                "tcp:\n  routes:\n    - listen: 443\n      service: db\n      port: 5432\n",
                ports
            )
            .is_ok()
        );
    }

    #[test]
    fn listener_plan_and_roles_are_derived_from_the_config() {
        let yaml = "\
http:
  routes:
    - host: a.example.com
      service: web
      port: 8080
tcp:
  routes:
    - listen: 5432
      service: db
      port: 5432
    - listen: 9443
      sni: admin.example.com
      service: admin
      port: 9000
udp:
  routes:
    - listen: 5353
      service: dns
      port: 5353
";
        let resolved = parse(yaml).unwrap();
        let listeners = resolved.listeners();
        for key in [
            Listener::Tcp(80),
            Listener::Tcp(443),
            Listener::Tcp(5432),
            Listener::Tcp(9443),
            Listener::Udp(5353),
        ] {
            assert!(listeners.contains(&key), "missing {key:?}");
        }
        assert_eq!(resolved.tcp_role(80), Some(TcpRole::Http));
        assert_eq!(resolved.tcp_role(443), Some(TcpRole::Https));
        assert_eq!(resolved.tcp_role(5432), Some(TcpRole::Raw));
        assert_eq!(resolved.tcp_role(9443), Some(TcpRole::HostSni));
        assert_eq!(resolved.tcp_role(9999), None);
        assert!(resolved.http_route_for("a.example.com").is_some());
        assert!(resolved.http_route_for("b.example.com").is_none());
        assert_eq!(
            resolved
                .tcp_route_for(9443, Some("admin.example.com"))
                .unwrap()
                .service,
            "admin"
        );
        assert!(resolved.udp_route(5353).is_some());
    }

    #[test]
    fn an_exact_http_host_wins_over_a_wildcard_listed_before_it() {
        let yaml = "\
http:
  routes:
    - host: '*.example.com'
      service: any
      port: 1
    - host: www.example.com
      service: web
      port: 1
";
        let resolved = parse(yaml).unwrap();
        let service = |host| {
            resolved
                .http_route_for(host)
                .map(|route| route.service.as_str())
        };
        assert_eq!(service("www.example.com"), Some("web"));
        assert_eq!(service("other.example.com"), Some("any"));
        assert_eq!(service("example.com"), None);
    }

    #[test]
    fn a_wildcard_sni_route_serves_the_names_it_covers() {
        let yaml = "\
http:
  routes:
    - host: www.example.com
      service: web
      port: 8080
tcp:
  routes:
    - listen: 443
      sni: '*.example.com'
      service: any
      port: 1
    - listen: 443
      sni: one.example.com
      service: one
      port: 1
";
        let resolved = parse(yaml).unwrap();
        let service = |sni| {
            resolved
                .tcp_route_for(443, sni)
                .map(|route| route.service.as_str())
        };
        assert_eq!(service(Some("other.example.com")), Some("any"));
        assert_eq!(service(Some("one.example.com")), Some("one"));
        assert_eq!(service(Some("a.b.example.com")), None);
        // An HTTP route's own host is not the wildcard's to take.
        assert_eq!(service(Some("www.example.com")), None);
        assert_eq!(service(None), None);
    }
}
