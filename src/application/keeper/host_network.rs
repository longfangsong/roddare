//! The Machine's own networking, as the Keeper keeps it in line with what the
//! Coordinator reports: the bridge on this Machine's subnet, a route to every
//! peer's subnet, NAT that leaves cluster traffic alone (ADR 0006), and the
//! Machine ports forwarded to Instances (PRD 0002).
//!
//! Mechanism lives in [`crate::infra::network`]; this is the orchestration:
//! when to touch the host, and with what.

use super::reconcile::Keeper;
use super::{MachineNetwork, SharedKeeperState};
use crate::infra::network;
use anyhow::{Context, Result, bail};

impl Keeper {
    /// Bring the host's networking in line with what the Coordinator reports:
    /// this Machine's bridge on its assigned subnet, a route to every peer's
    /// subnet, and NAT that leaves cluster traffic alone (ADR 0006).
    ///
    /// Runs before reconciliation so an Instance is never created onto a bridge
    /// that does not exist yet or a route that is missing. Does nothing until the
    /// first heartbeat has supplied a subnet index — the Coordinator, not the
    /// Machine, decides which slice of the subnet space is ours.
    ///
    /// Each concern is applied independently: a peer route that cannot be
    /// installed must not leave the Machine without NAT or DNS reachability.
    pub(super) async fn apply_network(
        &self,
        shared: &SharedKeeperState,
        applied: &mut Option<MachineNetwork>,
    ) -> Result<()> {
        let current = shared.lock().await.network.clone();
        let Some(network) = current else {
            return Ok(());
        };
        if applied.as_ref() == Some(&network) {
            return Ok(());
        }

        let local_subnets = self.local_subnets(&network);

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
            if Some(&peer.lan_ipv4) == self.lan_ipv4.as_ref() {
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
        *applied = Some(network);
        Ok(())
    }

    /// The subnets of other Keepers on this host, which report the same LAN
    /// address. Their subnets share this host's bridge and nft table, so each
    /// keeps the other's gateway and firewall rules rather than fighting over
    /// them; no peer route is needed because both subnets are directly attached.
    pub(super) fn local_subnets(&self, network: &MachineNetwork) -> Vec<u8> {
        network
            .peers
            .iter()
            .filter(|peer| Some(&peer.lan_ipv4) == self.lan_ipv4.as_ref())
            .map(|peer| peer.subnet_index)
            .collect()
    }

    /// This Machine's subnet index, as the Coordinator assigned it. `Err` until
    /// the first heartbeat response arrives: the index is not discoverable
    /// locally, so nothing may be wired up before then (ADR 0006).
    pub(super) async fn subnet_index(&self, shared: &SharedKeeperState) -> Result<u8> {
        shared
            .lock()
            .await
            .network
            .as_ref()
            .map(|n| n.subnet_index)
            .context("no subnet index from the Coordinator yet")
    }
}
