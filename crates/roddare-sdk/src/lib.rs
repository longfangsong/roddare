//! The public client for the roddare cluster API.
//!
//! It carries the wire types shared with the Coordinator and a small
//! asynchronous client. A **Service** inside the cluster uses
//! [`Client::in_cluster`] and needs no **Access key**; a caller outside the
//! cluster uses [`Client::at`] with an **Access key**.

use base64::Engine as _;
use futures_util::StreamExt as _;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
}

impl ServiceSpec {
    /// Canonical JSON of this declaration alone (used by the Keeper, which only
    /// holds a `ServiceSpec`).
    pub fn spec_json(&self) -> String {
        serde_json::to_string(self).expect("ServiceSpec always serializes")
    }
}

// ---- Stacks and Desired state ----------------------------------------------

/// A named group of Services and Volumes submitted as a whole. A Stack file is
/// this shape; Services may be written as a list or keyed by name, and Volumes
/// as a list or keyed by name.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StackSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<ServiceSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeRequest>,
    /// Reserved for Tasks; empty until Tasks are implemented.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<serde_json::Value>,
}

impl<'de> Deserialize<'de> for StackSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        parse_stack_spec(value).map_err(serde::de::Error::custom)
    }
}

fn parse_service_value(mut value: serde_json::Value) -> Result<ServiceSpec, String> {
    if let Some(map) = value.as_object_mut() {
        // An exported Service may carry its Stack membership; the declaration
        // itself does not.
        map.remove("stack");
    }
    serde_json::from_value(value).map_err(|e| format!("invalid Service declaration: {e}"))
}

fn parse_service_entry(name: &str, mut value: serde_json::Value) -> Result<ServiceSpec, String> {
    let map = value
        .as_object_mut()
        .ok_or_else(|| format!("Service '{name}' must be an object"))?;
    if !map
        .get("name")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|n| !n.is_empty())
    {
        map.insert(
            "name".to_string(),
            serde_json::Value::String(name.to_string()),
        );
    }
    parse_service_value(value)
}

fn parse_volume_entry(name: &str, value: serde_json::Value) -> Result<VolumeRequest, String> {
    let value = match value {
        serde_json::Value::String(machine) => {
            serde_json::json!({ "name": name, "machine": machine })
        }
        serde_json::Value::Object(mut map) => {
            if !map
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|n| !n.is_empty())
            {
                map.insert(
                    "name".to_string(),
                    serde_json::Value::String(name.to_string()),
                );
            }
            serde_json::Value::Object(map)
        }
        _ => {
            return Err(format!(
                "Volume '{name}' must be an object or a Machine name"
            ));
        }
    };
    serde_json::from_value(value).map_err(|e| format!("invalid Volume declaration: {e}"))
}

