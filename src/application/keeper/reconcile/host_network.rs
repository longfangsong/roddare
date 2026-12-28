//! The Machine's own networking, as the Keeper keeps it in line with what the
//! Coordinator reports: the bridge on this Machine's subnet, a route to every
//! peer's subnet, NAT that leaves cluster traffic alone (ADR 0006), and the
//! Machine ports forwarded to Instances (PRD 0002).
//!
//! Mechanism lives in [`crate::infra::network`]; this is the orchestration:
//! when to touch the host, and with what.

use crate::application::keeper::{Assignment, Keeper, MachineNetwork, PortForwarding};
use crate::domain::Forwarding;
use crate::infra::network;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;

/// Match each forwarding entry to its Service's declared Machine port and the
/// target's current cluster DNS addresses. A target that is not running has no
/// entry, so that port stays with the Service's own Instance.
fn resolve_forwards(
    forwards: &[Forwarding],
    ports: &[crate::domain::MachinePort],
    dns: &BTreeMap<String, crate::infra::dns::Entry>,
) -> Vec<network::ForwardTarget> {
    forwards
        .iter()
        .filter(|forward| {
            ports
                .iter()
                .any(|port| port.port == forward.port && port.protocol == forward.protocol)
        })
        .filter_map(|forward| {
            let target = dns.get(&forward.to_service.to_ascii_lowercase())?;
            Some(network::ForwardTarget {
                port: forward.port,
                protocol: forward.protocol,
                to_port: forward.to_port,
                ipv4: target.ipv4.to_string(),
                ipv6: target.ipv6.map(|ipv6| ipv6.to_string()),
            })
        })
        .collect()
}

impl Keeper {
    /// Bring the host's networking in line with what the Coordinator reports:
    /// this Machine's bridge on its assigned subnet, a route to every peer's
    /// subnet, and NAT that leaves cluster traffic alone (ADR 0006).
    ///
    /// Runs before reconciliation so an Instance is never created onto a bridge
    /// that does not exist yet or a route that is missing. Does nothing without
    /// a subnet index — the Coordinator, not the Machine, decides which slice of
    /// the subnet space is ours. The host is only touched when the network differs
    /// from what was last applied, or when something else emptied the rules.
    ///
    /// Each concern is applied independently: a peer route that cannot be
    /// installed must not leave the Machine without NAT or DNS reachability.
    pub(super) fn apply_network(&mut self, assignment: &Assignment) {
        self.forget_lost_rules();
        let Some(network) = &assignment.network else {
            return;
        };
        if self.applied.network.as_ref() == Some(network) {
            return;
        }
        match self.set_up_network(network) {
            Ok(()) => self.applied.network = Some(network.clone()),
            Err(e) => eprintln!("roddare: network error on {}: {e:#}", self.machine),
        }
    }

    fn set_up_network(&self, network: &MachineNetwork) -> Result<()> {
        let local_subnets = self.local_subnets(network);

        let mut errors: Vec<String> = Vec::new();
        if let Err(e) = network::ensure_bridge_with_local_subnets(
            network.subnet_index,
            &local_subnets,
            self.ipv6,
        )
        .with_context(|| format!("bringing up bridge on subnet {}", network.subnet_index))
        {
            errors.push(format!("{e:#}"));
        }
        let nat = if local_subnets.is_empty() {
            network::ensure_nat(network.subnet_index, &network.peers, self.ipv6)
        } else {
            network::ensure_nat_with_local_subnets(
                network.subnet_index,
                &local_subnets,
                &network.peers,
                self.ipv6,
            )
        };
        if let Err(e) =
            nat.with_context(|| format!("configuring NAT for subnet {}", network.subnet_index))
        {
            errors.push(format!("{e:#}"));
        }
        let dns = if local_subnets.is_empty() {
            network::ensure_dns_reachable(network.subnet_index, self.ipv6)
        } else {
            network::ensure_dns_reachable_with_local_subnets(
                network.subnet_index,
                &local_subnets,
                self.ipv6,
            )
        };
        if let Err(e) = dns.with_context(|| {
            format!(
                "allowing Instances to reach the DNS responder on subnet {}",
                network.subnet_index
            )
        }) {
            errors.push(format!("{e:#}"));
        }
        for peer in &network.peers {
            if Some(peer.lan_ipv4) == self.lan_ipv4 {
                continue;
            }
            if let Err(e) = network::ensure_route(peer, self.ipv6).with_context(|| {
                format!(
                    "routing {} via {}",
                    network::subnet_cidr_ipv4(peer.subnet_index),
                    peer.lan_ipv4
                )
            }) {
                errors.push(format!("{e:#}"));
            }
        }
        if !errors.is_empty() {
            bail!("{}", errors.join("; "));
        }

        eprintln!(
            "roddare: {} networking applied (subnet {}, {} peer(s))",
            self.machine,
            network.subnet_index,
            network.peers.len()
        );
        Ok(())
    }

