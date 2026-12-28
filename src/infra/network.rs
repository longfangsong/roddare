//! Network setup for Container Services: a per-Machine bridge, one veth pair
//! and network namespace per Instance, plus the forwarding/NAT rules that let
//! Instances reach the outside world (ADR 0005).
//!
//! This is *mechanism*: it answers "how do I wire an Instance into the
//! Machine's network", never "which Services should run where" — those
//! decisions live in `domain/`. The single caller today is
//! [`crate::application::keeper`].
//!
//! Implementation note: we shell out to `ip` and `nft` instead of pulling
//! in a netlink crate. This is what CNI plugins do under the hood, it keeps
//! the dependency surface small, and every operation is observable with
//! standard tools when something goes wrong on an operator's Machine.
//!
//! Every firewall rule lives in one table, `inet roddare`, with one chain per
//! concern (ADR 0012). Each chain is rewritten as a whole in a single `nft`
//! transaction, so the host never sees a half-applied set and roddare never
//! touches a rule it does not own.

use crate::domain::{MachinePort, PortBind, PortProtocol, RoutingPeer};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Name of the per-Machine bridge every Instance attaches to.
pub const BRIDGE_NAME: &str = "roddare0";

/// The nftables table roddare owns. Nothing outside it is ever modified, so the
/// host's own firewall and `nft list table inet roddare` tells an operator
/// exactly what roddare did.
const NFT_TABLE: &str = "roddare";

/// The chains roddare owns: name, and the `nft` declaration that creates it as a
/// base chain. Priorities are numbers because the names for them (`dstnat`,
/// `srcnat`, `filter`) need a newer nft than the oldest distro we might run on:
/// -100 is `dstnat`, 0 is `filter`, 100 is `srcnat`.
const CHAIN_POSTROUTING: (&str, &str) = (
    "postrouting",
    "type nat hook postrouting priority 100; policy accept;",
);
const CHAIN_PREROUTING: (&str, &str) = (
    "prerouting",
    "type nat hook prerouting priority -100; policy accept;",
);
const CHAIN_OUTPUT: (&str, &str) = (
    "output",
    "type nat hook output priority -100; policy accept;",
);
/// Before connection tracking and NAT (-300 is `raw`): it judges packets as they arrive.
const CHAIN_LOOPBACK: (&str, &str) = (
    "loopback",
    "type filter hook prerouting priority -300; policy accept;",
);
const CHAIN_INPUT: (&str, &str) = ("input", "type filter hook input priority 0; policy accept;");
/// Source NAT for Machine ports a Service forwards straight to another Service.
/// Before `postrouting`, whose masquerade rules leave marked packets alone.
const CHAIN_FORWARDING: (&str, &str) = (
    "forwarding",
    "type nat hook postrouting priority 90; policy accept;",
);

/// Marks the packets of a Service's forwarded Machine ports. The high bits say
/// they are roddare's, so the postrouting masquerade leaves them to the
/// forwarding chain; the low bits pick the Service's own source address.
pub const FORWARD_MARK_BASE: u32 = 0x5244_0000;
const FORWARD_MARK_MASK: u32 = 0xffff_0000;

/// The ports roddare itself answers on at a bridge gateway: the DNS responder and
/// the Coordinator's internal listener (ADR 0008).
const GATEWAY_PORTS: [u16; 2] = [super::dns::PORT, roddare_sdk::COORDINATOR_PORT];

/// The cluster-wide subnet space: Machine `index` owns `10.<index>.0/24`
/// (ADR 0006). Index 0 is unused so no subnet reads as a network address.
pub const SUBNET_IPV4_BASE: &str = "10";

/// The cluster-wide IPv6 subnet space: Machine `index` owns
/// `fe00:<index>::/64` (ADR 0013), mirroring the IPv4 per-Machine /24.
pub const SUBNET_IPV6_BASE: &str = "fe00";

/// Whether `addr` is in Machine `index`'s own /24 or /64. Compared with the
/// gateway the Machine really gets: the index is written into the IPv6 prefix as
/// its decimal digits, so Machine 10 owns `fe00:10::/64`, whose hextet is 0x10.
pub fn subnet_contains(index: u8, addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(addr) => gateway_ipv4_for(index)
            .parse::<Ipv4Addr>()
            .is_ok_and(|gateway| gateway.octets()[..3] == addr.octets()[..3]),
        IpAddr::V6(addr) => gateway_ipv6_for(index)
            .parse::<Ipv6Addr>()
            .is_ok_and(|gateway| gateway.segments()[..4] == addr.segments()[..4]),
    }
}

/// The bridge subnet prefix for one Machine, without the prefix length:
/// index 1 → `10.1.0`, index 2 → `10.2.0`.
pub fn subnet_prefix_ipv4(index: u8) -> String {
    format!("{SUBNET_IPV4_BASE}.{index}.0")
}

/// The bridge's own IPv4 address on a Machine's subnet; Instances default-route here.
pub fn gateway_ipv4_for(index: u8) -> String {
    format!("{}.1", subnet_prefix_ipv4(index))
}

/// The full IPv4 CIDR of one Machine's subnet, for routes and NAT rules: the
/// network address (`10.7.0.0`), not the prefix with the host octet dropped.
pub fn subnet_cidr_ipv4(index: u8) -> String {
    format!("{}.0/24", subnet_prefix_ipv4(index))
}

/// The bridge's own IPv6 address on a Machine's subnet.
pub fn gateway_ipv6_for(index: u8) -> String {
    format!("{SUBNET_IPV6_BASE}:{index}::1")
}

/// The full IPv6 CIDR of one Machine's subnet, for routes and NAT rules.
pub fn subnet_cidr_ipv6(index: u8) -> String {
    format!("{SUBNET_IPV6_BASE}:{index}::/64")
}

/// An Instance's IPv6 address on this Machine's subnet, using the same host
/// number as its IPv4 address so the two allocations cannot drift apart.
pub fn instance_ipv6_for(index: u8, host: &str) -> String {
    format!("{SUBNET_IPV6_BASE}:{index}::{host}")
}

/// Whether a Service has an address that is not on Machine `index`'s subnet.
pub fn instance_is_off_subnet(service: &str, state_dir: &Path, index: u8) -> bool {
    instance_addresses(service, state_dir).is_some_and(|a| !is_on_subnet(&a.ipv4, index))
}

fn is_on_subnet(ipv4: &str, index: u8) -> bool {
    ipv4.parse().is_ok_and(|addr| subnet_contains(index, addr))
}

/// Where IP allocations are persisted, so a Keeper restart reuses addresses
/// instead of handing the same IP to two Instances (or leaking them).
const ALLOCATIONS_FILE: &str = "network-allocations.json";

/// The network state of one Instance: its addresses on the bridge and the
/// namespace its process will run in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstanceNetwork {
    /// IPv4 address assigned to this Instance, e.g. `10.1.0.3`.
    pub ipv4: String,
    /// IPv6 address assigned to this Instance, absent on an IPv4-only Machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<String>,
    /// Name of the network namespace holding the Instance's side of the veth.
    pub netns: String,
}

/// One Service's persisted bridge allocation, both families (ADR 0013).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstanceAllocation {
    pub ipv4: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<String>,
}

/// The addresses allocated to one Service, if its network is wired up. Read from
/// the same allocation file [`setup_instance`] writes, so callers report the
/// addresses that are actually in use rather than a remembered copy.
pub fn instance_addresses(service: &str, state_dir: &Path) -> Option<InstanceAllocation> {
    load_allocations(state_dir).ok()?.remove(service)
}

/// The IPv4 bridge address allocated to one Service, if wired up.
#[allow(dead_code)]
pub fn instance_ipv4(service: &str, state_dir: &Path) -> Option<String> {
    instance_addresses(service, state_dir).map(|a| a.ipv4)
}

/// The IPv6 bridge address allocated to one Service, if it has one.
#[allow(dead_code)]
pub fn instance_ipv6(service: &str, state_dir: &Path) -> Option<String> {
    instance_addresses(service, state_dir).and_then(|a| a.ipv6)
}

/// Bring the Machine's bridge up on its assigned subnet (idempotent), and make
/// sure Instance traffic is forwarded. Safe to call on every Keeper start.
///
/// Firewall rules are *not* configured here: whether outbound traffic is
/// masqueraded depends on which peers exist, so [`ensure_nat`] owns that and the
/// Keeper calls both.
pub fn ensure_bridge(subnet_index: u8, ipv6: bool) -> Result<()> {
    ensure_bridge_with_local_subnets(subnet_index, &[], ipv6)
}