fn parse_stack_spec(value: serde_json::Value) -> Result<StackSpec, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "Stack file must be an object".to_string())?;

    // An exported desired-state document can be resubmitted per Stack: its
    // Stacks section names the members, and the declarations live in the
    // top-level Services and Volumes maps.
    if let Some(stacks) = object.get("stacks").and_then(serde_json::Value::as_object) {
        let name = object
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .or_else(|| {
                if stacks.len() == 1 {
                    stacks.keys().next().cloned()
                } else {
                    None
                }
            });
        if let Some(name) = name
            && let Some(stack) = stacks.get(&name).and_then(serde_json::Value::as_object)
        {
            let mut services = Vec::new();
            if let Some(items) = stack.get("services").and_then(serde_json::Value::as_array) {
                for item in items {
                    if let Some(service_name) = item.as_str() {
                        let value = object
                            .get("services")
                            .and_then(|s| s.get(service_name))
                            .cloned()
                            .ok_or_else(|| {
                                format!("Service '{service_name}' is missing from export")
                            })?;
                        services.push(parse_service_value(value)?);
                    } else {
                        services.push(parse_service_value(item.clone())?);
                    }
                }
            }
            let mut volumes = Vec::new();
            if let Some(items) = stack.get("volumes").and_then(serde_json::Value::as_array) {
                for item in items {
                    if let Some(volume_name) = item.as_str() {
                        let value = object
                            .get("volumes")
                            .and_then(|v| v.get(volume_name))
                            .cloned()
                            .ok_or_else(|| {
                                format!("Volume '{volume_name}' is missing from export")
                            })?;
                        volumes.push(parse_volume_entry(volume_name, value)?);
                    } else {
                        let volume_name = item
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        volumes.push(parse_volume_entry(volume_name, item.clone())?);
                    }
                }
            }
            return Ok(StackSpec {
                name,
                services,
                volumes,
                tasks: Vec::new(),
            });
        }
    }

    let name = object
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut services = Vec::new();
    match object.get("services") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                let service_name = item
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                services.push(parse_service_entry(service_name, item.clone())?);
            }
        }
        Some(serde_json::Value::Object(map)) => {
            for (service_name, value) in map {
                services.push(parse_service_entry(service_name, value.clone())?);
            }
        }
        Some(_) => return Err("Stack services must be a list or an object".to_string()),
    }

    let mut volumes = Vec::new();
    match object.get("volumes") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                let volume_name = item
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                volumes.push(parse_volume_entry(volume_name, item.clone())?);
            }
        }
        Some(serde_json::Value::Object(map)) => {
            for (volume_name, value) in map {
                volumes.push(parse_volume_entry(volume_name, value.clone())?);
            }
        }
        Some(_) => return Err("Stack volumes must be a list or an object".to_string()),
    }

    let tasks = match object.get("tasks") {
        Some(serde_json::Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };

    Ok(StackSpec {
        name,
        services,
        volumes,
        tasks,
    })
}

/// What a Stack submission would add, change or remove, by resource name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackDiff {
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub change: Vec<String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

/// What `stack ls` shows for one Stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackView {
    pub name: String,
    #[serde(default)]
    pub services: Vec<String>,
    #[serde(default)]
    pub volumes: Vec<String>,
}

/// The result of applying a Stack: the resulting Stack and what changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StackApplyResult {
    #[serde(flatten)]
    pub stack: StackView,
    #[serde(flatten)]
    pub diff: StackDiff,
}

/// A Service as written by the desired-state export: its declaration plus its
/// Stack membership, if any.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportedService {
    #[serde(flatten)]
    pub spec: ServiceSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
}

/// A Volume as written by the desired-state export, including its Stack.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportedVolume {
    pub name: String,
    pub machine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
}

/// The whole Desired state, or one Stack's slice of it, safe to commit:
/// Secret values are omitted and only their names are listed (ADR 0010).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DesiredStateExport {
    #[serde(default)]
    pub services: BTreeMap<String, ExportedService>,
    #[serde(default)]
    pub volumes: BTreeMap<String, ExportedVolume>,
    #[serde(default)]
    pub secrets: Vec<String>,
    #[serde(default)]
    pub stacks: BTreeMap<String, StackView>,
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
    /// The Machine this Service is assigned to.
    pub machine: Option<String>,
    /// The Stack this Service belongs to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    pub state: ServiceStateView,
    /// Restarts performed by the Keeper for the current Instance.
    pub restarts: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ServiceStateView {
    Waiting { reason: String },
    Starting,
    Pulling,
    Running,
    Restarting { last_exit_code: Option<i64> },
}

/// What `volume ls` shows for one Volume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeView {
    pub name: String,
    /// The Machine whose disk holds the data.
    pub machine: String,
    /// Names of the Services that mount it.
    pub users: Vec<String>,
    /// The Stack this Volume belongs to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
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
    /// The Machine's LAN address as last reported by its Keeper; absent until
    /// the first heartbeat carries it.
    pub lan_ip: Option<String>,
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

// ---- Client ----------------------------------------------------------------

#[derive(Debug)]
pub enum Error {
    /// The Coordinator could not be reached at all.
    Unreachable { url: String, message: String },
    /// The Coordinator answered with a non-success status.
    Api { status: u16, message: String },
    /// The response could not be read.
    Decode(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Unreachable { url, message } => {
                write!(f, "cannot reach the Coordinator at {url}: {message}")
            }
            Error::Api { status, message } => write!(f, "HTTP {status}: {message}"),
            Error::Decode(message) => write!(f, "invalid Coordinator response: {message}"),
        }
    }
}

