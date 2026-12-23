//! Who may use which port of a Machine: the ports Services claim, and the one that
//! is reserved.

use super::placement::only_machine;
use super::{DesiredState, Refusal, Service};
use crate::domain::{MachinePort, PortProtocol, ServiceSpec};

/// A port of one Machine that no Service may claim as a Machine port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservedPort {
    pub machine: String,
    pub port: u16,
    pub protocol: PortProtocol,
}

impl DesiredState {
    /// Take its Machine from every Service that was placed on a port that is
    /// reserved now, so that it is placed again somewhere else.
    pub fn withdraw_from_reserved_port(&mut self, reserved: &ReservedPort) {
        for svc in self.services.values_mut() {
            if svc.machine.as_ref() == Some(&reserved.machine)
                && claims_reserved(&svc.spec, reserved).is_some()
            {
                svc.machine = None;
            }
        }
    }

    /// Refuse a declaration pinned to a Machine where one of its Machine ports is
    /// spoken for. That is knowable at submission, so it is refused rather than
    /// left to wait.
    pub(super) fn check_pinned_ports(
        &self,
        spec: &ServiceSpec,
        reserved: &ReservedPort,
    ) -> Result<(), Refusal> {
        let Some(machine) = only_machine(spec, &self.volumes) else {
            return Ok(());
        };
        match self.port_conflict(machine, spec, reserved) {
            Some(conflict) => Err(Refusal::Conflict(conflict)),
            None => Ok(()),
        }
    }

    /// What keeps `spec`'s Machine ports off `machine` right now, if anything.
    ///
    /// A Machine port is claimed by its port number and protocol, per Machine:
    /// the same number may be published on two different Machines, and TCP and
    /// UDP on one number do not collide (PRD 0002). A Service claims its ports
    /// on the Machine it is assigned to, and on the only one it can run on even
    /// while it waits: another Service taking them could keep it waiting forever.
    pub(super) fn port_conflict(
        &self,
        machine: &str,
        spec: &ServiceSpec,
        reserved: &ReservedPort,
    ) -> Option<String> {
        if reserved.machine == machine
            && let Some(port) = claims_reserved(spec, reserved)
        {
            return Some(format!(
                "Machine port {port} on {machine} is reserved for roddare itself"
            ));
        }
        let claims_ports_here = |other: &Service| {
            other.machine.as_deref() == Some(machine)
                || only_machine(&other.spec, &self.volumes) == Some(machine)
        };
        spec.ports.iter().find_map(|port| {
            let (holder, _) = self.services.iter().find(|(name, other)| {
                **name != spec.name
                    && claims_ports_here(other)
                    && other
                        .spec
                        .ports
                        .iter()
                        .any(|p| p.port == port.port && p.protocol == port.protocol)
            })?;
            Some(format!(
                "Machine port {port} on {machine} is already a Machine port of '{holder}'"
            ))
        })
    }
}

/// The Machine port of `spec` that is the reserved one, if any. On which Machine
/// is for the caller to compare.
fn claims_reserved<'a>(spec: &'a ServiceSpec, reserved: &ReservedPort) -> Option<&'a MachinePort> {
    spec.ports
        .iter()
        .find(|p| p.port == reserved.port && p.protocol == reserved.protocol)
}
