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

use crate::domain::{MachinePort, PortBind, RoutingPeer};
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::io::Write;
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
const CHAIN_INPUT: (&str, &str) = ("input", "type filter hook input priority 0; policy accept;");

/// The cluster-wide subnet space: Machine `index` owns `10.<index>.0/24`
/// (ADR 0006). Index 0 is unused so no subnet reads as a network address.
pub const SUBNET_BASE: &str = "10";

/// The bridge subnet prefix for one Machine, without the prefix length:
/// index 1 → `10.1.0`, index 2 → `10.2.0`.
pub fn subnet_prefix(index: u8) -> String {
    format!("{SUBNET_BASE}.{index}.0")
}

/// The bridge's own address on a Machine's subnet; Instances default-route here.
pub fn gateway_for(index: u8) -> String {
    format!("{}.1", subnet_prefix(index))
}

/// The full CIDR of one Machine's subnet, for routes and NAT rules: the network
/// address (`10.7.0.0`), not the prefix with the host octet dropped.
pub fn subnet_cidr(index: u8) -> String {
    format!("{}.0/24", subnet_prefix(index))
}

/// Where IP allocations are persisted, so a Keeper restart reuses addresses
/// instead of handing the same IP to two Instances (or leaking them).
const ALLOCATIONS_FILE: &str = "network-allocations.json";

/// The network state of one Instance: its address on the bridge and the
/// namespace its process will run in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstanceNetwork {
    /// Address assigned to this Instance, e.g. `10.1.0.3`.
    pub ip: String,
    /// Name of the network namespace holding the Instance's side of the veth.
    pub netns: String,
}

/// The bridge IP allocated to one Service, if its network is wired up. Read from
/// the same allocation file [`setup_instance`] writes, so callers report the
/// address that is actually in use rather than a remembered copy.
pub fn instance_ip(service: &str, state_dir: &Path) -> Option<String> {
    load_allocations(state_dir).ok()?.remove(service)
}

/// Bring the Machine's bridge up on its assigned subnet (idempotent), and make
/// sure Instance traffic is forwarded. Safe to call on every Keeper start.
///
/// Firewall rules are *not* configured here: whether outbound traffic is
/// masqueraded depends on which peers exist, so [`ensure_nat`] owns that and the
/// Keeper calls both.
pub fn ensure_bridge(subnet_index: u8) -> Result<()> {
    let gateway = gateway_for(subnet_index);
    if !device_exists(BRIDGE_NAME)? {
        run_ip(&["link", "add", BRIDGE_NAME, "type", "bridge"])?;
        run_ip(&["addr", "add", &format!("{gateway}/24"), "dev", BRIDGE_NAME])?;
    } else if !bridge_has_address(BRIDGE_NAME, &gateway)? {
        // The bridge exists but on another subnet: this happens when a Machine
        // is re-indexed after its state was rebuilt. Flush rather than fail —
        // Instance addresses are re-derived from the allocation file anyway.
        let _ = Command::new("ip")
            .args(["addr", "flush", "dev", BRIDGE_NAME])
            .status();
        run_ip(&["addr", "add", &format!("{gateway}/24"), "dev", BRIDGE_NAME])?;
    }
    run_ip(&["link", "set", BRIDGE_NAME, "up"])?;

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
    Ok(())
}