/// Like [`ensure_bridge`], but also keeps the bridge gateways of other local
/// subnets. Two Keepers on one host share the host's network namespace and
/// bridge, so each must keep the other's gateway rather than flushing it away.
pub fn ensure_bridge_with_local_subnets(
    subnet_index: u8,
    local_subnets: &[u8],
    ipv6: bool,
) -> Result<()> {
    // An upgraded Machine may still carry the rules v0.0.3 wrote with iptables.
    // They are frozen at upgrade time, so a Machine port that moves would keep
    // being DNATed to the old Instance. Clean them up once on startup.
    remove_legacy_iptables_rules();
    let indices = local_indices(subnet_index, local_subnets);
    // The IPv6 gateways skip duplicate address detection (`nodad`): until it is
    // over, neither the DNS responder nor the Coordinator can bind them.
    if !device_exists(BRIDGE_NAME)? {
        run_ip(&["link", "add", BRIDGE_NAME, "type", "bridge"])?;
        for &index in &indices {
            run_ip(&[
                "addr",
                "add",
                &format!("{}/24", gateway_ipv4_for(index)),
                "dev",
                BRIDGE_NAME,
            ])?;
            if ipv6 {
                run_ip(&[
                    "-6",
                    "addr",
                    "add",
                    &format!("{}/64", gateway_ipv6_for(index)),
                    "dev",
                    BRIDGE_NAME,
                    "nodad",
                ])?;
            }
        }
    } else {
        let gateway_ipv4 = gateway_ipv4_for(subnet_index);
        if !bridge_has_address(BRIDGE_NAME, &gateway_ipv4)? {
            // The bridge exists but on another subnet: this happens when a Machine
            // is re-indexed after its state was rebuilt. Flush rather than fail —
            // Instance addresses are re-derived from the allocation file anyway.
            // Keep the address if it belongs to another local subnet on this host.
            let keep_v4 = local_subnets.iter().any(|&index| {
                bridge_has_address(BRIDGE_NAME, &gateway_ipv4_for(index)).unwrap_or(false)
            });
            if !keep_v4 {
                // Only IPv4. The bridge's IPv6 link-local address is what the kernel
                // looks for an Instance from when a packet comes from another Machine.
                let _ = Command::new("ip")
                    .args(["-4", "addr", "flush", "dev", BRIDGE_NAME])
                    .status();
            }
            run_ip(&[
                "addr",
                "add",
                &format!("{gateway_ipv4}/24"),
                "dev",
                BRIDGE_NAME,
            ])?;
        }
        for &index in local_subnets {
            let gateway = gateway_ipv4_for(index);
            if !bridge_has_address(BRIDGE_NAME, &gateway)? {
                run_ip(&["addr", "add", &format!("{gateway}/24"), "dev", BRIDGE_NAME])?;
            }
        }
        if ipv6 {
            let gateway_ipv6 = gateway_ipv6_for(subnet_index);
            if !bridge_has_address(BRIDGE_NAME, &gateway_ipv6)? {
                let keep_v6 = local_subnets.iter().any(|&index| {
                    bridge_has_address(BRIDGE_NAME, &gateway_ipv6_for(index)).unwrap_or(false)
                });
                if !keep_v6 {
                    let _ = Command::new("ip")
                        .args(["-6", "addr", "flush", "dev", BRIDGE_NAME, "scope", "global"])
                        .status();
                }
                run_ip(&[
                    "-6",
                    "addr",
                    "add",
                    &format!("{gateway_ipv6}/64"),
                    "dev",
                    BRIDGE_NAME,
                    "nodad",
                ])?;
            }
            for &index in local_subnets {
                let gateway = gateway_ipv6_for(index);
                if !bridge_has_address(BRIDGE_NAME, &gateway)? {
                    run_ip(&[
                        "-6",
                        "addr",
                        "add",
                        &format!("{gateway}/64"),
                        "dev",
                        BRIDGE_NAME,
                        "nodad",
                    ])?;
                }
            }
        } else {
            // A degraded IPv4-only Machine must not keep a stale IPv6 gateway
            // address from an earlier run on the same bridge.
            let _ = Command::new("ip")
                .args(["-6", "addr", "flush", "dev", BRIDGE_NAME, "scope", "global"])
                .status();
        }
    }
    // Left alone, a bridge takes the lowest MAC address among its ports, so an
    // Instance that starts or stops can change it. The others would keep sending
    // to the old address until their ARP entry expires, cut off from DNS and
    // everything beyond the bridge. Setting an address, even the current one, pins it.
    let mac_path = format!("/sys/class/net/{BRIDGE_NAME}/address");
    let mac = std::fs::read_to_string(&mac_path).with_context(|| format!("reading {mac_path}"))?;
    run_ip(&["link", "set", BRIDGE_NAME, "address", mac.trim()])?;
    run_ip(&["link", "set", BRIDGE_NAME, "up"])?;
    for &index in &indices {
        ensure_bridge_route(index, ipv6)?;
    }

    // Forwarding and rp_filter are host-global settings; writing them repeatedly
    // is harmless and self-heals after an operator resets a sysctl.
    std::fs::write("/proc/sys/net/ipv4/ip_forward", "1")
        .context("enabling IPv4 forwarding (is this process root?)")?;
    // Loose reverse-path filtering: traffic between Machines arrives on an
    // interface whose route back to the sender is not the one the kernel would
    // have picked, so strict mode drops the return packets (ADR 0006).
    std::fs::write("/proc/sys/net/ipv4/conf/all/rp_filter", "2")
        .context("setting rp_filter to loose mode")?;
    // Lets a packet whose destination is the Machine's own loopback (the reply
    // to a Machine port bound to 127.0.0.1) arrive on the bridge instead of
    // being dropped as a martian. Best-effort: the bridge may not be up yet on
    // an unusual host, and nothing else here depends on it.
    let _ = std::fs::write(
        format!("/proc/sys/net/ipv4/conf/{BRIDGE_NAME}/route_localnet"),
        "1",
    );
    if ipv6 {
        std::fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1")
            .context("enabling IPv6 forwarding (is this process root?)")?;
        // Linux stops accepting Router Advertisements once forwarding is on
        // unless accept_ra=2; without it an operator's SLAAC global address
        // would expire and the Machine would lose its LAN IPv6 address.
        let _ = std::fs::write("/proc/sys/net/ipv6/conf/all/accept_ra", "2");
    }
    Ok(())
}

/// Make a subnet lead to this host's own bridge, which has its gateway by now.
///
/// The kernel adds that route together with the address, and only then: if the
/// route was lost since, to a peer that had the subnet for a while for example,
/// the address alone does not bring it back.
fn ensure_bridge_route(index: u8, ipv6: bool) -> Result<()> {
    // An older route through another Machine would keep winning over the bridge's.
    // IPv6 needs none of this, because there the bridge's has the better metric.
    // Routes through a next hop have global scope, the bridge's own has link.
    let _ = Command::new("ip")
        .args(["route", "flush", "exact", &subnet_cidr_ipv4(index)])
        .args(["scope", "global"])
        .output();
    // The same routes as the kernel's, so nothing changes where they exist.
    let link = ["dev", BRIDGE_NAME, "proto", "kernel"];
    let (dest, gateway) = (subnet_cidr_ipv4(index), gateway_ipv4_for(index));
    let route = ["route", "replace", &dest, "scope", "link", "src", &gateway];
    run_ip(&[&route[..], &link].concat())?;
    if ipv6 {
        let dest = subnet_cidr_ipv6(index);
        let route = ["-6", "route", "replace", &dest, "metric", "256"];
        run_ip(&[&route[..], &link].concat())?;
    }
    Ok(())
}

/// Make outbound Instance traffic reach networks outside the cluster, and leave
/// traffic destined for other Machines' subnets unrouted-by-NAT so it goes over
/// the static routes [`ensure_route`] installs.
///
/// Also masquerades traffic the Machine itself sends to an Instance with a
/// loopback source — the packet leaves with `127.0.0.1` as its source, which an
/// Instance would drop as a martian arriving on its `eth0`; masquerading it to
/// the bridge gateway_ipv4 is what Docker does for `-p 127.0.0.1:…`. Harmless when
/// no Machine port exists.
///
/// Also keeps Instances from the Machine's own loopback, see [`loopback_rules`].
///
/// The whole chain is replaced in one transaction, so repeated calls (every
/// heartbeat, in practice) neither duplicate nor reorder anything, and the
/// exclusion is written into the masquerade rule itself rather than as a
/// separate rule that has to sit above it.
pub fn ensure_nat(subnet_index: u8, peers: &[RoutingPeer], ipv6: bool) -> Result<()> {
    ensure_nat_with_local_subnets(subnet_index, &[], peers, ipv6)
}

