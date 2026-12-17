//! DNS providers for ACME DNS-01 challenges and generated-subdomain CNAMEs.

use crate::config::ResolvedDnsProvider;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

#[derive(Clone)]
pub enum DnsProvider {
    Dynu(DynuProvider),
    Exec(ExecProvider),
}

impl DnsProvider {
    pub fn from_config(cfg: &Option<ResolvedDnsProvider>) -> Option<Self> {
        cfg.as_ref().map(|cfg| match cfg {
            ResolvedDnsProvider::Dynu { api_key } => {
                DnsProvider::Dynu(DynuProvider::new(api_key.clone()))
            }
            ResolvedDnsProvider::Exec {
                present,
                cleanup,
                ensure_cname,
            } => DnsProvider::Exec(ExecProvider {
                present: present.clone(),
                cleanup: cleanup.clone(),
                ensure_cname: ensure_cname.clone(),
            }),
        })
    }

    pub fn supports_cname(&self) -> bool {
        match self {
            DnsProvider::Dynu(_) => true,
            DnsProvider::Exec(provider) => provider.ensure_cname.is_some(),
        }
    }

    pub async fn present_txt(&self, domain: &str, record_name: &str, value: &str) -> Result<()> {
        match self {
            DnsProvider::Dynu(provider) => provider.present_txt(record_name, value).await,
            DnsProvider::Exec(provider) => run_command(
                &provider.present,
                &[
                    ("RODDARE_DNS_DOMAIN", domain),
                    ("RODDARE_DNS_RECORD_NAME", record_name),
                    ("RODDARE_DNS_RECORD_VALUE", value),
                ],
            )
            .await
            .context("exec DNS provider present"),
        }
    }

    pub async fn cleanup_txt(&self, domain: &str, record_name: &str, value: &str) -> Result<()> {
        match self {
            DnsProvider::Dynu(provider) => provider.cleanup_txt(record_name, value).await,
            DnsProvider::Exec(provider) => run_command(
                &provider.cleanup,
                &[
                    ("RODDARE_DNS_DOMAIN", domain),
                    ("RODDARE_DNS_RECORD_NAME", record_name),
                    ("RODDARE_DNS_RECORD_VALUE", value),
                ],
            )
            .await
            .context("exec DNS provider cleanup"),
        }
    }

    pub async fn ensure_cname(&self, name: &str, target: &str) -> Result<()> {
        match self {
            DnsProvider::Dynu(provider) => provider.ensure_cname(name, target).await,
            DnsProvider::Exec(provider) => {
                let Some(command) = &provider.ensure_cname else {
                    return Ok(());
                };
                run_command(
                    command,
                    &[
                        ("RODDARE_DNS_CNAME_NAME", name),
                        ("RODDARE_DNS_CNAME_TARGET", target),
                    ],
                )
                .await
                .context("exec DNS provider ensure_cname")
            }
        }
    }
}

#[derive(Clone)]
pub struct ExecProvider {
    pub present: Vec<String>,
    pub cleanup: Vec<String>,
    pub ensure_cname: Option<Vec<String>>,
}

