//! The public client for the roddare cluster API.
//!
//! It carries the wire types shared with the Coordinator and a small
//! asynchronous client. A **Service** inside the cluster uses
//! [`Client::in_cluster`] and needs no **Access key**; a caller outside the
//! cluster uses [`Client::at`] with an **Access key**.

use base64::Engine as _;
use futures_util::StreamExt as _;
use reqwest::{Method, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

/// The reserved cluster-internal name of the Coordinator (PRD 0003).
pub const COORDINATOR_NAME: &str = "coordinator";
/// The DNS suffix every cluster name lives under.
pub const DNS_DOMAIN: &str = "roddare";
/// The cluster-internal Coordinator port.
pub const COORDINATOR_PORT: u16 = 7777;
/// The default address a Service uses to reach the Coordinator.
pub const IN_CLUSTER_URL: &str = "http://coordinator.roddare:7777";
/// The current API version prefix.
pub const API_VERSION: &str = "v1";

/// How long the Coordinator may take to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

// ---- Declarations ----------------------------------------------------------

/// A label equality a Machine must satisfy to run a Service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelConstraint {
    pub key: String,
    pub value: String,
}

/// The transport a Machine port carries. TCP unless the operator says UDP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortProtocol {
    #[default]
    Tcp,
    Udp,
}

impl PortProtocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            PortProtocol::Tcp => "tcp",
            PortProtocol::Udp => "udp",
        }
    }
}

/// Which of the Machine's addresses a Machine port answers on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortBind {
    /// Every address of the Machine: its LAN address and its loopback.
    #[default]
    Any,
    /// The Machine's loopback address only: only the Machine itself reaches it.
    Loopback,
}

/// A port on the Machine that runs the Service, forwarded to its Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachinePort {
    /// The Service's port, and the number the Machine answers on. Never 0.
    pub port: u16,
    #[serde(default)]
    pub protocol: PortProtocol,
    #[serde(default)]
    pub bind: PortBind,
}

impl MachinePort {
    /// How the operator writes it: `3425`, `3425/udp`, `127.0.0.1:3430`.
    pub fn label(&self) -> String {
        let mut out = String::new();
        if self.bind == PortBind::Loopback {
            out.push_str("127.0.0.1:");
        }
        out.push_str(&self.port.to_string());
        if self.protocol == PortProtocol::Udp {
            out.push_str("/udp");
        }
        out
    }
}

impl std::fmt::Display for MachinePort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label())
    }
}

/// A Volume mounted into a Container Service, at a path inside its Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mount {
    /// The Volume's name. It must already be declared.
    pub volume: String,
    /// Where it appears inside the Instance: an absolute path.
    pub path: String,
}

impl Mount {
    /// How the operator writes it: `data:/config`.
    pub fn label(&self) -> String {
        format!("{}:{}", self.volume, self.path)
    }
}

/// A body of content declared inline in a Service and mounted read-only at a
/// path in its Instance (PRD 0006). It travels with the Desired state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredFile {
    /// Where it appears inside the Instance: an absolute path.
    pub path: String,
    /// The file's content, written verbatim.
    pub content: String,
}

impl DeclaredFile {
    /// How the operator writes it: `/etc/app/config.yaml`.
    pub fn label(&self) -> String {
        self.path.clone()
    }
}

/// A reference to a **Secret** by name. Used in a Service declaration where a
/// value would otherwise be written inline, e.g. `env: { KEY: { secret: "key" } }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRef {
    pub secret: String,
}

/// An environment value in a Service declaration: either a literal value or a
/// reference to a **Secret** resolved by the Coordinator at heartbeat time.
/// Serialises as a plain string for a literal and as `{ "secret": "name" }`
/// for a reference, so existing declarations stay unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnvValue {
    Literal(String),
    Secret(SecretRef),
}

impl EnvValue {
    /// How the operator writes it in a readable listing. A Secret is shown by
    /// name, never by value.
    pub fn label(&self) -> String {
        match self {
            EnvValue::Literal(value) => value.clone(),
            EnvValue::Secret(reference) => format!("secret:{}", reference.secret),
        }
    }

    /// The literal value, if this is not a Secret reference.
    pub fn as_literal(&self) -> Option<&str> {
        match self {
            EnvValue::Literal(value) => Some(value),
            EnvValue::Secret(_) => None,
        }
    }
}

impl From<String> for EnvValue {
    fn from(value: String) -> Self {
        EnvValue::Literal(value)
    }
}

impl From<&str> for EnvValue {
    fn from(value: &str) -> Self {
        EnvValue::Literal(value.to_string())
    }
}