/// Like [`ensure_nat`], but also masquerades the subnets of other local
/// Machines sharing this host's network namespace.
pub fn ensure_nat_with_local_subnets(
    subnet_index: u8,
    local_subnets: &[u8],
    peers: &[RoutingPeer],
    ipv6: bool,
) -> Result<()> {
    replace_chains(&[
        (
            CHAIN_POSTROUTING,
            nat_rules_with_local_subnets(subnet_index, local_subnets, peers, ipv6),
        ),
        (CHAIN_LOOPBACK, loopback_rules()),
    ])
}

/// The rule that drops what an Instance sends to the Machine's `127.0.0.0/8`.
///
/// `route_localnet` on the bridge, which Machine ports on loopback need, would let
/// it in, to programs that listen there to be out of reach. No reply is lost: one
/// from an Instance arrives addressed to the bridge gateway. IPv6 needs no rule,
/// the kernel drops `::1` from any other interface.
fn loopback_rules() -> Vec<String> {
    vec![format!(
        "iifname \"{BRIDGE_NAME}\" ip daddr 127.0.0.0/8 drop"
    )]
}

/// The `postrouting` rules for one Machine: loopback-source masquerade plus the
/// Instance subnet's outbound masquerade with peer subnets excluded. IPv6 gets
/// the symmetric NAT66 rules when the Machine is dual-stack.
fn nat_rules_with_local_subnets(
    subnet_index: u8,
    local_subnets: &[u8],
    peers: &[RoutingPeer],
    ipv6: bool,
) -> Vec<String> {
    let locals = local_indices(subnet_index, local_subnets);
    // Every cluster subnet is excluded from every local subnet's masquerade:
    // traffic between Machines stays cluster-unique and goes over the LAN/bridge
    // as-is. For the normal single-Machine-per-host case this is just the peers.
    let mut all_subnets: Vec<u8> = peers.iter().map(|peer| peer.subnet_index).collect();
    for &index in &locals {
        if !all_subnets.contains(&index) {
            all_subnets.push(index);
        }
    }

    let untouched = format!("meta mark & {FORWARD_MARK_MASK:#x} != {FORWARD_MARK_BASE:#x} ");
    let mut rules = vec![format!(
        "{untouched}ip saddr 127.0.0.0/8 ip daddr != 127.0.0.0/8 masquerade"
    )];
    for &index in &locals {
        let cidrs: Vec<String> = all_subnets
            .iter()
            .filter(|&&other| other != index)
            .map(|&other| subnet_cidr_ipv4(other))
            .collect();
        let not_peer = if cidrs.is_empty() {
            String::new()
        } else {
            format!("ip daddr != {{ {} }} ", cidrs.join(", "))
        };
        rules.push(format!(
            "{untouched}ip saddr {} {not_peer}masquerade",
            subnet_cidr_ipv4(index)
        ));
    }

    if ipv6 {
        rules.push(format!(
            "{untouched}ip6 saddr ::1 ip6 daddr != ::1 masquerade"
        ));
        for &index in &locals {
            let cidrs: Vec<String> = all_subnets
                .iter()
                .filter(|&&other| other != index)
                .map(|&other| subnet_cidr_ipv6(other))
                .collect();
            let not_peer = if cidrs.is_empty() {
                String::new()
            } else {
                format!("ip6 daddr != {{ {} }} ", cidrs.join(", "))
            };
            rules.push(format!(
                "{untouched}ip6 saddr {} {not_peer}masquerade",
                subnet_cidr_ipv6(index)
            ));
        }
    }
    rules
}

/// The distinct subnet indices made of this Machine's own index and any other
/// local subnets (Keepers sharing this host).
fn local_indices(subnet_index: u8, local_subnets: &[u8]) -> Vec<u8> {
    let mut indices = vec![subnet_index];
    for &index in local_subnets {
        if !indices.contains(&index) {
            indices.push(index);
        }
    }
    indices
}

/// Route one peer Machine's subnet through its LAN address, replacing any stale
/// route (a peer whose LAN IP changed via DHCP keeps working once this runs).
/// Idempotent, and there is no moment without a route.
pub fn ensure_route(peer: &crate::domain::RoutingPeer, ipv6: bool) -> Result<()> {
    let dest = subnet_cidr_ipv4(peer.subnet_index);
    let lan_ipv4 = peer.lan_ipv4.to_string();
    run_ip(&["route", "replace", &dest, "via", &lan_ipv4])?;
    if ipv6 {
        let dest_ipv6 = subnet_cidr_ipv6(peer.subnet_index);
        if let Some(lan_ipv6) = &peer.lan_ipv6 {
            run_ip(&[
                "-6",
                "route",
                "replace",
                &dest_ipv6,
                "via",
                &lan_ipv6.to_string(),
            ])?;
        } else {
            // The peer degraded to IPv4-only: drop any stale IPv6 route.
            let _ = Command::new("ip")
                .args(["-6", "route", "del", &dest_ipv6])
                .status();
        }
    }
    Ok(())
}

/// Let Instances query the in-Machine DNS responder, which listens on the bridge
/// gateway_ipv4's port 53: a container's query arrives on the host's INPUT hook, so a
/// host firewall with a DROP policy would otherwise swallow it.
///
/// A host firewall of its own (a DROP policy in another table) still wins: an
/// `accept` verdict only ends roddare's chain, not the whole hook. What this
/// guarantees is that roddare never drops the query itself.
pub fn ensure_dns_reachable(subnet_index: u8, ipv6: bool) -> Result<()> {
    replace_chains(&[(CHAIN_INPUT, dns_reachability_rules(subnet_index, ipv6))])
}

/// Like [`ensure_dns_reachable`], but also allows the subnets of other local
/// Machines sharing this host's network namespace.
pub fn ensure_dns_reachable_with_local_subnets(
    subnet_index: u8,
    local_subnets: &[u8],
    ipv6: bool,
) -> Result<()> {
    replace_chains(&[(
        CHAIN_INPUT,
        dns_reachability_rules_with_local_subnets(subnet_index, local_subnets, ipv6),
    )])
}

/// The `input` rules allowing Instances to query the DNS responder on their
/// bridge gateways.
fn dns_reachability_rules(subnet_index: u8, ipv6: bool) -> Vec<String> {
    dns_reachability_rules_with_local_subnets(subnet_index, &[], ipv6)
}

fn dns_reachability_rules_with_local_subnets(
    subnet_index: u8,
    local_subnets: &[u8],
    ipv6: bool,
) -> Vec<String> {
    let locals = local_indices(subnet_index, local_subnets);
    let mut rules = Vec::new();
    for &index in &locals {
        let cidr_ipv4 = subnet_cidr_ipv4(index);
        rules.push(format!("ip saddr {cidr_ipv4} udp dport 53 accept"));
        rules.push(format!("ip saddr {cidr_ipv4} tcp dport 53 accept"));
    }
    if ipv6 {
        for &index in &locals {
            let cidr_ipv6 = subnet_cidr_ipv6(index);
            rules.push(format!("ip6 saddr {cidr_ipv6} udp dport 53 accept"));
            rules.push(format!("ip6 saddr {cidr_ipv6} tcp dport 53 accept"));
        }
    }
    rules
}

/// Where one of a Service's Machine ports is forwarded straight to: another
/// Service's Instance addresses and port. A target that has no address in a
/// family leaves that family to the Service's own Instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardTarget {
    pub port: u16,
    pub protocol: PortProtocol,
    pub to_port: u16,
    pub ipv4: String,
    pub ipv6: Option<String>,
}

/// One Service's Instance addresses, Machine ports and the forwards that
/// bypass its Instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForward {
    pub instance_ipv4: String,
    pub instance_ipv6: Option<String>,
    pub ports: Vec<MachinePort>,
    pub forwards: Vec<ForwardTarget>,
}

