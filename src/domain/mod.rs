//! The domain layer: the cluster's rules, with no knowledge of HTTP.
//!
//! Submodules, by the role whose rules they are:
//! - [`model`]: the vocabulary both roles share. It is what they tell each other
//!   about, and it is re-exported here.
//! - [`coordinator`]: the Desired state and the observed state, the rules over
//!   them, and where Services are placed.
//! - [`keeper`]: what a Keeper does about the Instances on its Machine.
//!
//! The two roles' rules never use each other.
//!
//! Layering: this project has three layers. `domain` holds rules, and does no IO
//! beyond the Coordinator's state file and its random secrets. `application`
//! orchestrates use cases and serves HTTP: `application/coordinator/` and
//! `application/keeper/` call the rules of their role, never the other way
//! round. `infra` provides the mechanisms that make Container Services run
//! (image pull, network setup, container execution — ADR 0005). It uses the
//! shared vocabulary, but calls no rule.

pub mod coordinator;
pub mod keeper;
pub mod model;

pub use model::{
    DeclaredFile, DnsEntry, EnvValue, InstancePhase, InstanceReport, LabelConstraint, MachinePort,
    Mount, PortBind, PortProtocol, RoutingPeer, SecretRef, ServiceSpec,
};
