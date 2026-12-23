//! The Keeper's rules: what to do about the Instances on its Machine.
//!
//! - [`instance_diff`]: how they differ from the assignment — which ones to
//!   create, replace or remove.
//! - [`restart`]: when an exited one comes back (ADR 0002).

pub mod instance_diff;
pub mod restart;