/// Make outbound Instance traffic reach networks outside the cluster, and leave
/// traffic destined for other Machines' subnets unrouted-by-NAT so it goes over
/// the static routes [`ensure_route`] installs.
///
/// Also masquerades traffic the Machine itself sends to an Instance with a
/// loopback source — the packet leaves with `127.0.0.1` as its source, which an
/// Instance would drop as a martian arriving on its `eth0`; masquerading it to
/// the bridge gateway is what Docker does for `-p 127.0.0.1:…`. Harmless when
/// no Machine port exists.
///
/// The whole chain is replaced in one transaction, so repeated calls (every
/// heartbeat, in practice) neither duplicate nor reorder anything, and the
/// exclusion is written into the masquerade rule itself rather than as a
/// separate rule that has to sit above it.
pub fn ensure_nat(subnet_index: u8, peers: &[RoutingPeer]) -> Result<()> {
    let own_cidr = subnet_cidr(subnet_index);
    let peer_cidrs: Vec<String> = peers
        .iter()
        .filter(|peer| peer.subnet_index != subnet_index)
        .map(|peer| subnet_cidr(peer.subnet_index))
        .collect();

    let mut rules = vec!["ip saddr 127.0.0.0/8 ip daddr != 127.0.0.0/8 masquerade".to_string()];
    // Traffic for a peer's subnet goes over the LAN as-is: it is already
    // cluster-unique and masquerading it would hide the sender from the peer.
    let not_peer = if peer_cidrs.is_empty() {
        String::new()
    } else {
        format!("ip daddr != {{ {} }} ", peer_cidrs.join(", "))
    };
    rules.push(format!("ip saddr {own_cidr} {not_peer}masquerade"));

    replace_chains(&[(CHAIN_POSTROUTING, rules)])
}

/// Route one peer Machine's subnet through its LAN address, replacing any stale
/// route (a peer whose LAN IP changed via DHCP keeps working once this runs).
/// Idempotent: an already-correct route is left alone.
pub fn ensure_route(peer: &crate::domain::RoutingPeer) -> Result<()> {
    let dest = subnet_cidr(peer.subnet_index);
    if let Ok(out) = Command::new("ip").args(["route", "get", &dest]).output() {
        let text = String::from_utf8_lossy(&out.stdout);
        if text.contains(&format!("via {}", peer.lan_ip)) {
            return Ok(());
        }
    }
    let _ = Command::new("ip").args(["route", "del", &dest]).status();
    run_ip(&["route", "add", &dest, "via", &peer.lan_ip])
}

/// Let Instances query the in-Machine DNS responder, which listens on the bridge
/// gateway's port 53: a container's query arrives on the host's INPUT hook, so a
/// host firewall with a DROP policy would otherwise swallow it.
///
/// A host firewall of its own (a DROP policy in another table) still wins: an
/// `accept` verdict only ends roddare's chain, not the whole hook. What this
/// guarantees is that roddare never drops the query itself.
pub fn ensure_dns_reachable(subnet_index: u8) -> Result<()> {
    let cidr = subnet_cidr(subnet_index);
    let rules = vec![
        format!("ip saddr {cidr} udp dport 53 accept"),
        format!("ip saddr {cidr} tcp dport 53 accept"),
    ];
    replace_chains(&[(CHAIN_INPUT, rules)])
}

/// Forward every Service's Machine ports to its Instance (PRD 0002): DNAT rules
/// in roddare's `nat` chains, so a client outside the cluster reaches the
/// Instance at the Machine's address and the Service's own port.
///
/// `desired` is the whole set: Service name → (Instance IP, its ports). Both
/// chains are replaced in one transaction, so a port that is gone is closed in
/// the same commit that opens the new one.
///
/// A port bound to `Any` answers on every address of the Machine (its LAN
/// address and its loopback), so it needs a rule on the `output` chain as well
/// as `prerouting` — a connection the Machine itself makes never reaches
/// `prerouting`. A port bound to `Loopback` gets only the `output` rule, which
/// is what keeps the LAN out.
pub fn apply_machine_ports(desired: &BTreeMap<String, (String, Vec<MachinePort>)>) -> Result<()> {
    let mut prerouting = Vec::new();
    let mut output = Vec::new();
    for (service, (instance_ip, ports)) in desired {
        for port in ports {
            let (lan, local) = machine_port_rules(service, instance_ip, port);
            prerouting.extend(lan);
            output.extend(local);
        }
    }
    replace_chains(&[(CHAIN_PREROUTING, prerouting), (CHAIN_OUTPUT, output)])
}