/// Canonical OCI capability name: uppercase and prefixed with `CAP_`. Accepts
/// names such as `SYS_ADMIN`, `CAP_NET_ADMIN` or lowercase variants. Returns
/// `None` when the name contains characters a capability name cannot have.
pub fn canonical_capability(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let upper = name.to_ascii_uppercase();
    let bare = upper.strip_prefix("CAP_").unwrap_or(&upper);
    if bare.is_empty() || !bare.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(format!("CAP_{bare}"))
}

/// A Container Service as declared by the operator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceSpec {
    /// Unique across the cluster; also the container name suffix (`roddare-<name>`).
    pub name: String,
    /// Image from a public registry.
    pub image: String,
    /// Overrides the image's `Cmd`; the image's `Entrypoint` still precedes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, EnvValue>,
    /// Overrides the image's `User`: `uid`, `name`, `uid:gid` or `name:group`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Placement constraint: only this Machine may run the Service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
    /// Placement constraints: label equalities the Machine must have.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<LabelConstraint>,
    /// Machine ports: ports on the Machine running the Service, forwarded to
    /// its Instance, for clients outside the cluster (PRD 0002).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<MachinePort>,
    /// Volumes mounted into the Instance. A Service mounting one is pinned to
    /// that Volume's Machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<Mount>,
    /// Declared Files: content declared inline and mounted read-only into the
    /// Instance (PRD 0006). Unlike a Volume, it does not pin the Service.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<DeclaredFile>,
    /// Extra Linux capabilities granted to the container beyond roddare's
    /// defaults, e.g. `SYS_ADMIN` or `CAP_NET_ADMIN`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_add: Vec<String>,
}

impl ServiceSpec {
    /// Canonical JSON of this declaration alone (used by the Keeper, which only
    /// holds a `ServiceSpec`).
    pub fn spec_json(&self) -> String {
        serde_json::to_string(self).expect("ServiceSpec always serializes")
    }
}

// ---- Views and requests ----------------------------------------------------

/// What `service ls` shows for one Service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceView {
    pub name: String,
    pub image: String,
    pub command: Option<Vec<String>>,
    pub env: BTreeMap<String, EnvValue>,
    /// Overrides the image's `User`: `uid`, `name`, `uid:gid` or `name:group`.
    #[serde(default)]
    pub user: Option<String>,
    pub on: Option<String>,
    pub constraints: Vec<LabelConstraint>,
    /// Machine ports: ports on the Machine running the Service, forwarded to
    /// its Instance (PRD 0002).
    pub ports: Vec<MachinePort>,
    /// Volumes mounted into the Instance. A Service mounting one is pinned to
    /// that Volume's Machine.
    #[serde(default)]
    pub mounts: Vec<Mount>,
    /// Declared Files: content declared inline and mounted read-only into the
    /// Instance (PRD 0006).
    #[serde(default)]
    pub files: Vec<DeclaredFile>,
    /// Extra Linux capabilities granted to the container beyond roddare's
    /// defaults.
    #[serde(default)]
    pub cap_add: Vec<String>,
    /// The Machine this Service is assigned to.
    pub machine: Option<String>,
    pub state: ServiceStateView,
    /// Restarts performed by the Keeper for the current Instance.
    pub restarts: u32,
    /// A readable reason for the last Instance exit, if known.
    #[serde(default)]
    pub last_exit_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ServiceStateView {
    Waiting {
        reason: String,
    },
    /// Its Machine is stale, so what its Instance is doing cannot be told.
    Unknown,
    Starting,
    Pulling,
    Running,
    /// The Instance exited and is waiting to be restarted; carries a readable
    /// explanation of the exit, not a raw code.
    Restarting {
        last_exit_reason: Option<String>,
    },
    /// A state this version of the SDK does not know, from a newer Coordinator.
    #[serde(other)]
    Other,
}

/// Whether a Volume can be used, or is on its way out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VolumeState {
    #[default]
    Active,
    /// The operator removed it, and its Machine has yet to delete its data. Its
    /// name stays taken until then.
    Deleting,
}

impl VolumeState {
    pub fn as_str(&self) -> &'static str {
        match self {
            VolumeState::Active => "active",
            VolumeState::Deleting => "deleting",
        }
    }
}

/// What `volume ls` shows for one Volume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeView {
    pub name: String,
    /// The Machine whose disk holds the data.
    pub machine: String,
    /// Names of the Services that mount it.
    pub users: Vec<String>,
    #[serde(default)]
    pub state: VolumeState,
}

/// A command to run once inside a running Service's Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
    /// The command and its arguments; the first entry is the program inside
    /// the Instance. Exec is non-interactive: stdin is not forwarded.
    #[serde(alias = "cmd")]
    pub command: Vec<String>,
}

/// The outcome of one exec run: the command's exit status and captured output.
/// A non-zero `exit_code` is still a successful API call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Which output stream a chunk of a streaming exec came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecStreamKind {
    Stdout,
    Stderr,
}

