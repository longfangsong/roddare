//! The requests and answers of the Coordinator's API, other than declarations.

use crate::declarations::{
    DeclaredFile, EnvValue, LabelConstraint, MachinePort, Mount, PortProtocol,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
    /// Declared Files: content declared inline or from a Secret, mounted
    /// read-only into the Instance (PRD 0006).
    #[serde(default)]
    pub files: Vec<DeclaredFile>,
    /// Host device nodes under `/dev` exposed at the same path in the Instance.
    #[serde(default)]
    pub devices: Vec<String>,
    /// Extra Linux capabilities granted to the container beyond roddare's
    /// defaults.
    #[serde(default)]
    pub cap_add: Vec<String>,
    /// Size of the Instance's `/dev/shm` tmpfs, e.g. `2g`; absent for the
    /// default 64MB.
    #[serde(default)]
    pub shm_size: Option<String>,
    /// Resource limits by Linux name (e.g. `memlock`, `nofile`), with soft and
    /// hard set to the same value. `-1` means unlimited.
    #[serde(default)]
    pub ulimits: BTreeMap<String, i64>,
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

/// One of a Service's Machine ports forwarded straight to another Service.
///
/// The port is one the Service already declares as a Machine port, so its
/// protocol and bind come from that declaration. The target is a Service name
/// and port; addresses and how the forwarding is carried out stay the
/// cluster's business.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forwarding {
    /// The Service's own Machine port number that carries the traffic.
    pub port: u16,
    #[serde(default)]
    pub protocol: PortProtocol,
    /// The Service the traffic is for.
    pub to_service: String,
    /// The port on the target Service.
    pub to_port: u16,
}

/// A Service's complete forwarding intent: every Machine port it wants
/// forwarded straight to another Service. Ports left out go back to the
/// Service's own Instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardingPlan {
    #[serde(default)]
    pub forwards: Vec<Forwarding>,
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

#[cfg(test)]
mod tests {
    use super::*;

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
            devices: Vec::new(),
            cap_add: Vec::new(),
            shm_size: None,
            ulimits: BTreeMap::new(),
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
