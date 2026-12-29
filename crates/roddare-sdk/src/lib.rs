//! The public client for the roddare cluster API.
//!
//! It carries the wire types shared with the Coordinator and a small
//! asynchronous client. A **Service** inside the cluster uses
//! [`Client::in_cluster`] and needs no **Access key**; a caller outside the
//! cluster uses [`Client::at`] with an **Access key**.
//!
//! - `declarations`: what an operator declares, and declaration files;
//! - `api`: the other requests and answers;
//! - `client`: the client and its errors.

mod api;
mod client;
mod declarations;

pub use api::{
    AccessKeyCreated, AccessKeyRequest, AccessKeyView, ErrorResponse, ExecRequest, ExecResult,
    ExecStreamKind, ExecStreamMessage, Forwarding, ForwardingPlan, LabelsRequest, MachineView,
    SecretRequest, SecretView, ServiceStateView, ServiceView, VolumeState, VolumeView,
};
pub use client::{Client, Error};
pub use declarations::{
    Declaration, DeclarationDiff, DeclaredFile, EnvValue, FileContent, LabelConstraint,
    MachinePort, Mount, PortBind, PortProtocol, SecretRef, ServiceSpec, VolumeRequest,
    canonical_capability, canonical_rlimit, parse_declarations, parse_size, render_declarations,
};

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
