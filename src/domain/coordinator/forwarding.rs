//! A Service's forwarding plan: its own Machine ports carrying traffic straight
//! to another Service. The Service asks for it while running; the cluster keeps
//! it with the Desired state so a restarted Coordinator and a restarted Keeper
//! both still know it. It is not part of any declaration file.

use super::{DesiredState, Refusal};
use crate::domain::{Forwarding, PortProtocol};
use std::collections::{BTreeMap, BTreeSet};

impl DesiredState {
    /// Replace the forwarding plan of `service`. Every entry must name one of
    /// the Service's own Machine ports and a Service that exists.
    pub fn set_forwarding(
        &mut self,
        service: &str,
        forwards: Vec<Forwarding>,
    ) -> Result<(), Refusal> {
        let Some(current) = self.services.get(service) else {
            return Err(Refusal::not_found("service", service));
        };
        let spec = current.spec();
        let mut seen: BTreeSet<(PortProtocol, u16)> = BTreeSet::new();
        for forward in &forwards {
            if forward.port == 0 || forward.to_port == 0 {
                return Err(Refusal::Invalid(
                    "a forwarding needs port and to_port between 1 and 65535".to_string(),
                ));
            }
            if !spec
                .ports
                .iter()
                .any(|port| port.port == forward.port && port.protocol == forward.protocol)
            {
                return Err(Refusal::Invalid(format!(
                    "service '{service}' has no Machine port {}/{}",
                    forward.port,
                    forward.protocol.as_str()
                )));
            }
            if !seen.insert((forward.protocol, forward.port)) {
                return Err(Refusal::Invalid(format!(
                    "Machine port {}/{} is forwarded twice",
                    forward.port,
                    forward.protocol.as_str()
                )));
            }
            if !self.services.contains_key(&forward.to_service) {
                return Err(Refusal::Invalid(format!(
                    "no Service named '{}'",
                    forward.to_service
                )));
            }
        }
        if forwards.is_empty() {
            self.forwardings.remove(service);
        } else {
            self.forwardings.insert(service.to_string(), forwards);
        }
        Ok(())
    }

    /// Withdraw a Service's forwarding plan.
    pub fn clear_forwarding(&mut self, service: &str) -> Result<(), Refusal> {
        if !self.services.contains_key(service) {
            return Err(Refusal::not_found("service", service));
        }
        self.forwardings.remove(service);
        Ok(())
    }

    /// The forwarding plans of the Services assigned to one Machine, in name
    /// order: what its Keeper needs to know.
    pub fn forwardings_assigned_to(&self, machine: &str) -> BTreeMap<String, Vec<Forwarding>> {
        self.services
            .values()
            .filter(|service| service.is_assigned_to(machine))
            .filter_map(|service| {
                self.forwardings
                    .get(service.name())
                    .map(|forwards| (service.name().to_string(), forwards.clone()))
            })
            .collect()
    }

    /// Drop entries of `service`'s plan that no longer fit its declaration,
    /// after the declaration changed. A target that has gone stays in the plan:
    /// its port simply falls back to the Service's own Instance until a Service
    /// of that name is running again.
    pub(super) fn prune_forwardings_of(&mut self, service: &str) {
        let Some(spec) = self.services.get(service).map(|s| s.spec().clone()) else {
            return;
        };
        let Some(forwards) = self.forwardings.get_mut(service) else {
            return;
        };
        forwards.retain(|forward| {
            spec.ports
                .iter()
                .any(|port| port.port == forward.port && port.protocol == forward.protocol)
        });
        if forwards.is_empty() {
            self.forwardings.remove(service);
        }
    }
}