/// One newline-delimited JSON frame of the streaming exec response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ExecStreamMessage {
    Started,
    Stdout { data: String },
    Stderr { data: String },
    Finished { exit_code: i32 },
    Error { message: String },
}

/// A Volume to declare: its name and the Machine it lives on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeRequest {
    pub name: String,
    pub machine: String,
}

/// A Secret as listed by the API: its name and the Services that reference it.
/// Its value is never returned.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretView {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<String>,
}

/// A Secret to create or replace. `name` is required on create and may be
/// omitted on replace when it is already in the path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretRequest {
    #[serde(default)]
    pub name: String,
    pub value: String,
}

/// What `machine ls` shows for one Machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineView {
    pub name: String,
    pub labels: BTreeMap<String, String>,
    /// Seconds since the last heartbeat, computed by the Coordinator.
    pub heartbeat_age_secs: Option<u64>,
    pub stale: bool,
    /// Names of Services assigned to this Machine.
    pub services: Vec<String>,
    /// The Machine's slice of the cluster subnet space: its Instances live on
    /// `10.<subnet_index>.0/24` (ADR 0006).
    pub subnet_index: Option<u8>,
    /// The Machine's IPv4 LAN address as last reported by its Keeper; absent
    /// until the first heartbeat carries it.
    pub lan_ipv4: Option<String>,
    /// The Machine's IPv6 LAN address as last reported by its Keeper; absent
    /// on an IPv4-only Machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ipv6: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LabelsRequest {
    #[serde(default)]
    pub add: BTreeMap<String, String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
}

/// One Access key as listed by the API: its name, never the key itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessKeyView {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessKeyRequest {
    pub name: String,
}

/// The one-time answer when an Access key is created: the plaintext key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessKeyCreated {
    pub name: String,
    pub key: String,
}

// ---- Declaration files -----------------------------------------------------

/// One object in a **Declaration file** (PRD 0007): its `kind` says what it is,
/// and the object names itself. Order inside a file is irrelevant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
#[allow(clippy::large_enum_variant)]
pub enum Declaration {
    Service(ServiceSpec),
    Volume(VolumeRequest),
}

impl Declaration {
    /// How a diff names it: `service/web`, `volume/data`.
    pub fn label(&self) -> String {
        match self {
            Declaration::Service(spec) => format!("service/{}", spec.name),
            Declaration::Volume(volume) => format!("volume/{}", volume.name),
        }
    }
}

/// What submitting a declaration file would add and change, by kind and name.
/// `apply` removes nothing, so there is no removal column.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclarationDiff {
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub change: Vec<String>,
}

/// Read a declaration file: one YAML document per object. JSON is a subset of
/// YAML, so the same reader takes both. Empty documents are skipped.
///
/// A field that means nothing is refused, because a declaration is complete: a
/// misspelt `mounts` would otherwise run the Service without its data. Only files
/// are read this strictly. The same types also travel between the Coordinator and
/// Keepers of different versions, where a field one side does not know is normal.
pub fn parse_declarations(body: &[u8]) -> Result<Vec<Declaration>, String> {
    let mut declarations = Vec::new();
    for document in serde_yaml::Deserializer::from_slice(body) {
        let value = serde_yaml::Value::deserialize(document)
            .map_err(|e| format!("invalid declaration file: {e}"))?;
        if value.is_null() {
            continue;
        }
        let declaration =
            Declaration::deserialize(&value).map_err(|e| format!("invalid declaration: {e}"))?;
        let unknown = unknown_fields(&declaration, value);
        if !unknown.is_empty() {
            return Err(format!(
                "invalid declaration: {} has unknown fields: {}",
                declaration.label(),
                unknown.join(", ")
            ));
        }
        declarations.push(declaration);
    }
    Ok(declarations)
}

/// The paths of the fields in `value` that `declaration`, which was read from it,
/// did not take.
fn unknown_fields(declaration: &Declaration, mut value: serde_yaml::Value) -> Vec<String> {
    // `kind` chose the type and is not a field of it.
    if let Some(fields) = value.as_mapping_mut() {
        fields.remove("kind");
    }
    let mut unknown = Vec::new();
    let mut note = |path: serde_ignored::Path| unknown.push(path.to_string());
    let read = match declaration {
        Declaration::Service(_) => {
            serde_ignored::deserialize::<_, _, ServiceSpec>(value, &mut note).map(drop)
        }
        Declaration::Volume(_) => {
            serde_ignored::deserialize::<_, _, VolumeRequest>(value, &mut note).map(drop)
        }
    };
    debug_assert!(read.is_ok(), "the declaration was read from this value");
    unknown
}

