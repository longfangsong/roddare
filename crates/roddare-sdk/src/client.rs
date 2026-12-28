//! The asynchronous client of the Coordinator's API, and its errors.

use crate::api::{
    AccessKeyCreated, AccessKeyRequest, AccessKeyView, ErrorResponse, ExecRequest, ExecResult,
    ExecStreamKind, ExecStreamMessage, ForwardingPlan, LabelsRequest, MachineView, SecretRequest,
    SecretView, ServiceView, VolumeView,
};
use crate::declarations::{DeclarationDiff, ServiceSpec, VolumeRequest};
use crate::{API_VERSION, IN_CLUSTER_URL};
use base64::Engine as _;
use futures_util::StreamExt as _;
use reqwest::{Method, Url};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::time::Duration;

/// How long the Coordinator may take to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum Error {
    /// The Coordinator could not be reached at all.
    Unreachable { url: String, message: String },
    /// The Coordinator answered with a non-success status.
    Api { status: u16, message: String },
    /// The response could not be read.
    Decode(String),
    /// Nothing can have this name, so nothing was sent.
    InvalidName(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Unreachable { url, message } => {
                write!(f, "cannot reach the Coordinator at {url}: {message}")
            }
            Error::Api { status, message } => write!(f, "HTTP {status}: {message}"),
            Error::Decode(message) => write!(f, "invalid Coordinator response: {message}"),
            Error::InvalidName(name) => write!(f, "{name:?} is not a usable name"),
        }
    }
}

impl std::error::Error for Error {}

/// What went wrong and every reason below it. reqwest's own message stops at
/// "error sending request", whatever kept it from being sent.
fn explain(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        message.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    message
}

fn decode_error(error: reqwest::Error) -> Error {
    Error::Decode(explain(error))
}

fn http_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT)
}

/// A client of the Coordinator's programmatic interface.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    access_key: Option<String>,
}

impl Client {
    /// A client for a Service inside the cluster: the reserved name, no key.
    pub fn in_cluster() -> Self {
        Self::at(IN_CLUSTER_URL)
    }

    /// A client for an explicit Coordinator address.
    pub fn at(url: &str) -> Self {
        let base = if url.contains("://") {
            url.to_string()
        } else {
            format!("http://{url}")
        };
        Client {
            http: http_client()
                .build()
                .expect("the default TLS configuration is usable"),
            base: base.trim_end_matches('/').to_string(),
            access_key: None,
        }
    }

    /// Present an Access key on every request.
    pub fn access_key(mut self, key: impl Into<String>) -> Self {
        self.access_key = Some(key.into());
        self
    }

    /// Trust the given PEM certificate in addition to the system roots.
    pub fn certificate_pem(mut self, pem: &[u8]) -> Result<Self, Error> {
        let cert = reqwest::Certificate::from_pem(pem)
            .map_err(|e| Error::Decode(format!("invalid certificate: {}", explain(e))))?;
        let http = http_client()
            .add_root_certificate(cert)
            .build()
            .map_err(|e| Error::Decode(format!("building HTTP client: {}", explain(e))))?;
        self.http = http;
        Ok(self)
    }

    /// The address of the resource at `path`, one entry per segment. A name in it
    /// stays one segment whatever it contains: a `/` or `?` is escaped.
    fn url(&self, path: &[&str]) -> Result<Url, Error> {
        let unreachable = |message: String| Error::Unreachable {
            url: self.base.clone(),
            message,
        };
        // These have a meaning of their own in a URL and cannot be escaped.
        if let Some(name) = path.iter().find(|name| matches!(**name, "" | "." | "..")) {
            return Err(Error::InvalidName(name.to_string()));
        }
        let mut url = Url::parse(&self.base).map_err(|e| unreachable(e.to_string()))?;
        url.path_segments_mut()
            .map_err(|()| unreachable("not an HTTP address".to_string()))?
            .pop_if_empty()
            .extend(["api", API_VERSION])
            .extend(path);
        Ok(url)
    }

    fn request(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        let mut req = self.http.request(method, url);
        if let Some(key) = &self.access_key {
            req = req.bearer_auth(key);
        }
        req
    }