/// Forward every Service's Machine ports to its Instance (PRD 0002): DNAT rules
/// in roddare's `nat` chains, so a client outside the cluster reaches the
/// Instance at the Machine's address and the Service's own port.
///
/// A Machine port with a forward in `PortForward::forwards` goes straight to
/// the target Service's Instance instead. Its packets carry a mark, and the
/// `forwarding` chain source-NATs them to the source Service's own Instance
/// address, so the target's reply finds its way back even across Machines and
/// the target sees the same source as through the Service's own proxy.
///
/// `desired` is the whole set: Service name → its addresses, ports and
/// forwards. All chains are replaced in one transaction, so a port that is gone
/// is closed in the same commit that opens the new one.
///
/// A port bound to `Any` answers on every address of the Machine (its LAN
/// addresses and its loopbacks), so it needs a rule on the `output` chain as
/// well as `prerouting` — a connection the Machine itself makes never reaches
/// `prerouting`. A port bound to `Loopback` gets only the `output` rule, which
/// is what keeps the LAN out.
///
/// `gateways` are the subnets whose bridge gateways are on this host; roddare's
/// own ports there stay roddare's (see [`machine_port_rules`]).
pub fn apply_machine_ports(desired: &BTreeMap<String, PortForward>, gateways: &[u8]) -> Result<()> {
    let mut prerouting = Vec::new();
    let mut output = Vec::new();
    let mut forwarding = Vec::new();
    for (index, (service, forward)) in desired.iter().enumerate() {
        let mark = FORWARD_MARK_BASE | (index as u32 + 1);
        let target_for = |port: &MachinePort| {
            forward
                .forwards
                .iter()
                .find(|t| t.port == port.port && t.protocol == port.protocol)
        };
        let mut uses_ipv4 = false;
        let mut uses_ipv6 = false;
        for port in &forward.ports {
            let target = target_for(port);
            if target.is_some() {
                uses_ipv4 = true;
                if port.bind == PortBind::Any
                    && forward.instance_ipv6.is_some()
                    && target.is_some_and(|t| t.ipv6.is_some())
                {
                    uses_ipv6 = true;
                }
            }
            let (lan, local) = machine_port_rules(
                service,
                &forward.instance_ipv4,
                forward.instance_ipv6.as_deref(),
                port,
                gateways,
                target.map(|target| (target, mark)),
            );
            prerouting.extend(lan);
            output.extend(local);
        }
        if uses_ipv4 {
            forwarding.push(format!(
                "meta nfproto ipv4 meta mark {mark:#x} snat to {}",
                forward.instance_ipv4
            ));
        }
        if uses_ipv6 && let Some(ipv6) = &forward.instance_ipv6 {
            forwarding.push(format!(
                "meta nfproto ipv6 meta mark {mark:#x} snat to [{ipv6}]"
            ));
        }
    }
    replace_chains(&[
        (CHAIN_PREROUTING, prerouting),
        (CHAIN_OUTPUT, output),
        (CHAIN_FORWARDING, forwarding),
    ])
}

/// The rules behind one Machine port: those catching clients on the LAN
/// (`prerouting`, absent when the port is loopback-only) and those catching the
/// Machine's own connections (`output`, always present), for every family the
/// Instance has an address in.
///
/// `fib daddr type local` is iptables' `-m addrtype --dst-type LOCAL`: any
/// address of this Machine. The table is `inet`, so each rule names its family
/// (`meta nfproto ipv4/ipv6`) and DNATs to the Instance's matching address.
/// `::1` is not forwarded: the kernel takes no reply for it from the bridge, and has
/// no `route_localnet` for IPv6. A client is refused at once and can try 127.0.0.1,
/// where it would wait for an answer that never comes.
/// The comment names the Service and the port, which is what an operator sees
/// in `nft list table inet roddare`.
///
/// The bridge gateways are addresses of this Machine too, and Instances reach
/// the DNS responder and the Coordinator there. A Machine port with one of those
/// numbers leaves the gateways out, or it would take over the cluster's own DNS
/// and API.
///
/// With an `offload` target the DNAT goes to that target and the packet is
/// marked for the forwarding chain's source NAT; a family the target has no
/// address in stays with the Instance.
fn machine_port_rules(
    service: &str,
    instance_ipv4: &str,
    instance_ipv6: Option<&str>,
    port: &MachinePort,
    gateways: &[u8],
    offload: Option<(&ForwardTarget, u32)>,
) -> (Vec<String>, Vec<String>) {
    let protocol = port.protocol.as_str();
    let number = port.port;
    let tag = format!("roddare-{service}-{protocol}-{number}");
    let to_ipv4 = match offload {
        Some((target, mark)) => format!(
            "meta mark set {mark:#x} dnat to {}:{}",
            target.ipv4, target.to_port
        ),
        None => format!("dnat to {instance_ipv4}:{number}"),
    };
    let to_instance_ipv4 = format!("{to_ipv4} comment \"{tag}\"");
    let to_instance_ipv6 = instance_ipv6.map(|ipv6| {
        let dnat = match offload {
            Some((target, mark)) if target.ipv6.is_some() => format!(
                "meta mark set {mark:#x} dnat to [{}]:{}",
                target.ipv6.as_deref().unwrap_or(ipv6),
                target.to_port
            ),
            _ => format!("dnat to [{ipv6}]:{number}"),
        };
        format!("{dnat} comment \"{tag}\"")
    });

    let mut prerouting = Vec::new();
    let mut output = Vec::new();
    match port.bind {
        PortBind::Any => {
            let not_gateway = |family: &str, gateway_for: fn(u8) -> String| {
                if !GATEWAY_PORTS.contains(&port.port) || gateways.is_empty() {
                    return String::new();
                }
                let addresses: Vec<String> = gateways.iter().map(|&i| gateway_for(i)).collect();
                format!("{family} daddr != {{ {} }} ", addresses.join(", "))
            };
            let not_gateway_ipv4 = not_gateway("ip", gateway_ipv4_for);
            let rule = format!(
                "meta nfproto ipv4 {not_gateway_ipv4}fib daddr type local {protocol} dport {number} {to_instance_ipv4}"
            );
            prerouting.push(rule.clone());
            output.push(rule);
            if let Some(to_instance_ipv6) = &to_instance_ipv6 {
                let not_gateway_ipv6 = not_gateway("ip6", gateway_ipv6_for);
                let rule = format!(
                    "meta nfproto ipv6 {not_gateway_ipv6}fib daddr type local {protocol} dport {number} {to_instance_ipv6}"
                );
                prerouting.push(rule.clone());
                output.push(format!("ip6 daddr != ::1 {rule}"));
            }
        }
        // `ip daddr 127.0.0.1` is the whole point: traffic from the LAN arrives
        // with the Machine's LAN address as its destination and is left alone.
        PortBind::Loopback => {
            output.push(format!(
                "ip daddr 127.0.0.1 {protocol} dport {number} {to_instance_ipv4}"
            ));
        }
    }
    (prerouting, output)
}

/// Allocate a network namespace and bridge address for one Instance, wiring up
/// its veth pair. Returns the assigned [`InstanceNetwork`].
///
/// The caller owns cleanup: when the Instance is removed, call
/// [`teardown_instance`] with the same values.
pub fn setup_instance(
    service: &str,
    state_dir: &Path,
    subnet_index: u8,
    ipv6: bool,
) -> Result<InstanceNetwork> {
    let mut allocations = load_allocations(state_dir)?;

    let (ipv4, ipv6_address) = allocate_addresses(&allocations, service, subnet_index, ipv6)?;

    let netns = format!("roddare-{service}");
    // Interface names are capped at 15 bytes by the kernel, and a Service name is
    // only validated against Docker's (longer) rules. Derive both ends from a
    // hash of the Service name so any legal name yields legal interface names,
    // and keep them stable across restarts because the hash is.
    let (veth_host, peer_tmp) = veth_names(service);

    // If this Service already has a namespace, tear it down first so the call
    // is idempotent: a Keeper restart re-runs setup for still-assigned
    // Instances, and the address must stay stable (the allocation file keeps
    // it) while the veth/namespace are rebuilt fresh.
    if netns_exists(&netns)? {
        let _ = Command::new("ip").args(["netns", "del", &netns]).status();
    }
    if device_exists(&veth_host)? {
        let _ = Command::new("ip")
            .args(["link", "del", &veth_host])
            .status();
    }

    run_ip(&["netns", "add", &netns])?;
    // A fresh namespace defaults to IPv4 forwarding on and IPv6 forwarding off,
    // and the Instance cannot change either because `/proc/sys` is mounted
    // read-only inside it. Set both here so forwarding does not depend on a
    // kernel default and dual-stack Instances can forward IPv6 too.
    run_ip(&[
        "netns",
        "exec",
        &netns,
        "sh",
        "-c",
        "echo 1 > /proc/sys/net/ipv4/ip_forward",
    ])?;
    if ipv6 {
        run_ip(&[
            "netns",
            "exec",
            &netns,
            "sh",
            "-c",
            "echo 1 > /proc/sys/net/ipv6/conf/all/forwarding",
        ])?;
    }
    // `ip netns add` leaves loopback down with no address, so anything inside
    // the Instance binding or dialing 127.0.0.1 would fail.
    run_ip(&["netns", "exec", &netns, "ip", "link", "set", "lo", "up"])?;
    if ipv6 {
        let _ = Command::new("ip")
            .args([
                "netns", "exec", &netns, "ip", "-6", "addr", "replace", "::1/128", "dev", "lo",
            ])
            .status();
    }
    // Create the pair with its temporary peer name, move the peer into the
    // namespace, then rename it to eth0 there.
    run_ip(&[
        "link", "add", &veth_host, "type", "veth", "peer", "name", &peer_tmp,
    ])?;
    run_ip(&["link", "set", &veth_host, "master", BRIDGE_NAME])?;
    run_ip(&["link", "set", &veth_host, "up"])?;

    run_ip(&["link", "set", &peer_tmp, "netns", &netns])?;
    run_ip(&[
        "netns", "exec", &netns, "ip", "link", "set", &peer_tmp, "name", "eth0",
    ])?;
    run_ip(&[
        "netns",
        "exec",
        &netns,
        "ip",
        "addr",
        "add",
        &format!("{ipv4}/24"),
        "dev",
        "eth0",
    ])?;
    if let Some(ipv6_address) = &ipv6_address {
        // No duplicate address detection: roddare hands the addresses out, and
        // one that fails it stays unusable for good. That happens when two
        // Keepers on one host swap subnets and the old holder is not gone yet.
        run_ip(&[
            "netns",
            "exec",
            &netns,
            "ip",
            "-6",
            "addr",
            "add",
            &format!("{ipv6_address}/64"),
            "dev",
            "eth0",
            "nodad",
        ])?;
    }
    run_ip(&["netns", "exec", &netns, "ip", "link", "set", "eth0", "up"])?;
    run_ip(&[
        "netns",
        "exec",
        &netns,
        "ip",
        "route",
        "add",
        "default",
        "via",
        &gateway_ipv4_for(subnet_index),
    ])?;
    if ipv6_address.is_some() {
        run_ip(&[
            "netns",
            "exec",
            &netns,
            "ip",
            "-6",
            "route",
            "add",
            "default",
            "via",
            &gateway_ipv6_for(subnet_index),
        ])?;
    }

    allocations.insert(
        service.to_string(),
        InstanceAllocation {
            ipv4: ipv4.clone(),
            ipv6: ipv6_address.clone(),
        },
    );
    save_allocations(state_dir, &allocations)?;

    Ok(InstanceNetwork {
        ipv4,
        ipv6: ipv6_address,
        netns,
    })
}