impl std::error::Error for Error {}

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
            http: reqwest::Client::new(),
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
            .map_err(|e| Error::Decode(format!("invalid certificate: {e}")))?;
        let http = reqwest::Client::builder()
            .add_root_certificate(cert)
            .build()
            .map_err(|e| Error::Decode(format!("building HTTP client: {e}")))?;
        self.http = http;
        Ok(self)
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let mut req = self.http.request(method, format!("{}{path}", self.base));
        if let Some(key) = &self.access_key {
            req = req.bearer_auth(key);
        }
        req
    }

    async fn send(&self, method: Method, path: &str) -> Result<reqwest::Response, Error> {
        let resp = self
            .request(method, path)
            .send()
            .await
            .map_err(|e| Error::Unreachable {
                url: self.base.clone(),
                message: e.to_string(),
            })?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        Err(Self::api_error(resp).await)
    }

    async fn api_error(resp: reqwest::Response) -> Error {
        let status = resp.status().as_u16();
        let status_text = resp.status();
        let message = resp
            .json::<ErrorResponse>()
            .await
            .map(|e| e.error)
            .unwrap_or_else(|_| format!("HTTP {status_text}"));
        Error::Api { status, message }
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        let resp = self.send(Method::GET, path).await?;
        resp.json().await.map_err(|e| Error::Decode(e.to_string()))
    }

    async fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
    ) -> Result<T, Error> {
        let resp = self
            .request(method, path)
            .json(body)
            .send()
            .await
            .map_err(|e| Error::Unreachable {
                url: self.base.clone(),
                message: e.to_string(),
            })?;
        if !resp.status().is_success() {
            return Err(Self::api_error(resp).await);
        }
        resp.json().await.map_err(|e| Error::Decode(e.to_string()))
    }

    async fn send_empty(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
    ) -> Result<(), Error> {
        let resp = self
            .request(method, path)
            .json(body)
            .send()
            .await
            .map_err(|e| Error::Unreachable {
                url: self.base.clone(),
                message: e.to_string(),
            })?;
        if resp.status().is_success() {
            return Ok(());
        }
        Err(Self::api_error(resp).await)
    }

    // ---- Services ----

    pub async fn service_list(&self) -> Result<Vec<ServiceView>, Error> {
        self.get_json("/api/v1/services").await
    }

    pub async fn service_get(&self, name: &str) -> Result<ServiceView, Error> {
        self.get_json(&format!("/api/v1/services/{name}")).await
    }

    pub async fn service_create(&self, spec: &ServiceSpec) -> Result<ServiceView, Error> {
        self.send_json(Method::POST, "/api/v1/services", spec).await
    }

    pub async fn service_update(
        &self,
        name: &str,
        spec: &ServiceSpec,
    ) -> Result<ServiceView, Error> {
        self.send_json(Method::PUT, &format!("/api/v1/services/{name}"), spec)
            .await
    }

    pub async fn service_delete(&self, name: &str) -> Result<(), Error> {
        self.send(Method::DELETE, &format!("/api/v1/services/{name}"))
            .await?;
        Ok(())
    }

    pub async fn service_exec(&self, name: &str, command: &[String]) -> Result<ExecResult, Error> {
        self.send_json(
            Method::POST,
            &format!("/api/v1/services/{name}/exec"),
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
        let path = format!(
            "/api/v1/services/{name}/exec/stream?tty={}",
            if tty { "true" } else { "false" }
        );
        let resp = self
            .request(Method::POST, &path)
            .body(reqwest::Body::wrap_stream(body_stream))
            .send()
            .await
            .map_err(|e| Error::Unreachable {
                url: self.base.clone(),
                message: e.to_string(),
            })?;
        if !resp.status().is_success() {
            return Err(Self::api_error(resp).await);
        }
        let mut stream = resp.bytes_stream();
        let mut buffer = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| Error::Decode(e.to_string()))?;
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
        self.get_json("/api/v1/machines").await
    }

    pub async fn machine_label(
        &self,
        machine: &str,
        add: BTreeMap<String, String>,
        remove: Vec<String>,
    ) -> Result<(), Error> {
        self.send_empty(
            Method::POST,
            &format!("/api/v1/machines/{machine}/labels"),
            &LabelsRequest { add, remove },
        )
        .await
    }

    // ---- Volumes ----

    pub async fn volume_list(&self) -> Result<Vec<VolumeView>, Error> {
        self.get_json("/api/v1/volumes").await
    }

    pub async fn volume_create(&self, name: &str, machine: &str) -> Result<VolumeView, Error> {
        self.send_json(
            Method::POST,
            "/api/v1/volumes",
            &VolumeRequest {
                name: name.to_string(),
                machine: machine.to_string(),
            },
        )
        .await
    }

    pub async fn volume_delete(&self, name: &str) -> Result<(), Error> {
        self.send(Method::DELETE, &format!("/api/v1/volumes/{name}"))
            .await?;
        Ok(())
    }

    // ---- Secrets ----

    pub async fn secret_list(&self) -> Result<Vec<SecretView>, Error> {
        self.get_json("/api/v1/secrets").await
    }

    pub async fn secret_get(&self, name: &str) -> Result<SecretView, Error> {
        self.get_json(&format!("/api/v1/secrets/{name}")).await
    }

    pub async fn secret_create(&self, name: &str, value: &str) -> Result<SecretView, Error> {
        self.send_json(
            Method::POST,
            "/api/v1/secrets",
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
            &format!("/api/v1/secrets/{name}"),
            &SecretRequest {
                name: name.to_string(),
                value: value.to_string(),
            },
        )
        .await
    }

    pub async fn secret_delete(&self, name: &str) -> Result<(), Error> {
        self.send(Method::DELETE, &format!("/api/v1/secrets/{name}"))
            .await?;
        Ok(())
    }

    // ---- Stacks and Desired state ----

    pub async fn stack_list(&self) -> Result<Vec<StackView>, Error> {
        self.get_json("/api/v1/stacks").await
    }

    pub async fn stack_get(&self, name: &str) -> Result<StackView, Error> {
        self.get_json(&format!("/api/v1/stacks/{name}")).await
    }

    pub async fn stack_apply(
        &self,
        name: &str,
        spec: &StackSpec,
    ) -> Result<StackApplyResult, Error> {
        self.send_json(Method::POST, &format!("/api/v1/stacks/{name}"), spec)
            .await
    }

    pub async fn stack_preview(&self, name: &str, spec: &StackSpec) -> Result<StackDiff, Error> {
        self.send_json(
            Method::POST,
            &format!("/api/v1/stacks/{name}?dry_run=true"),
            spec,
        )
        .await
    }

    pub async fn stack_delete(&self, name: &str) -> Result<(), Error> {
        self.send(Method::DELETE, &format!("/api/v1/stacks/{name}"))
            .await?;
        Ok(())
    }

    pub async fn desired_state(&self, stack: Option<&str>) -> Result<DesiredStateExport, Error> {
        let path = match stack {
            Some(name) => format!("/api/v1/desired-state?stack={name}"),
            None => "/api/v1/desired-state".to_string(),
        };
        self.get_json(&path).await
    }

    // ---- Access keys ----

    pub async fn key_list(&self) -> Result<Vec<AccessKeyView>, Error> {
        self.get_json("/api/v1/keys").await
    }

    pub async fn key_create(&self, name: &str) -> Result<AccessKeyCreated, Error> {
        self.send_json(
            Method::POST,
            "/api/v1/keys",
            &AccessKeyRequest {
                name: name.to_string(),
            },
        )
        .await
    }

    pub async fn key_revoke(&self, name: &str) -> Result<(), Error> {
        self.send(Method::DELETE, &format!("/api/v1/keys/{name}"))
            .await?;
        Ok(())
    }
}