    /// The subnets of other Keepers on this host, which report the same LAN
    /// address. Their subnets share this host's bridge and nft table, so each
    /// keeps the other's gateway and firewall rules rather than fighting over
    /// them; no peer route is needed because both subnets are directly attached.
    fn local_subnets(&self, network: &MachineNetwork) -> Vec<u8> {
        network
            .peers
            .iter()
            .filter(|peer| Some(peer.lan_ipv4) == self.lan_ipv4)
            .map(|peer| peer.subnet_index)
            .collect()
    }

    /// Bring the Machine's Machine-port forwarding in line with the assignment.
    ///
    /// Only a Service that declares Machine ports *and* has an address (its
    /// Instance's network exists) is forwarded: while an image is pulling, or
    /// after its Instance is removed, nothing answers on the Machine — which is
    /// what makes a closed port read as connection refused rather than as a
    /// black hole (PRD 0002).
    pub(super) fn apply_machine_ports(&mut self, assignment: &Assignment) -> Result<()> {
        let gateways = assignment
            .network
            .as_ref()
            .map_or_else(Vec::new, |network| {
                let mut gateways = self.local_subnets(network);
                gateways.push(network.subnet_index);
                gateways
            });
        let dns = self.dns_entries.read().unwrap();
        let services: BTreeMap<String, network::PortForward> = assignment
            .services
            .iter()
            .filter(|spec| !spec.ports.is_empty())
            .filter_map(|spec| {
                let allocation = network::instance_addresses(&spec.name, &self.state_dir)?;
                let forwards = assignment
                    .forwardings
                    .get(&spec.name)
                    .map(|forwards| resolve_forwards(forwards, &spec.ports, &dns))
                    .unwrap_or_default();
                Some((
                    spec.name.clone(),
                    network::PortForward {
                        instance_ipv4: allocation.ipv4,
                        instance_ipv6: allocation.ipv6,
                        ports: spec.ports.clone(),
                        forwards,
                    },
                ))
            })
            .collect();
        drop(dns);
        let desired = PortForwarding { services, gateways };
        if self.applied.ports.as_ref() == Some(&desired) {
            return Ok(());
        }
        // The whole set is written in one transaction: a port that is gone is
        // closed in the same commit that opens the new one.
        network::apply_machine_ports(&desired.services, &desired.gateways)
            .with_context(|| format!("forwarding the Machine ports on {}", self.machine))?;
        let count: usize = desired
            .services
            .values()
            .map(|forward| forward.ports.len())
            .sum();
        if count > 0 {
            eprintln!(
                "roddare: {} Machine port(s) forwarded on {}",
                count, self.machine
            );
        }
        self.applied.ports = Some(desired);
        Ok(())
    }

    /// Forget what was applied if its rules are gone from the kernel: an operator's
    /// `nft flush ruleset`, or a firewall service that starts with one, takes
    /// roddare's table with it (ADR 0012).
    fn forget_lost_rules(&mut self) {
        let applied = &mut self.applied;
        let forwards_ports = applied
            .ports
            .as_ref()
            .is_some_and(|p| !p.services.is_empty());
        if applied.network.is_none() && !forwards_ports {
            return;
        }
        let present = match network::rules_present() {
            Ok(present) => present,
            Err(e) => {
                eprintln!("roddare: cannot check the firewall rules: {e:#}");
                return;
            }
        };
        if applied.network.is_some() && !present.network {
            eprintln!("roddare: the NAT and DNS firewall rules are gone; restoring them");
            applied.network = None;
        }
        if forwards_ports && !present.machine_ports {
            eprintln!("roddare: the Machine port firewall rules are gone; restoring them");
            applied.ports = None;
        }
    }
}