/// The addresses for one Service's Instance. An allocation it already has is
/// reused (Keeper restart with the Instance still assigned), so callers' DNS
/// entries do not flap — unless it is on a subnet this Machine no longer has.
fn allocate_addresses(
    allocations: &BTreeMap<String, InstanceAllocation>,
    service: &str,
    subnet_index: u8,
    ipv6: bool,
) -> Result<(String, Option<String>)> {
    let ipv4 = match allocations.get(service) {
        Some(existing) if is_on_subnet(&existing.ipv4, subnet_index) => existing.ipv4.clone(),
        _ => next_free_ipv4(allocations, subnet_index)?,
    };
    let ipv6_address = if ipv6 {
        host_octet(&ipv4).map(|host| instance_ipv6_for(subnet_index, host))
    } else {
        None
    };
    Ok((ipv4, ipv6_address))
}

/// Remove everything [`setup_instance`] created for one Service. Best-effort:
/// a missing namespace or veth is not an error (the Instance may already be
/// gone), but the allocation must still be freed so the address can be reused.
pub fn teardown_instance(service: &str, state_dir: &Path) -> Result<()> {
    let netns = format!("roddare-{service}");
    let (veth_host, _) = veth_names(service);
    if netns_exists(&netns)? {
        let _ = Command::new("ip").args(["netns", "del", &netns]).status();
    }
    // Deleting the namespace already removed its end of the veth pair; only
    // the host-side name can linger (e.g. if a previous teardown was killed
    // mid-way), so check before attempting removal.
    if device_exists(&veth_host)? {
        let _ = Command::new("ip")
            .args(["link", "del", &veth_host])
            .status();
    }

    let mut allocations = load_allocations(state_dir)?;
    allocations.remove(service);
    save_allocations(state_dir, &allocations)
}

/// Both ends of one Instance's veth pair: the host side (joined to the bridge)
/// and the peer side (moved into the Instance's namespace and renamed eth0).
///
/// Interface names are capped at 15 bytes by the kernel while Service names are
/// only validated against Docker's longer rules, so both ends carry a hash of the
/// name. FNV-1a: no dependency, stable across restarts, and a collision costs a
/// failed `ip link add` — a reconcile error, not silent misbehaviour.
fn veth_names(service: &str) -> (String, String) {
    let tag = ifname_tag(service);
    (format!("vh{tag}"), format!("vp{tag}"))
}

/// A short stable suffix identifying one Service.
fn ifname_tag(service: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in service.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:08x}", hash & 0xffff_ffff)
}

/// The host part of an IPv4 bridge address, e.g. `10.1.0.2` → `"2"`. Used to
/// derive the matching IPv6 host part so both families stay in step.
fn host_octet(ipv4: &str) -> Option<&str> {
    ipv4.rsplit('.').next().filter(|host| !host.is_empty())
}

/// The next address on this Machine's subnet that is not already allocated and
/// not the gateway_ipv4. Scans from `.2` upward; at cluster scale (tens of Instances
/// per Machine) a linear scan is instant.
fn next_free_ipv4(
    allocations: &BTreeMap<String, InstanceAllocation>,
    subnet_index: u8,
) -> Result<String> {
    let prefix = subnet_prefix_ipv4(subnet_index);
    let gateway_ipv4 = gateway_ipv4_for(subnet_index);
    let taken: std::collections::HashSet<&str> =
        allocations.values().map(|a| a.ipv4.as_str()).collect();
    for host in 2..=254u8 {
        let candidate = format!("{prefix}.{host}");
        if candidate == gateway_ipv4 || taken.contains(candidate.as_str()) {
            continue;
        }
        return Ok(candidate);
    }
    bail!(
        "no free addresses left in {}/24",
        subnet_prefix_ipv4(subnet_index)
    )
}

fn allocations_path(state_dir: &Path) -> PathBuf {
    state_dir.join(ALLOCATIONS_FILE)
}

fn load_allocations(state_dir: &Path) -> Result<BTreeMap<String, InstanceAllocation>> {
    let path = allocations_path(state_dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn save_allocations(
    state_dir: &Path,
    allocations: &BTreeMap<String, InstanceAllocation>,
) -> Result<()> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("creating {}", state_dir.display()))?;
    let json = serde_json::to_string_pretty(allocations)?;
    // Write-then-rename so a crash mid-write cannot leave a half file that the
    // next start would reject.
    let tmp = allocations_path(state_dir).with_extension("tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, allocations_path(state_dir))
        .context("renaming allocation file into place")?;
    Ok(())
}

/// Whether a device already carries this address, so `ensure_bridge` can tell an
/// existing-but-wrong subnet from a correct one without parsing much.
fn bridge_has_address(name: &str, cidr_ipv4: &str) -> Result<bool> {
    let out = Command::new("ip")
        .args(["addr", "show", "dev", name])
        .output()
        .context("reading device addresses")?;
    Ok(String::from_utf8_lossy(&out.stdout).contains(cidr_ipv4))
}

/// Whether a network namespace with this name exists.
///
/// Checks for the bind-mount file under `/run/netns` rather than parsing
/// `ip netns list`: the listing appends an `(id: N)` suffix on some iproute2
/// versions, and a stale mount file is exactly the leftover that makes
/// `ip netns add` fail with "File exists".
fn netns_exists(name: &str) -> Result<bool> {
    Ok(Path::new("/run/netns").join(name).exists())
}

/// Whether a network device with this name exists on the Machine.
fn device_exists(name: &str) -> Result<bool> {
    let out = Command::new("ip")
        .args(["link", "show", name])
        .output()
        .context("running ip link show")?;
    Ok(out.status.success())
}

/// Which of roddare's rules the kernel holds.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RulesPresent {
    /// NAT, DNS reachability and the guard of the Machine's loopback: `postrouting`,
    /// `input` and `loopback` all have rules.
    pub network: bool,
    /// Machine ports: `output` has rules, as it does whenever any port is
    /// forwarded.
    pub machine_ports: bool,
}

/// Look at roddare's table. A table that is not there holds no rules.
///
/// Only presence is reported, not content: Keepers sharing a host write the same
/// chains, and each would forever undo the other's.
pub fn rules_present() -> Result<RulesPresent> {
    let out = Command::new("nft")
        .args(["list", "table", "inet", NFT_TABLE])
        .output()
        .context("running nft list table")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("No such file or directory") {
            return Ok(RulesPresent::default());
        }
        bail!("`nft list table` failed: {}", stderr.trim());
    }
    let filled = chains_with_rules(&String::from_utf8_lossy(&out.stdout));
    let has = |(chain, _): (&str, &str)| filled.contains(chain);
    Ok(RulesPresent {
        network: has(CHAIN_POSTROUTING) && has(CHAIN_INPUT) && has(CHAIN_LOOPBACK),
        machine_ports: has(CHAIN_OUTPUT),
    })
}

