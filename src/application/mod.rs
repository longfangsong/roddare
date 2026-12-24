//! The application layer: use-case orchestration over the domain.
//!
//! Submodules:
//! - [`coordinator`]: the Coordinator role's application service — it owns
//!   the two states, manages concurrency and persistence around them, and
//!   serves the HTTP/JSON API.
//! - [`keeper`]: the Keeper role's application service — it heartbeats to the
//!   Coordinator and uses runc to carry out the actions the domain decides on.
//! - [`protocol`]: what the two say to each other, so that neither depends on the
//!   other.
//!
//! Everything here is orchestration; all cluster rules live in `domain/`, and
//! all container-runtime mechanisms (image pull, network setup, execution) live
//! in `infra/`. The Keeper calls into both: domain for decisions, infra for
//! mechanism.

pub mod coordinator;
pub mod keeper;
pub mod protocol;