/// Write declarations as a declaration file: one YAML document per object.
pub fn render_declarations(declarations: &[Declaration]) -> Result<String, String> {
    let mut file = String::new();
    for declaration in declarations {
        if !file.is_empty() {
            file.push_str("---\n");
        }
        file.push_str(
            &serde_yaml::to_string(declaration)
                .map_err(|e| format!("writing declarations: {e}"))?,
        );
    }
    Ok(file)
}

// ---- Client ----------------------------------------------------------------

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
    fn a_declaration_file_round_trips_and_skips_empty_documents() {
        let file = b"kind: volume\nname: data\nmachine: m1\n---\n\n---\nkind: service\nname: web\nimage: nginx:alpine\n";
        let declarations = parse_declarations(file).unwrap();
        assert_eq!(declarations.len(), 2);
        assert_eq!(declarations[0].label(), "volume/data");
        assert_eq!(declarations[1].label(), "service/web");

        let rendered = render_declarations(&declarations).unwrap();
        assert!(rendered.contains("kind: volume"), "{rendered}");
        assert!(rendered.contains("---"), "{rendered}");
        assert_eq!(
            parse_declarations(rendered.as_bytes()).unwrap(),
            declarations
        );
    }

    #[test]
    fn json_is_a_declaration_file_too() {
        let file = br#"{"kind":"service","name":"web","image":"nginx:alpine"}"#;
        let declarations = parse_declarations(file).unwrap();
        assert_eq!(declarations.len(), 1);
        assert_eq!(declarations[0].label(), "service/web");
    }

    #[test]
    fn an_empty_file_declares_nothing_and_an_unknown_kind_is_refused() {
        assert!(parse_declarations(b"").unwrap().is_empty());
        let err = parse_declarations(b"kind: task\nname: backup\n").unwrap_err();
        assert!(err.contains("task"), "{err}");
    }

    #[test]
    fn a_field_that_means_nothing_is_refused_and_named() {
        let file = b"kind: service\nname: db\nimage: postgres\nmount:\n  - volume: data\n";
        let err = parse_declarations(file).unwrap_err();
        assert!(err.contains("service/db") && err.contains("mount"), "{err}");

        let nested =
            b"kind: service\nname: db\nimage: postgres\nports:\n  - port: 80\n    protocl: udp\n";
        let err = parse_declarations(nested).unwrap_err();
        assert!(err.contains("ports.0.protocl"), "{err}");

        let volume = b"kind: volume\nname: data\nmachine: m1\nsize: 1\n";
        assert!(parse_declarations(volume).unwrap_err().contains("size"));
    }

    #[test]
    fn every_field_a_service_can_have_is_a_known_one() {
        let file = b"kind: service
name: db
image: postgres
command: [postgres]
env: {MODE: fast, PASSWORD: {secret: db-password}}
user: postgres
on: m1
constraints: [{key: disk, value: ssd}]
ports: [{port: 5432, protocol: tcp, bind: loopback}]
mounts: [{volume: data, path: /data}]
files: [{path: /etc/db.conf, content: x}]
cap_add: [SYS_NICE]
";
        let declarations = parse_declarations(file).unwrap();
        let exported = render_declarations(&declarations).unwrap();
        assert_eq!(
            parse_declarations(exported.as_bytes()).unwrap(),
            declarations
        );
    }

    #[test]
    fn a_service_state_from_a_newer_coordinator_can_still_be_read() {
        let read = |json| serde_json::from_str::<ServiceStateView>(json).unwrap();
        assert!(matches!(
            read(r#"{"kind":"draining","since":3}"#),
            ServiceStateView::Other
        ));
        assert!(matches!(
            read(r#"{"kind":"unknown"}"#),
            ServiceStateView::Unknown
        ));
    }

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

    #[test]
    fn service_views_expose_a_readable_exit_reason_not_a_raw_code() {
        let view = ServiceView {
            name: "web".to_string(),
            image: "nginx:alpine".to_string(),
            command: None,
            env: BTreeMap::new(),
            user: None,
            on: None,
            constraints: Vec::new(),
            ports: Vec::new(),
            mounts: Vec::new(),
            files: Vec::new(),
            cap_add: Vec::new(),
            machine: Some("m1".to_string()),
            state: ServiceStateView::Restarting {
                last_exit_reason: Some("killed by signal 9 (SIGKILL)".to_string()),
            },
            restarts: 1,
            last_exit_reason: Some("killed by signal 9 (SIGKILL)".to_string()),
        };
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["last_exit_reason"], "killed by signal 9 (SIGKILL)");
        assert_eq!(
            json["state"]["last_exit_reason"],
            "killed by signal 9 (SIGKILL)"
        );
        assert!(json.get("last_exit_code").is_none());
        assert!(json["state"].get("last_exit_code").is_none());
    }
}