/// The chains in an `nft list table` listing that hold at least one rule.
fn chains_with_rules(listing: &str) -> BTreeSet<String> {
    let mut filled = BTreeSet::new();
    let mut chain: Option<&str> = None;
    for line in listing.lines().map(str::trim) {
        if let Some(name) = line
            .strip_prefix("chain ")
            .and_then(|rest| rest.strip_suffix(" {"))
        {
            chain = Some(name);
        } else if line == "}" {
            chain = None;
        } else if let Some(name) = chain
            && !line.is_empty()
            && !line.starts_with("type ")
        {
            filled.insert(name.to_string());
        }
    }
    filled
}

/// Replace the rules of the given chains in roddare's table, in one `nft`
/// transaction: `nft` reads the whole script before touching the kernel, so
/// either every rule lands or none does. Each chain is flushed first, which is
/// what makes the calls idempotent — re-applying the same set is a no-op from
/// the kernel's point of view, with no duplicate and no stale rule left behind.
fn replace_chains(chains: &[((&str, &str), Vec<String>)]) -> Result<()> {
    let mut script = format!("add table inet {NFT_TABLE}\n");
    for ((chain, header), rules) in chains {
        script.push_str(&format!(
            "add chain inet {NFT_TABLE} {chain} {{ {header} }}\n"
        ));
        script.push_str(&format!("flush chain inet {NFT_TABLE} {chain}\n"));
        for rule in rules {
            script.push_str(&format!("add rule inet {NFT_TABLE} {chain} {rule}\n"));
        }
    }
    run_nft(&script)
}

/// Remove the firewall rules v0.0.3 installed with `iptables`, before roddare
/// moved to its own nftables table (ADR 0012). Those rules live in `table ip
/// nat` / `table ip filter`, shared with the host's own firewall, so only the
/// exact shapes roddare wrote are deleted: machine-port DNAT rules tagged
/// `roddare-*`, the loopback and cluster-subnet MASQUERADE rules, the peer
/// subnet ACCEPT rules, and the DNS ACCEPT rules.
///
/// Best-effort and idempotent: a fresh Machine has no `iptables` (or none of
/// these rules), and a failure here must not keep the bridge or nft rules from
/// coming up.
fn remove_legacy_iptables_rules() {
    // The filter table is iptables' default; nat needs `-t nat`.
    for (table, list_args) in [("nat", &["-t", "nat", "-S"][..]), ("filter", &["-S"][..])] {
        let Ok(out) = Command::new("iptables").args(list_args).output() else {
            // `iptables` is not installed on a fresh v0.0.4 Machine.
            return;
        };
        if !out.status.success() {
            continue;
        }
        let listing = String::from_utf8_lossy(&out.stdout);
        for line in listing.lines() {
            let tokens = split_iptables_rule(line);
            if tokens.first().map(String::as_str) != Some("-A")
                || !is_legacy_roddare_rule(table, &tokens)
            {
                continue;
            }
            let mut args = Vec::new();
            if table == "nat" {
                args.extend(["-t".to_string(), table.to_string()]);
            }
            args.push("-D".to_string());
            args.extend(tokens[1..].iter().cloned());
            // Ignore a rule that vanished under us (two Keepers sharing a host
            // may clean the same table concurrently).
            let _ = Command::new("iptables").args(&args).output();
        }
    }
}

/// Whether one `iptables -S` rule line is one v0.0.3 installed. `tokens` starts
/// with `-A <chain>`.
fn is_legacy_roddare_rule(table: &str, tokens: &[String]) -> bool {
    let Some(chain) = tokens.get(1).map(String::as_str) else {
        return false;
    };
    let has = |flag: &str, value: &str| {
        tokens
            .windows(2)
            .any(|pair| pair[0] == flag && pair[1] == value)
    };
    let has_cluster_source = tokens
        .windows(2)
        .any(|pair| pair[0] == "-s" && is_cluster_subnet_cidr(&pair[1]));
    let has_cluster_dest = tokens
        .windows(2)
        .any(|pair| pair[0] == "-d" && is_cluster_subnet_cidr(&pair[1]));
    let is_tagged = tokens
        .windows(2)
        .any(|pair| pair[0] == "--comment" && pair[1].starts_with("roddare-"));
    match table {
        "nat" => match chain {
            "PREROUTING" | "OUTPUT" => has("-j", "DNAT") && is_tagged,
            "POSTROUTING" => {
                if has("-j", "MASQUERADE") {
                    // Loopback-sourced traffic, or an Instance subnet.
                    let loopback = has("-s", "127.0.0.0/8")
                        && has("-d", "127.0.0.0/8")
                        && tokens.iter().any(|t| t == "!");
                    loopback || has_cluster_source
                } else {
                    // Peer subnets excluded from MASQUERADE.
                    has("-j", "ACCEPT") && has_cluster_dest
                }
            }
            _ => false,
        },
        "filter" => {
            chain == "INPUT"
                && has("-j", "ACCEPT")
                && has("--dport", "53")
                && (has("-p", "tcp") || has("-p", "udp"))
                && has_cluster_source
        }
        _ => false,
    }
}

/// Whether a CIDR is one Machine's cluster subnet (`10.<index>.0.0/24`).
fn is_cluster_subnet_cidr(cidr: &str) -> bool {
    let Some(prefix) = cidr.strip_suffix("/24") else {
        return false;
    };
    let octets: Vec<&str> = prefix.split('.').collect();
    octets.len() == 4
        && octets[0] == "10"
        && octets[1].parse::<u8>().is_ok()
        && octets[2] == "0"
        && octets[3] == "0"
}