    /// Send a request and return the answer, if it is a successful one.
    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response, Error> {
        let resp = req.send().await.map_err(|e| Error::Unreachable {
            url: self.base.clone(),
            message: explain(e),
        })?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let message = resp
            .json::<ErrorResponse>()
            .await
            .map(|e| e.error)
            .unwrap_or_else(|_| format!("HTTP {status}"));
        Err(Error::Api {
            status: status.as_u16(),
            message,
        })
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &[&str]) -> Result<T, Error> {
        let resp = self
            .send(self.request(Method::GET, self.url(path)?))
            .await?;
        resp.json().await.map_err(decode_error)
    }

    async fn delete(&self, path: &[&str]) -> Result<(), Error> {
        self.send(self.request(Method::DELETE, self.url(path)?))
            .await?;
        Ok(())
    }

    async fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &[&str],
        body: &impl Serialize,
    ) -> Result<T, Error> {
        let resp = self
            .send(self.request(method, self.url(path)?).json(body))
            .await?;
        resp.json().await.map_err(decode_error)
    }

    /// Post a declaration file (YAML or JSON) and return the response.
    async fn send_declarations(&self, url: Url, file: &[u8]) -> Result<reqwest::Response, Error> {
        self.send(
            self.request(Method::POST, url)
                .header("content-type", "application/yaml")
                .body(file.to_vec()),
        )
        .await
    }

    // ---- Declaration files ----

    /// Submit a declaration file: create what is new, replace what it declares.
    /// With `dry_run`, nothing changes and the answer says what would.
    pub async fn apply_declarations(
        &self,
        file: &[u8],
        dry_run: bool,
    ) -> Result<DeclarationDiff, Error> {
        let mut url = self.url(&["apply"])?;
        if dry_run {
            url.set_query(Some("dry_run=true"));
        }
        let resp = self.send_declarations(url, file).await?;
        resp.json().await.map_err(decode_error)
    }

    /// Remove what a declaration file names.
    pub async fn delete_declarations(&self, file: &[u8]) -> Result<(), Error> {
        self.send_declarations(self.url(&["delete"])?, file).await?;
        Ok(())
    }

    /// The whole Desired state as a declaration file.
    pub async fn desired_state(&self) -> Result<String, Error> {
        let resp = self
            .send(self.request(Method::GET, self.url(&["desired-state"])?))
            .await?;
        resp.text().await.map_err(decode_error)
    }

    // ---- Services ----

    pub async fn service_list(&self) -> Result<Vec<ServiceView>, Error> {
        self.get_json(&["services"]).await
    }

    pub async fn service_get(&self, name: &str) -> Result<ServiceView, Error> {
        self.get_json(&["services", name]).await
    }

    pub async fn service_create(&self, spec: &ServiceSpec) -> Result<ServiceView, Error> {
        self.send_json(Method::POST, &["services"], spec).await
    }

    pub async fn service_update(
        &self,
        name: &str,
        spec: &ServiceSpec,
    ) -> Result<ServiceView, Error> {
        self.send_json(Method::PUT, &["services", name], spec).await
    }

    pub async fn service_delete(&self, name: &str) -> Result<(), Error> {
        self.delete(&["services", name]).await
    }

    /// Ask the cluster to forward this Service's Machine ports straight to
    /// other Services. Called from the Service's own Instance, it names no
    /// Service: the Coordinator knows which one is asking. The whole plan
    /// replaces the previous one; a Service that cannot use it keeps working
    /// through its own Instance.
    pub async fn set_forwarding(&self, plan: &ForwardingPlan) -> Result<(), Error> {
        self.send(
            self.request(Method::PUT, self.url(&["forwarding"])?)
                .json(plan),
        )
        .await?;
        Ok(())
    }

    /// Withdraw this Service's forwarding plan.
    pub async fn clear_forwarding(&self) -> Result<(), Error> {
        self.delete(&["forwarding"]).await
    }

    /// Replace Service `name`'s forwarding plan. For callers outside the
    /// Service's Instance, such as an operator's tool.
    pub async fn service_set_forwarding(
        &self,
        name: &str,
        plan: &ForwardingPlan,
    ) -> Result<(), Error> {
        self.send(
            self.request(Method::PUT, self.url(&["services", name, "forwarding"])?)
                .json(plan),
        )
        .await?;
        Ok(())
    }

    /// Withdraw Service `name`'s forwarding plan.
    pub async fn service_clear_forwarding(&self, name: &str) -> Result<(), Error> {
        self.delete(&["services", name, "forwarding"]).await
    }

    /// Read a Service's logs. `previous` selects the Instance before the
    /// current one; `tail` keeps only the last N lines.
    pub async fn service_logs(
        &self,
        name: &str,
        previous: bool,
        tail: Option<usize>,
    ) -> Result<String, Error> {
        let mut url = self.url(&["services", name, "logs"])?;
        if previous {
            url.query_pairs_mut().append_pair("previous", "true");
        }
        if let Some(tail) = tail {
            url.query_pairs_mut().append_pair("tail", &tail.to_string());
        }
        let resp = self.send(self.request(Method::GET, url)).await?;
        resp.text().await.map_err(decode_error)
    }

    /// Read a Service's current logs (all retained lines).
    pub async fn service_log(&self, name: &str) -> Result<String, Error> {
        self.service_logs(name, false, None).await
    }

    pub async fn service_exec(&self, name: &str, command: &[String]) -> Result<ExecResult, Error> {
        self.send_json(
            Method::POST,
            &["services", name, "exec"],
            &ExecRequest {
                command: command.to_vec(),
            },
        )
        .await
    }

    /// Run a command in an Instance with a bidirectional stream: stdin chunks
    /// arrive on `stdin`, output chunks are passed to `on_output`, and the
    /// command's exit code is returned when it finishes.
    pub async fn service_exec_stream(
        &self,
        name: &str,
        command: &[String],
        tty: bool,
        mut stdin: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
        mut on_output: impl FnMut(ExecStreamKind, Vec<u8>),
    ) -> Result<i32, Error> {
        let mut url = self.url(&["services", name, "exec", "stream"])?;
        url.set_query(Some(if tty { "tty=true" } else { "tty=false" }));
        let (body_tx, body_rx) = tokio::sync::mpsc::unbounded_channel::<bytes::Bytes>();
        let mut start = serde_json::to_vec(&ExecRequest {
            command: command.to_vec(),
        })
        .map_err(|e| Error::Decode(e.to_string()))?;
        start.push(b'\n');
        let _ = body_tx.send(bytes::Bytes::from(start));
        tokio::spawn(async move {
            while let Some(chunk) = stdin.recv().await {
                if chunk.is_empty() {
                    continue;
                }
                if body_tx.send(bytes::Bytes::from(chunk)).is_err() {
                    break;
                }
            }
        });
        let body_stream = futures_util::stream::unfold(body_rx, |mut rx| async move {
            rx.recv()
                .await
                .map(|chunk| (Ok::<_, std::io::Error>(chunk), rx))
        });
        let resp = self
            .send(
                self.request(Method::POST, url)
                    .body(reqwest::Body::wrap_stream(body_stream)),
            )
            .await?;
        let mut stream = resp.bytes_stream();
        let mut buffer = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(decode_error)?;
            buffer.extend_from_slice(&chunk);
            while let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=pos).collect();
                let line = &line[..line.len() - 1];
                if line.is_empty() {
                    continue;
                }
                let message: ExecStreamMessage =
                    serde_json::from_slice(line).map_err(|e| Error::Decode(e.to_string()))?;
                match message {
                    ExecStreamMessage::Started => {}
                    ExecStreamMessage::Stdout { data } => {
                        let data = base64::engine::general_purpose::STANDARD
                            .decode(data.as_bytes())
                            .map_err(|e| Error::Decode(e.to_string()))?;
                        on_output(ExecStreamKind::Stdout, data);
                    }
                    ExecStreamMessage::Stderr { data } => {
                        let data = base64::engine::general_purpose::STANDARD
                            .decode(data.as_bytes())
                            .map_err(|e| Error::Decode(e.to_string()))?;
                        on_output(ExecStreamKind::Stderr, data);
                    }
                    ExecStreamMessage::Finished { exit_code } => return Ok(exit_code),
                    ExecStreamMessage::Error { message } => {
                        return Err(Error::Api {
                            status: 500,
                            message,
                        });
                    }
                }
            }
        }
        Err(Error::Decode(
            "exec stream ended before the command finished".to_string(),
        ))
    }

    // ---- Machines ----

    pub async fn machine_list(&self) -> Result<Vec<MachineView>, Error> {
        self.get_json(&["machines"]).await
    }

    pub async fn machine_label(
        &self,
        machine: &str,
        add: BTreeMap<String, String>,
        remove: Vec<String>,
    ) -> Result<(), Error> {
        let url = self.url(&["machines", machine, "labels"])?;
        let labels = LabelsRequest { add, remove };
        self.send(self.request(Method::POST, url).json(&labels))
            .await?;
        Ok(())
    }

    // ---- Volumes ----

    pub async fn volume_list(&self) -> Result<Vec<VolumeView>, Error> {
        self.get_json(&["volumes"]).await
    }

    pub async fn volume_create(&self, name: &str, machine: &str) -> Result<VolumeView, Error> {
        self.send_json(
            Method::POST,
            &["volumes"],
            &VolumeRequest {
                name: name.to_string(),
                machine: machine.to_string(),
            },
        )
        .await
    }

    pub async fn volume_delete(&self, name: &str) -> Result<(), Error> {
        self.delete(&["volumes", name]).await
    }

    // ---- Secrets ----

    pub async fn secret_list(&self) -> Result<Vec<SecretView>, Error> {
        self.get_json(&["secrets"]).await
    }

    pub async fn secret_get(&self, name: &str) -> Result<SecretView, Error> {
        self.get_json(&["secrets", name]).await
    }

    pub async fn secret_create(&self, name: &str, value: &str) -> Result<SecretView, Error> {
        self.send_json(
            Method::POST,
            &["secrets"],
            &SecretRequest {
                name: name.to_string(),
                value: value.to_string(),
            },
        )
        .await
    }

    pub async fn secret_update(&self, name: &str, value: &str) -> Result<SecretView, Error> {
        self.send_json(
            Method::PUT,
            &["secrets", name],
            &SecretRequest {
                name: name.to_string(),
                value: value.to_string(),
            },
        )
        .await
    }

    pub async fn secret_delete(&self, name: &str) -> Result<(), Error> {
        self.delete(&["secrets", name]).await
    }

    // ---- Access keys ----

    pub async fn key_list(&self) -> Result<Vec<AccessKeyView>, Error> {
        self.get_json(&["keys"]).await
    }

    pub async fn key_create(&self, name: &str) -> Result<AccessKeyCreated, Error> {
        self.send_json(
            Method::POST,
            &["keys"],
            &AccessKeyRequest {
                name: name.to_string(),
            },
        )
        .await
    }

    pub async fn key_revoke(&self, name: &str) -> Result<(), Error> {
        self.delete(&["keys", name]).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_stays_one_segment_of_the_address() {
        let url = |base: &str, name| {
            let url = Client::at(base).url(&["services", name])?;
            Ok::<_, Error>(url.to_string())
        };
        assert_eq!(
            url("coordinator:7777", "web").unwrap(),
            "http://coordinator:7777/api/v1/services/web"
        );
        assert_eq!(
            url("https://example.com/cluster/", "web").unwrap(),
            "https://example.com/cluster/api/v1/services/web"
        );
        for (name, escaped) in [
            ("../volumes/data", "..%2Fvolumes%2Fdata"),
            ("web?x=1", "web%3Fx=1"),
            ("web#1", "web%231"),
            ("%2e%2e", "%252e%252e"),
        ] {
            assert_eq!(
                url("http://c", name).unwrap(),
                format!("http://c/api/v1/services/{escaped}")
            );
        }
        for name in ["", ".", ".."] {
            let refused = url("http://c", name);
            assert!(matches!(refused, Err(Error::InvalidName(_))), "{name:?}");
        }
    }

    #[tokio::test]
    async fn an_unreachable_coordinator_says_why() {
        // A port that was just free: nothing listens on it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .unwrap()
            .port();
        let error = Client::at(&format!("127.0.0.1:{port}"))
            .service_list()
            .await
            .unwrap_err();
        let Error::Unreachable { message, .. } = error else {
            panic!("{error}");
        };
        assert!(message.contains("refused"), "{message}");
    }
}