async fn run_command(command: &[String], envs: &[(&str, &str)]) -> Result<()> {
    let Some((program, args)) = command.split_first() else {
        bail!("empty DNS provider command");
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let output = cmd
        .output()
        .await
        .with_context(|| format!("spawning DNS provider command {program}"))?;
    if !output.status.success() {
        bail!(
            "DNS provider command {program} exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

// ---- Dynu -------------------------------------------------------------------

const DYNU_BASE: &str = "https://api.dynu.com/v2";

#[derive(Clone)]
pub struct DynuProvider {
    api_key: String,
    http: reqwest::Client,
    base: String,
}

impl DynuProvider {
    pub fn new(api_key: String) -> Self {
        DynuProvider {
            api_key,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .expect("building HTTP client"),
            base: DYNU_BASE.to_string(),
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .header("API-Key", &self.api_key)
            .header("Accept", "application/json")
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T> {
        let resp = self
            .request(reqwest::Method::GET, path)
            .send()
            .await
            .with_context(|| format!("Dynu GET {path}"))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("Dynu GET {path} failed ({status}): {body}");
        }
        serde_json::from_str(&body)
            .with_context(|| format!("parsing Dynu response from {path}: {body}"))
    }

    async fn get_root(&self, hostname: &str) -> Result<DynuRoot> {
        let root: DynuRoot = self.get_json(&format!("/dns/getroot/{hostname}")).await?;
        if root.id == 0 || root.domain_name.is_empty() {
            bail!("Dynu could not find root domain for {hostname}");
        }
        Ok(root)
    }

    async fn records(&self, hostname: &str, record_type: &str) -> Result<Vec<DynuRecord>> {
        let response: DynuRecords = self
            .get_json(&format!("/dns/record/{hostname}?recordType={record_type}"))
            .await?;
        Ok(response.dns_records)
    }

    async fn create_record(&self, domain_id: i64, body: serde_json::Value) -> Result<()> {
        let resp = self
            .request(reqwest::Method::POST, &format!("/dns/{domain_id}/record"))
            .json(&body)
            .send()
            .await
            .context("Dynu create record")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("Dynu create record failed ({status}): {text}");
        }
        Ok(())
    }

    async fn delete_record(&self, domain_id: i64, record_id: i64) -> Result<()> {
        let resp = self
            .request(
                reqwest::Method::DELETE,
                &format!("/dns/{domain_id}/record/{record_id}"),
            )
            .send()
            .await
            .context("Dynu delete record")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("Dynu delete record failed ({status}): {text}");
        }
        Ok(())
    }

    pub async fn present_txt(&self, record_name: &str, value: &str) -> Result<()> {
        let root = self.get_root(record_name).await?;
        let existing = self.records(record_name, "TXT").await.unwrap_or_default();
        if existing
            .iter()
            .any(|r| r.text_data.as_deref() == Some(value))
        {
            return Ok(());
        }
        let node = node_name(record_name, &root.domain_name);
        let body = json!({
            "domainId": root.id,
            "domainName": root.domain_name,
            "hostname": record_name,
            "nodeName": node,
            "recordType": "TXT",
            "textData": value,
            "state": true,
            "ttl": 120,
        });
        self.create_record(root.id, body).await
    }

    pub async fn cleanup_txt(&self, record_name: &str, value: &str) -> Result<()> {
        let root = self.get_root(record_name).await?;
        let records = self.records(record_name, "TXT").await.unwrap_or_default();
        for record in records {
            if record.text_data.as_deref() == Some(value) && record.id != 0 {
                let _ = self.delete_record(root.id, record.id).await;
            }
        }
        Ok(())
    }

    pub async fn ensure_cname(&self, name: &str, target: &str) -> Result<()> {
        let root = self.get_root(name).await?;
        let target = target.trim_end_matches('.').to_ascii_lowercase();
        let records = self.records(name, "CNAME").await.unwrap_or_default();
        if records.iter().any(|r| {
            r.host
                .as_deref()
                .map(|h| h.trim_end_matches('.').eq_ignore_ascii_case(&target))
                .unwrap_or(false)
        }) {
            return Ok(());
        }
        for record in records {
            if record.id != 0 {
                let _ = self.delete_record(root.id, record.id).await;
            }
        }
        let node = node_name(name, &root.domain_name);
        let body = json!({
            "domainId": root.id,
            "domainName": root.domain_name,
            "hostname": name,
            "nodeName": node,
            "recordType": "CNAME",
            "host": target,
            "state": true,
            "ttl": 300,
        });
        self.create_record(root.id, body).await
    }
}

fn node_name(fqdn: &str, root: &str) -> String {
    let fqdn = fqdn.trim_end_matches('.');
    let root = root.trim_end_matches('.');
    let suffix = format!(".{root}");
    if fqdn == root {
        "@".to_string()
    } else if let Some(node) = fqdn.strip_suffix(&suffix) {
        node.to_string()
    } else {
        fqdn.to_string()
    }
}

#[derive(Debug, Deserialize)]
struct DynuRoot {
    #[serde(default)]
    id: i64,
    #[serde(default, rename = "domainName")]
    domain_name: String,
}

#[derive(Debug, Deserialize)]
struct DynuRecords {
    #[serde(default, rename = "dnsRecords")]
    dns_records: Vec<DynuRecord>,
}

#[derive(Debug, Deserialize)]
struct DynuRecord {
    #[serde(default)]
    id: i64,
    #[serde(default, rename = "recordType")]
    _record_type: String,
    #[serde(default, rename = "textData")]
    text_data: Option<String>,
    #[serde(default)]
    host: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_name_is_relative_to_root() {
        assert_eq!(
            node_name("_acme-challenge.web.apps.example.com", "example.com"),
            "_acme-challenge.web.apps"
        );
        assert_eq!(node_name("example.com", "example.com"), "@");
    }

    #[tokio::test]
    async fn exec_provider_passes_the_documented_environment() {
        let path = std::env::temp_dir().join(format!(
            "roddare-gateway-dns-test-{}.txt",
            std::process::id()
        ));
        let script = format!(
            "printf '%s|%s|%s' \"$RODDARE_DNS_DOMAIN\" \"$RODDARE_DNS_RECORD_NAME\" \"$RODDARE_DNS_RECORD_VALUE\" > {}",
            path.display()
        );
        let provider = DnsProvider::Exec(ExecProvider {
            present: vec!["/bin/sh".into(), "-c".into(), script],
            cleanup: vec!["/bin/true".into()],
            ensure_cname: None,
        });
        provider
            .present_txt(
                "web.example.com",
                "_acme-challenge.web.example.com",
                "value",
            )
            .await
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "web.example.com|_acme-challenge.web.example.com|value"
        );
        let _ = std::fs::remove_file(path);
    }
}