/// The two rules behind one Machine port: the one that catches clients on the
/// LAN (`prerouting`, absent when the port is loopback-only) and the one that
/// catches the Machine's own connections (`output`, always present).
///
/// `fib daddr type local` is iptables' `-m addrtype --dst-type LOCAL`: any
/// address of this Machine. The table is `inet`, so the rule says `meta nfproto
/// ipv4` to leave IPv6 alone — the addresses and the DNAT target are IPv4.
/// The comment names the Service and the port, which is what an operator sees
/// in `nft list table inet roddare`.
fn machine_port_rules(
    service: &str,
    instance_ip: &str,
    port: &MachinePort,
) -> (Option<String>, Option<String>) {
    let protocol = port.protocol.as_str();
    let number = port.port;
    let tag = format!("roddare-{service}-{protocol}-{number}");
    let to_instance = format!("dnat to {instance_ip}:{number} comment \"{tag}\"");

    match port.bind {
        PortBind::Any => {
            let rule = format!(
                "meta nfproto ipv4 fib daddr type local {protocol} dport {number} {to_instance}"
            );
            (Some(rule.clone()), Some(rule))
        }
        // `ip daddr 127.0.0.1` is the whole point: traffic from the LAN arrives
        // with the Machine's LAN address as its destination and is left alone.
        PortBind::Loopback => (
            None,
            Some(format!(
                "ip daddr 127.0.0.1 {protocol} dport {number} {to_instance}"
            )),
        ),
    }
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
) -> Result<InstanceNetwork> {
    let mut allocations = load_allocations(state_dir)?;

    // Reuse an allocation for this Service if one exists (Keeper restart with
    // the Instance still assigned): the address must stay stable so callers'
    // DNS entries do not flap.
    let ip = match allocations.get(service) {
        Some(existing) => existing.clone(),
        None => next_free_ip(&allocations, subnet_index)?,
    };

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
    // `ip netns add` leaves loopback down with no address, so anything inside
    // the Instance binding or dialing 127.0.0.1 would fail.
    run_ip(&["netns", "exec", &netns, "ip", "link", "set", "lo", "up"])?;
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
        &format!("{ip}/24"),
        "dev",
        "eth0",
    ])?;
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
        &gateway_for(subnet_index),
    ])?;

    allocations.insert(service.to_string(), ip.clone());
    save_allocations(state_dir, &allocations)?;

    Ok(InstanceNetwork { ip, netns })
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

/// The next address on this Machine's subnet that is not already allocated and
/// not the gateway. Scans from `.2` upward; at cluster scale (tens of Instances
/// per Machine) a linear scan is instant.
fn next_free_ip(allocations: &BTreeMap<String, String>, subnet_index: u8) -> Result<String> {
    let prefix = subnet_prefix(subnet_index);
    let gateway = gateway_for(subnet_index);
    let taken: std::collections::HashSet<&str> = allocations.values().map(String::as_str).collect();
    for host in 2..=254u8 {
        let candidate = format!("{prefix}.{host}");
        if candidate == gateway || taken.contains(candidate.as_str()) {
            continue;
        }
        return Ok(candidate);
    }
    bail!(
        "no free addresses left in {}/24",
        subnet_prefix(subnet_index)
    )
}

fn allocations_path(state_dir: &Path) -> PathBuf {
    state_dir.join(ALLOCATIONS_FILE)
}

