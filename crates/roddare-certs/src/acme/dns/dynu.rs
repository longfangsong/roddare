//! The built-in Dynu DNS provider: REST API v2 with an `API-Key` header.

use crate::acme::dns::{BoxFuture, DnsHooks};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

const DYNU_BASE: &str = "https://api.dynu.com/v2";

#[derive(Clone)]
pub struct DynuProvider {
    api_key: String,
    base_url: String,
    http: reqwest::Client,
}

impl DynuProvider {
    pub fn new(api_key: String) -> Self {
        DynuProvider {
            api_key,
            base_url: DYNU_BASE.to_string(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .expect("building HTTP client"),
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base_url))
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

    async fn present_txt_record(&self, record_name: &str, value: &str) -> Result<()> {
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

    async fn cleanup_txt_record(&self, record_name: &str, value: &str) -> Result<()> {
        let root = self.get_root(record_name).await?;
        let mut outcome = Ok(());
        for record in self.records(record_name, "TXT").await? {
            if record.text_data.as_deref() == Some(value)
                && record.id != 0
                && let Err(e) = self.delete_record(root.id, record.id).await
            {
                // The others still have to go.
                outcome = Err(e);
            }
        }
        outcome
    }
}

impl DnsHooks for DynuProvider {
    fn present_txt<'a>(
        &'a self,
        _domain: &'a str,
        record_name: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.present_txt_record(record_name, value))
    }

    fn cleanup_txt<'a>(
        &'a self,
        _domain: &'a str,
        record_name: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.cleanup_txt_record(record_name, value))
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
    #[serde(default, rename = "textData")]
    text_data: Option<String>,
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

    /// Answer Dynu's API on a local port, refusing to delete record 1, and return
    /// the paths of the requests to delete one.
    async fn serve_dynu(listener: tokio::net::TcpListener) -> Vec<String> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut deleted = Vec::new();
        while deleted.len() < 2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            let request = String::from_utf8(request).unwrap();
            let path = request.split(' ').nth(1).unwrap();
            let (status, body) = if request.starts_with("DELETE") {
                deleted.push(path.to_string());
                if path.ends_with("/1") {
                    ("500 Error", "not now")
                } else {
                    ("200 OK", "{}")
                }
            } else if path.starts_with("/dns/getroot/") {
                ("200 OK", r#"{"id": 9, "domainName": "example.com"}"#)
            } else {
                (
                    "200 OK",
                    r#"{"dnsRecords": [{"id": 1, "textData": "value"},
                        {"id": 2, "textData": "another"}, {"id": 3, "textData": "value"}]}"#,
                )
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
        deleted
    }

    #[tokio::test]
    async fn a_record_that_cannot_be_deleted_is_reported_and_the_others_go() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut provider = DynuProvider::new("key".to_string());
        provider.base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(serve_dynu(listener));
        let error = provider
            .cleanup_txt_record("_acme-challenge.example.com", "value")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not now"), "{error}");
        assert_eq!(
            server.await.unwrap(),
            ["/dns/9/record/1", "/dns/9/record/3"]
        );
    }
}
