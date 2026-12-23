//! The Coordinator's rules: what the cluster is asked to maintain, what Keepers
//! report, and which Machine runs which Service. No HTTP, no axum.
//!
//! - [`model`]: the records the Desired state holds;
//! - [`desired`]: the operator's declarations and the rules over them;
//! - [`observed`]: what Keepers last reported — in memory only, rebuilt from
//!   heartbeats after a Coordinator restart (ADR 0003);
//! - [`placement`]: which Machine takes which Service, and why one waits;
//! - [`port_claims`]: who may use which port of a Machine;
//! - [`service_status`]: what a Service is doing right now;
//! - [`addressing`]: the DNS entries and routes Keepers are given;
//! - [`validation`]: what a declaration must look like to be taken;
//! - [`refusal`]: why the cluster refuses an operation.

mod addressing;
mod desired;
mod model;
mod observed;
mod placement;
mod port_claims;
mod refusal;
mod service_status;
mod validation;

pub use addressing::{dns_entries, routing_peers, unreported_services, unreported_subnets};
pub use desired::DesiredState;
pub use model::{AccessKeyHash, AccessKeyRecord, MachineRecord, Secret, Service, Volume};
pub use observed::ObservedState;
pub use port_claims::ReservedPort;
pub use refusal::Refusal;
pub use service_status::{ServiceStatus, last_exit_reason, restart_count, service_status};

#[cfg(test)]
mod tests;