fn load_allocations(state_dir: &Path) -> Result<BTreeMap<String, String>> {
    let path = allocations_path(state_dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn save_allocations(state_dir: &Path, allocations: &BTreeMap<String, String>) -> Result<()> {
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
fn bridge_has_address(name: &str, cidr: &str) -> Result<bool> {
    let out = Command::new("ip")
        .args(["addr", "show", "dev", name])
        .output()
        .context("reading device addresses")?;
    Ok(String::from_utf8_lossy(&out.stdout).contains(cidr))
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

    fn rules(port: MachinePort) -> (Option<String>, Option<String>) {
        machine_port_rules("web", "10.1.0.2", &port)
    }

    #[test]
    fn an_any_bound_machine_port_is_forwarded_for_remote_and_local_clients() {
        let (lan, local) = rules(MachinePort {
            port: 3425,
            protocol: PortProtocol::Tcp,
            bind: PortBind::Any,
        });
        // `prerouting` catches clients on the LAN; a connection the Machine
        // itself makes never reaches it, so `output` is needed too.
        let expected = "meta nfproto ipv4 fib daddr type local tcp dport 3425 \
             dnat to 10.1.0.2:3425 comment \"roddare-web-tcp-3425\"";
        assert_eq!(lan.as_deref(), Some(expected));
        assert_eq!(local.as_deref(), Some(expected));
    }

    #[test]
    fn a_loopback_bound_machine_port_only_answers_the_machine_itself() {
        let (lan, local) = rules(MachinePort {
            port: 3430,
            protocol: PortProtocol::Udp,
            bind: PortBind::Loopback,
        });
        assert_eq!(lan, None);
        assert_eq!(
            local.as_deref(),
            Some(
                "ip daddr 127.0.0.1 udp dport 3430 dnat to 10.1.0.2:3430 \
                 comment \"roddare-web-udp-3430\""
            )
        );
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
        assert_eq!(subnet_prefix(1), "10.1.0");
        assert_eq!(subnet_prefix(254), "10.254.0");
        assert_eq!(gateway_for(1), "10.1.0.1");
        assert_eq!(gateway_for(42), "10.42.0.1");
        assert_eq!(subnet_cidr(7), "10.7.0.0/24");
    }

    #[test]
    fn next_free_ip_skips_gateway_and_allocated() {
        let mut allocations = BTreeMap::new();
        // .2 and the next slot are taken on Machine 3's subnet.
        allocations.insert("web".into(), "10.3.0.2".into());
        assert_eq!(next_free_ip(&allocations, 3).unwrap(), "10.3.0.3");

        allocations.insert("api".into(), "10.3.0.3".into());
        assert_eq!(next_free_ip(&allocations, 3).unwrap(), "10.3.0.4");
    }

    #[test]
    fn next_free_ip_never_returns_the_gateway() {
        // Even with nothing allocated, .1 is the bridge itself.
        let allocations = BTreeMap::new();
        assert_eq!(next_free_ip(&allocations, 1).unwrap(), "10.1.0.2");
    }

    #[test]
    fn next_free_ip_stays_on_its_own_subnet() {
        // Addresses allocated on another Machine's subnet must not be reused or
        // counted here: every Machine allocates independently (ADR 0006).
        let mut allocations = BTreeMap::new();
        allocations.insert("web".into(), "10.1.0.2".into());
        assert_eq!(next_free_ip(&allocations, 2).unwrap(), "10.2.0.2");
    }

    #[test]
    fn next_free_ip_fails_when_exhausted() {
        let mut allocations = BTreeMap::new();
        for host in 2..=254u8 {
            allocations.insert(format!("svc{host}"), format!("10.9.0.{host}"));
        }
        assert!(next_free_ip(&allocations, 9).is_err());
    }

    #[test]
    fn allocations_round_trip_through_disk() {
        let dir = std::env::temp_dir().join(format!("roddare-net-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let mut allocations = BTreeMap::new();
        allocations.insert("web".to_string(), "10.200.0.2".to_string());
        save_allocations(&dir, &allocations).unwrap();

        let loaded = load_allocations(&dir).unwrap();
        assert_eq!(loaded, allocations);
        // No temp file left behind.
        assert!(!dir.join("network-allocations.tmp").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn instance_ip_reads_back_what_setup_allocated() {
        // The Keeper reports this value in heartbeats, so it must come from the
        // same file setup_instance writes rather than a remembered copy.
        let dir = std::env::temp_dir().join(format!("roddare-net-ip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(instance_ip("web", &dir), None);
        let mut allocations = BTreeMap::new();
        allocations.insert("web".to_string(), "10.4.0.2".to_string());
        save_allocations(&dir, &allocations).unwrap();
        assert_eq!(instance_ip("web", &dir).as_deref(), Some("10.4.0.2"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_allocations_file_is_empty_not_an_error() {
        let dir = std::env::temp_dir().join(format!("roddare-net-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load_allocations(&dir).unwrap().is_empty());
    }
}
