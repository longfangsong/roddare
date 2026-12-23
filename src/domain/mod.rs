//! The domain layer: the cluster's rules, with no knowledge of HTTP.
//!
//! Submodules:
//! - [`model`]: the core nouns — Services, Machines, Instances and their
//!   labels. Everything else in the domain is defined over these.
//! - [`state`]: the Desired state — what it is, how it persists, and its rules
//!   (validation, placement, labels) — plus the observed state and the
//!   questions answered over both states together.
//! - [`refusal`]: why the cluster refuses an operation.
//! - [`reconcile`]: the Keeper's reconciliation rules — which Instances to
//!   create, replace or remove as assignment diverges from reality.
//! - [`restart`]: the Keeper's restart policy for exited Instances (ADR 0002).
//!
//! Everything here is pure domain logic; the application layer
//! (`application/coordinator.rs`, `application/keeper.rs`) calls these
//! functions, never the other way round.
//!
//! Layering: this project has three layers. `domain` holds rules and knows
//! nothing about IO. `application` orchestrates use cases and serves HTTP.
//! `infra` provides the mechanisms that make Container Services run (image
//! pull, network setup, container execution — ADR 0005). Both application and
//! domain sit above infra; infra never calls upward.

pub mod model;
pub mod reconcile;
pub mod refusal;
pub mod restart;
pub mod state;

pub use model::{
    AccessKeyRecord, DeclaredFile, DnsEntry, EnvValue, InstancePhase, InstanceReport,
    LabelConstraint, MachinePort, MachineRecord, Mount, PortBind, PortProtocol, RoutingPeer,
    Secret, SecretRef, Service, ServiceSpec, Volume,
};

pub use refusal::Refusal;

pub use state::{
    CoordinatorListener, DesiredState, ObservedState, ServiceStatus, dns_entries, hash_access_key,
    last_exit_reason, load, place_unassigned_services, random_secret, restart_count, routing_peers,
    save_atomic, service_status, unreported_services, unreported_subnets,
};
