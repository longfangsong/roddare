//! A Service in the Desired state: a declaration the cluster accepted, and the
//! Machine it is assigned to. What it can answer here it answers from itself;
//! [`status`] adds what the rest of the cluster knows.

mod status;

pub use status::ServiceStatus;
#[cfg(test)]
pub(super) use status::exit_reason;

use super::Refusal;
use super::validation::validate_spec;
use crate::domain::{EnvValue, FileContent, PortProtocol, ServiceSpec};
use serde::{Deserialize, Serialize};

/// A Service is waiting until a Machine is found for it, and is waiting again when
/// that Machine is withdrawn. Which Machine can take it depends on the rest of
/// the cluster, so [`DesiredState`](super::DesiredState) decides and only the
/// `coordinator` module can assign one.
///
/// One read from the state file is not validated again: a rule that became
/// stricter must not keep a cluster from starting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Service {
    spec: ServiceSpec,
    /// `None` while the Service waits to be placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    machine: Option<String>,
}

impl Service {
    /// Accept a declaration an Instance can be made from. The Service is waiting.
    pub fn declare(spec: ServiceSpec) -> Result<Service, Refusal> {
        validate_spec(&spec)?;
        Ok(Service {
            spec,
            machine: None,
        })
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    pub fn spec(&self) -> &ServiceSpec {
        &self.spec
    }

    /// The Machine this Service is assigned to. That is where placement put it, not
    /// the operator's `--on`, which only narrows the choice.
    pub fn machine(&self) -> Option<&str> {
        self.machine.as_deref()
    }

    pub fn is_assigned_to(&self, machine: &str) -> bool {
        self.machine() == Some(machine)
    }

    pub(super) fn assign(&mut self, machine: String) {
        self.machine = Some(machine);
    }

    /// Take its Machine from the Service, so that it is placed again.
    pub(super) fn withdraw(&mut self) {
        self.machine = None;
    }

    pub fn references_secret(&self, name: &str) -> bool {
        self.spec
            .env
            .values()
            .any(|value| matches!(value, EnvValue::Secret(reference) if reference.secret == name))
            || self.spec.files.iter().any(|file| {
                matches!(&file.content, FileContent::Secret(reference) if reference.secret == name)
            })
    }

    pub fn mounts(&self, volume: &str) -> bool {
        self.spec.mounts.iter().any(|m| m.volume == volume)
    }

    pub fn claims_port(&self, port: u16, protocol: PortProtocol) -> bool {
        self.spec
            .ports
            .iter()
            .any(|p| p.port == port && p.protocol == protocol)
    }
}