/// Split an `iptables -S` line into arguments, honouring the shell-style quotes
/// iptables puts around comments containing spaces or special characters.
fn split_iptables_rule(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some('"') if c == '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            Some(_) => current.push(c),
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c == '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            None if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Apply one nft script. On failure the script is quoted back: an operator
/// reading the Keeper's log has everything needed to reproduce it by hand.
fn run_nft(script: &str) -> Result<()> {
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning `nft -f -`")?;
    child
        .stdin
        .take()
        .context("nft was spawned without a stdin pipe")?
        .write_all(script.as_bytes())
        .context("writing the ruleset to nft")?;
    let out = child.wait_with_output().context("waiting for nft")?;
    if !out.status.success() {
        bail!(
            "`nft -f -` failed: {}\nruleset:\n{script}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn run_ip(args: &[&str]) -> Result<()> {
    let status = Command::new("ip")
        .args(args)
        .status()
        .with_context(|| format!("spawning `ip {}`", args.join(" ")))?;
    if !status.success() {
        bail!("`ip {}` exited with {:?}", args.join(" "), status.code());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PortProtocol;

    fn rules(port: MachinePort) -> (Vec<String>, Vec<String>) {
        machine_port_rules("web", "10.1.0.2", Some("fe00:1::2"), &port, &[1], None)
    }

    #[test]
    fn an_any_bound_machine_port_is_forwarded_for_remote_and_local_clients() {
        let (lan, local) = rules(MachinePort {
            port: 3425,
            protocol: PortProtocol::Tcp,
            bind: PortBind::Any,
        });
        // `prerouting` catches clients on the LAN; a connection the Machine
        // itself makes never reaches it, so `output` is needed too. Both
        // families are forwarded, each DNATing to the matching Instance address,
        // but not `::1`, whose replies the kernel drops.
        let expected_ipv4 = "meta nfproto ipv4 fib daddr type local tcp dport 3425 \
             dnat to 10.1.0.2:3425 comment \"roddare-web-tcp-3425\"";
        let expected_ipv6 = "meta nfproto ipv6 fib daddr type local tcp dport 3425 \
             dnat to [fe00:1::2]:3425 comment \"roddare-web-tcp-3425\"";
        assert_eq!(lan, vec![expected_ipv4, expected_ipv6]);
        let expected_ipv6 = format!("ip6 daddr != ::1 {expected_ipv6}");
        assert_eq!(local, vec![expected_ipv4, &expected_ipv6]);
    }

    #[test]
    fn a_loopback_bound_machine_port_only_answers_the_machine_itself() {
        let (lan, local) = rules(MachinePort {
            port: 3430,
            protocol: PortProtocol::Udp,
            bind: PortBind::Loopback,
        });
        assert!(lan.is_empty());
        assert_eq!(
            local,
            vec![
                "ip daddr 127.0.0.1 udp dport 3430 dnat to 10.1.0.2:3430 \
                 comment \"roddare-web-udp-3430\""
            ]
        );
    }

    #[test]
    fn a_forwarded_machine_port_goes_straight_to_the_target_and_is_marked_for_source_nat() {
        let target = ForwardTarget {
            port: 15432,
            protocol: PortProtocol::Tcp,
            to_port: 80,
            ipv4: "10.1.0.3".into(),
            ipv6: Some("fe00:1::3".into()),
        };
        let port = MachinePort {
            port: 15432,
            protocol: PortProtocol::Tcp,
            bind: PortBind::Any,
        };
        let mark = FORWARD_MARK_BASE | 1;
        let (lan, local) = machine_port_rules(
            "gateway",
            "10.1.0.2",
            Some("fe00:1::2"),
            &port,
            &[1],
            Some((&target, mark)),
        );
        assert_eq!(
            lan,
            vec![
                format!(
                    "meta nfproto ipv4 fib daddr type local tcp dport 15432 \
                     meta mark set {mark:#x} dnat to 10.1.0.3:80 comment \"roddare-gateway-tcp-15432\""
                ),
                format!(
                    "meta nfproto ipv6 fib daddr type local tcp dport 15432 \
                     meta mark set {mark:#x} dnat to [fe00:1::3]:80 comment \"roddare-gateway-tcp-15432\""
                ),
            ]
        );
        assert_eq!(local[0], lan[0]);
        assert_eq!(local[1], format!("ip6 daddr != ::1 {}", lan[1]));
    }

    #[test]
    fn a_target_without_ipv6_leaves_ipv6_to_the_service_itself() {
        let target = ForwardTarget {
            port: 15432,
            protocol: PortProtocol::Tcp,
            to_port: 80,
            ipv4: "10.1.0.3".into(),
            ipv6: None,
        };
        let port = MachinePort {
            port: 15432,
            protocol: PortProtocol::Tcp,
            bind: PortBind::Any,
        };
        let mark = FORWARD_MARK_BASE | 1;
        let (lan, _) = machine_port_rules(
            "gateway",
            "10.1.0.2",
            Some("fe00:1::2"),
            &port,
            &[1],
            Some((&target, mark)),
        );
        assert!(lan[0].contains("dnat to 10.1.0.3:80"), "{}", lan[0]);
        assert!(
            lan[1].contains("dnat to [fe00:1::2]:15432") && !lan[1].contains("meta mark"),
            "{}",
            lan[1]
        );
    }

    #[test]
    fn an_ipv4_only_instance_gets_only_ipv4_port_rules() {
        let (lan, local) = machine_port_rules(
            "web",
            "10.1.0.2",
            None,
            &MachinePort {
                port: 3425,
                protocol: PortProtocol::Tcp,
                bind: PortBind::Any,
            },
            &[1],
            None,
        );
        let expected = "meta nfproto ipv4 fib daddr type local tcp dport 3425 \
             dnat to 10.1.0.2:3425 comment \"roddare-web-tcp-3425\"";
        assert_eq!(lan, vec![expected]);
        assert_eq!(local, vec![expected]);
    }

    #[test]
    fn a_machine_port_never_takes_over_dns_or_the_api_at_a_gateway() {
        for (number, protocol) in [(53, PortProtocol::Udp), (7777, PortProtocol::Tcp)] {
            let port = MachinePort {
                port: number,
                protocol,
                bind: PortBind::Any,
            };
            let (lan, local) =
                machine_port_rules("x", "10.1.0.2", Some("fe00:1::2"), &port, &[2, 1], None);
            for rules in [lan, local] {
                assert!(
                    rules[0].contains("ip daddr != { 10.2.0.1, 10.1.0.1 } "),
                    "{}",
                    rules[0]
                );
                assert!(
                    rules[1].contains("ip6 daddr != { fe00:2::1, fe00:1::1 } "),
                    "{}",
                    rules[1]
                );
            }
        }
    }

    #[test]
    fn an_address_on_another_subnet_is_not_reused() {
        let held = |ipv4: &str| InstanceAllocation {
            ipv4: ipv4.to_string(),
            ipv6: None,
        };
        let allocations = BTreeMap::from([
            ("web".to_string(), held("10.1.0.7")),
            ("api".to_string(), held("10.2.0.2")),
        ]);
        let same = allocate_addresses(&allocations, "web", 1, true).unwrap();
        assert_eq!(same, ("10.1.0.7".into(), Some("fe00:1::7".into())));
        // This Machine is now index 2, where api already has the first address.
        let moved = allocate_addresses(&allocations, "web", 2, true).unwrap();
        assert_eq!(moved, ("10.2.0.3".into(), Some("fe00:2::3".into())));
    }

    #[test]
    fn what_instances_send_to_the_machines_loopback_is_dropped() {
        assert_eq!(
            loopback_rules(),
            ["iifname \"roddare0\" ip daddr 127.0.0.0/8 drop"]
        );
    }

    #[test]
    fn a_chain_counts_only_when_it_holds_a_rule() {
        let listing = "table inet roddare {
\tchain postrouting {
\t\ttype nat hook postrouting priority srcnat; policy accept;
\t\tip saddr 10.1.0.0/24 ip daddr != { 10.2.0.0/24, 10.3.0.0/24,
\t\t\t\t10.4.0.0/24 } masquerade
\t}

\tchain input {
\t\ttype filter hook input priority filter; policy accept;
\t}
}
";
        assert_eq!(
            chains_with_rules(listing),
            BTreeSet::from(["postrouting".to_string()])
        );
        assert!(chains_with_rules("").is_empty());
    }

    #[test]
    fn interface_names_fit_the_kernel_limit_for_long_service_names() {
        // Service names may be far longer than the kernel's 15-byte ifname cap,
        // so both ends of the veth pair are derived from a hash instead.
        let long = "a-very-long-service-name-that-would-not-fit";
        assert!(veth_names(long).0.len() <= 15);
        assert!(veth_names(long).1.len() <= 15);
        // Stable across calls, and distinct for distinct Services.
        assert_eq!(veth_names(long), veth_names(long));
        assert_ne!(veth_names("web"), veth_names("api"));
    }

    #[test]
    fn subnet_math_gives_each_machine_its_own_slice() {
        // ADR 0006: index N owns 10.N.0/24 and the bridge is .1. Index 0 is
        // never handed out, so no subnet reads as a network address.
        assert_eq!(subnet_prefix_ipv4(1), "10.1.0");
        assert_eq!(subnet_prefix_ipv4(254), "10.254.0");
        assert_eq!(gateway_ipv4_for(1), "10.1.0.1");
        assert_eq!(gateway_ipv4_for(42), "10.42.0.1");
        assert_eq!(subnet_cidr_ipv4(7), "10.7.0.0/24");
        // ADR 0013: index N owns fe00:N::/64 with gateway_ipv4 ::1.
        assert_eq!(gateway_ipv6_for(1), "fe00:1::1");
        assert_eq!(gateway_ipv6_for(42), "fe00:42::1");
        assert_eq!(subnet_cidr_ipv6(7), "fe00:7::/64");
        assert_eq!(instance_ipv6_for(3, "5"), "fe00:3::5");
    }

    #[test]
    fn next_free_ip_skips_gateway_and_allocated() {
        let mut allocations = BTreeMap::new();
        // .2 and the next slot are taken on Machine 3's subnet.
        allocations.insert(
            "web".into(),
            InstanceAllocation {
                ipv4: "10.3.0.2".into(),
                ipv6: None,
            },
        );
        assert_eq!(next_free_ipv4(&allocations, 3).unwrap(), "10.3.0.3");

        allocations.insert(
            "api".into(),
            InstanceAllocation {
                ipv4: "10.3.0.3".into(),
                ipv6: None,
            },
        );
        assert_eq!(next_free_ipv4(&allocations, 3).unwrap(), "10.3.0.4");
    }

    #[test]
    fn next_free_ip_never_returns_the_gateway() {
        // Even with nothing allocated, .1 is the bridge itself.
        let allocations = BTreeMap::new();
        assert_eq!(next_free_ipv4(&allocations, 1).unwrap(), "10.1.0.2");
    }

    #[test]
    fn next_free_ip_stays_on_its_own_subnet() {
        // Addresses allocated on another Machine's subnet must not be reused or
        // counted here: every Machine allocates independently (ADR 0006).
        let mut allocations = BTreeMap::new();
        allocations.insert(
            "web".into(),
            InstanceAllocation {
                ipv4: "10.1.0.2".into(),
                ipv6: None,
            },
        );
        assert_eq!(next_free_ipv4(&allocations, 2).unwrap(), "10.2.0.2");
    }

    #[test]
    fn next_free_ip_fails_when_exhausted() {
        let mut allocations = BTreeMap::new();
        for host in 2..=254u8 {
            allocations.insert(
                format!("svc{host}"),
                InstanceAllocation {
                    ipv4: format!("10.9.0.{host}"),
                    ipv6: None,
                },
            );
        }
        assert!(next_free_ipv4(&allocations, 9).is_err());
    }

    #[test]
    fn allocations_round_trip_through_disk() {
        let dir = std::env::temp_dir().join(format!("roddare-net-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let mut allocations = BTreeMap::new();
        allocations.insert(
            "web".to_string(),
            InstanceAllocation {
                ipv4: "10.200.0.2".to_string(),
                ipv6: Some("fe00:200::2".to_string()),
            },
        );
        save_allocations(&dir, &allocations).unwrap();

        let loaded = load_allocations(&dir).unwrap();
        assert_eq!(loaded, allocations);
        // No temp file left behind.
        assert!(!dir.join("network-allocations.tmp").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn instance_ip_reads_back_what_setup_allocated() {
        // The Keeper reports these values in heartbeats, so they must come from
        // the same file setup_instance writes rather than a remembered copy.
        let dir = std::env::temp_dir().join(format!("roddare-net-ip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(instance_ipv4("web", &dir), None);
        assert_eq!(instance_ipv6("web", &dir), None);
        let mut allocations = BTreeMap::new();
        allocations.insert(
            "web".to_string(),
            InstanceAllocation {
                ipv4: "10.4.0.2".to_string(),
                ipv6: Some("fe00:4::2".to_string()),
            },
        );
        save_allocations(&dir, &allocations).unwrap();
        assert_eq!(instance_ipv4("web", &dir).as_deref(), Some("10.4.0.2"));
        assert_eq!(instance_ipv6("web", &dir).as_deref(), Some("fe00:4::2"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nat_rules_masquerade_both_families_and_exclude_peer_subnets() {
        let peer = RoutingPeer {
            subnet_index: 2,
            lan_ipv4: "192.168.1.11".parse().unwrap(),
            lan_ipv6: Some("fe00::11".parse().unwrap()),
        };
        let dual = nat_rules_with_local_subnets(1, &[], std::slice::from_ref(&peer), true);
        assert_eq!(
            dual[0],
            "meta mark & 0xffff0000 != 0x52440000 ip saddr 127.0.0.0/8 ip daddr != 127.0.0.0/8 masquerade"
        );
        assert_eq!(
            dual[1],
            "meta mark & 0xffff0000 != 0x52440000 ip saddr 10.1.0.0/24 ip daddr != { 10.2.0.0/24 } masquerade"
        );
        assert_eq!(
            dual[2],
            "meta mark & 0xffff0000 != 0x52440000 ip6 saddr ::1 ip6 daddr != ::1 masquerade"
        );
        assert_eq!(
            dual[3],
            "meta mark & 0xffff0000 != 0x52440000 ip6 saddr fe00:1::/64 ip6 daddr != { fe00:2::/64 } masquerade"
        );

        let v4_only = nat_rules_with_local_subnets(1, &[], &[peer], false);
        assert_eq!(v4_only.len(), 2);
        assert!(v4_only.iter().all(|r| !r.contains("ip6")));
    }

    #[test]
    fn nat_rules_masquerade_every_local_subnet_and_exclude_cluster_subnets() {
        let peer = RoutingPeer {
            subnet_index: 2,
            lan_ipv4: "192.168.1.11".parse().unwrap(),
            lan_ipv6: Some("fe00::11".parse().unwrap()),
        };
        let rules = nat_rules_with_local_subnets(1, &[2], std::slice::from_ref(&peer), false);
        assert_eq!(
            rules,
            vec![
                "meta mark & 0xffff0000 != 0x52440000 ip saddr 127.0.0.0/8 ip daddr != 127.0.0.0/8 masquerade",
                "meta mark & 0xffff0000 != 0x52440000 ip saddr 10.1.0.0/24 ip daddr != { 10.2.0.0/24 } masquerade",
                "meta mark & 0xffff0000 != 0x52440000 ip saddr 10.2.0.0/24 ip daddr != { 10.1.0.0/24 } masquerade",
            ]
        );
    }

    #[test]
    fn dns_reachability_rules_cover_both_families_when_dual_stack() {
        let dual = dns_reachability_rules(3, true);
        assert_eq!(
            dual,
            vec![
                "ip saddr 10.3.0.0/24 udp dport 53 accept",
                "ip saddr 10.3.0.0/24 tcp dport 53 accept",
                "ip6 saddr fe00:3::/64 udp dport 53 accept",
                "ip6 saddr fe00:3::/64 tcp dport 53 accept",
            ]
        );
        assert_eq!(dns_reachability_rules(3, false).len(), 2);
        let shared = dns_reachability_rules_with_local_subnets(1, &[2], false);
        assert_eq!(
            shared,
            vec![
                "ip saddr 10.1.0.0/24 udp dport 53 accept",
                "ip saddr 10.1.0.0/24 tcp dport 53 accept",
                "ip saddr 10.2.0.0/24 udp dport 53 accept",
                "ip saddr 10.2.0.0/24 tcp dport 53 accept",
            ]
        );
    }

    #[test]
    fn host_octet_extracts_the_ipv4_host_part() {
        assert_eq!(host_octet("10.1.0.2"), Some("2"));
        assert_eq!(host_octet("10.1.0.254"), Some("254"));
    }

    #[test]
    fn missing_allocations_file_is_empty_not_an_error() {
        let dir = std::env::temp_dir().join(format!("roddare-net-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load_allocations(&dir).unwrap().is_empty());
    }

    fn legacy_rule(table: &str, line: &str) -> bool {
        let tokens = split_iptables_rule(line);
        tokens.first().map(String::as_str) == Some("-A") && is_legacy_roddare_rule(table, &tokens)
    }

    #[test]
    fn legacy_iptables_rules_are_recognised_and_host_rules_are_not() {
        // Rules installed by v0.0.3, as `iptables -S` prints them.
        assert!(legacy_rule(
            "nat",
            "-A PREROUTING -p tcp --dport 8080 -m addrtype --dst-type LOCAL \
             -m comment --comment roddare-gateway-tcp-8080 -j DNAT \
             --to-destination 10.1.0.3:8080"
        ));
        assert!(legacy_rule(
            "nat",
            "-A OUTPUT -p tcp --dport 8080 -d 127.0.0.1 \
             -m comment --comment roddare-gateway-tcp-8080 -j DNAT \
             --to-destination 10.1.0.3:8080"
        ));
        assert!(legacy_rule(
            "nat",
            "-A POSTROUTING -s 127.0.0.0/8 ! -d 127.0.0.0/8 -j MASQUERADE"
        ));
        assert!(legacy_rule(
            "nat",
            "-A POSTROUTING -s 10.1.0.0/24 -j MASQUERADE"
        ));
        assert!(legacy_rule(
            "nat",
            "-A POSTROUTING -d 10.2.0.0/24 -j ACCEPT"
        ));
        assert!(legacy_rule(
            "filter",
            "-A INPUT -s 10.1.0.0/24 -p tcp -m tcp --dport 53 -j ACCEPT"
        ));
        assert!(legacy_rule(
            "filter",
            "-A INPUT -s 10.1.0.0/24 -p udp -m udp --dport 53 -j ACCEPT"
        ));

        // Host rules with the same shape but outside roddare's ranges stay.
        assert!(!legacy_rule(
            "nat",
            "-A POSTROUTING -s 192.168.1.0/24 -j MASQUERADE"
        ));
        assert!(!legacy_rule(
            "nat",
            "-A POSTROUTING -s 10.1.1.0/24 -j MASQUERADE"
        ));
        assert!(!legacy_rule(
            "nat",
            "-A PREROUTING -p tcp --dport 80 -j DNAT --to-destination 10.1.0.3:80"
        ));
        assert!(!legacy_rule(
            "filter",
            "-A INPUT -s 10.1.0.0/24 -p tcp --dport 80 -j ACCEPT"
        ));
        assert!(!legacy_rule("filter", "-A INPUT -j ACCEPT"));
    }

    #[test]
    fn iptables_listing_tokens_keep_quoted_comments_intact() {
        let tokens = split_iptables_rule(
            "-A PREROUTING -p tcp -m comment --comment \"roddare-my app-tcp-8080\" \
             -j DNAT --to-destination 10.1.0.3:8080",
        );
        assert_eq!(
            tokens[7], "roddare-my app-tcp-8080",
            "quoted comment should be one token"
        );
    }
}
