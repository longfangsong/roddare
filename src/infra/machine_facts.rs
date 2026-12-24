//! What a Machine finds out about itself: its CPU architecture and the LAN addresses
//! its peers can reach it at (ADR 0006, ADR 0013).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// This Machine's CPU architecture, as `uname -m` reports it.
pub fn detect_arch() -> String {
    std::process::Command::new("uname")
        .arg("-m")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        // No normalisation (x86_64 vs amd64): placement constraints compare
        // label values for equality, and both sides come from this same path.
        .unwrap_or_else(|| "unknown".to_string())
}

/// Detect this Machine's IPv4 LAN address by connecting a UDP socket to a
/// non-routable address. No packet is sent; the OS picks the source interface.
pub async fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.ok()?;
    socket.connect("8.8.8.8:80").await.ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

/// Detect this Machine's stable, non-temporary IPv6 LAN address (ADR 0013).
///
/// A plain connect probe can return a rotating temporary privacy address, so
/// this enumerates addresses instead: it uses the interface chosen for an
/// outbound route when possible, ignores link-local/temporary/tentative/
/// deprecated addresses, prefers a ULA, and falls back to global unicast.
pub fn detect_lan_ipv6() -> Option<Ipv6Addr> {
    let out = std::process::Command::new("ip")
        .args(["-j", "-6", "addr", "show"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let interfaces: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    pick_ipv6_lan_address(&interfaces, preferred_lan_iface().as_deref())
}

/// Pick the IPv6 LAN address from `ip -j -6 addr show` output: stable,
/// non-temporary, non-deprecated, non-tentative, preferring the route's
/// interface and a ULA over global unicast.
fn pick_ipv6_lan_address(
    interfaces: &serde_json::Value,
    preferred_iface: Option<&str>,
) -> Option<Ipv6Addr> {
    let mut candidates: Vec<(bool, String, Ipv6Addr)> = Vec::new();
    for iface in interfaces.as_array()? {
        let name = iface.get("ifname").and_then(|v| v.as_str()).unwrap_or("");
        if name == "lo" {
            continue;
        }
        let Some(addrs) = iface.get("addr_info").and_then(|v| v.as_array()) else {
            continue;
        };
        for addr in addrs {
            if addr.get("family").and_then(|v| v.as_str()) != Some("inet6") {
                continue;
            }
            if addr.get("scope").and_then(|v| v.as_str()) != Some("global") {
                continue;
            }
            if ["temporary", "deprecated", "tentative"]
                .iter()
                .any(|flag| addr.get(*flag).and_then(|v| v.as_bool()).unwrap_or(false))
            {
                continue;
            }
            let Some(local) = addr.get("local").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(ipv6) = local.parse::<Ipv6Addr>() else {
                continue;
            };
            if ipv6.is_loopback() || ipv6.is_unicast_link_local() {
                continue;
            }
            let is_ula = (ipv6.segments()[0] & 0xfe00) == 0xfc00;
            let is_global = (ipv6.segments()[0] & 0xe000) == 0x2000;
            if is_ula || is_global {
                candidates.push((is_ula, name.to_string(), ipv6));
            }
        }
    }
    if let Some(preferred) = preferred_iface {
        let on_preferred: Vec<_> = candidates
            .iter()
            .filter(|(_, iface, _)| iface == preferred)
            .cloned()
            .collect();
        if !on_preferred.is_empty() {
            candidates = on_preferred;
        }
    }
    // ULA first (operator-provided and independent of ISP prefixes), then global.
    candidates.sort_by_key(|(is_ula, _, _)| !*is_ula);
    candidates.first().map(|(_, _, ipv6)| *ipv6)
}

/// The interface the kernel would use for an outbound IPv6 route, falling back
/// to the IPv4 default-route interface when the host has no IPv6 route yet.
fn preferred_lan_iface() -> Option<String> {
    for args in [
        vec!["-j", "-6", "route", "get", "2001:4860:4860::8888"],
        vec!["-j", "-6", "route", "show", "default"],
        vec!["-j", "route", "show", "default"],
    ] {
        let Ok(out) = std::process::Command::new("ip").args(&args).output() else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
            continue;
        };
        let dev = value
            .as_array()
            .and_then(|routes| routes.first())
            .and_then(|route| route.get("dev"))
            .and_then(|dev| dev.as_str());
        if let Some(dev) = dev {
            return Some(dev.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_detection_prefers_a_stable_ula_over_global_and_ignores_temporary() {
        let json = serde_json::json!([
            {"ifname": "eth0", "addr_info": [
                {"family": "inet6", "local": "fe80::1", "scope": "link"},
                {"family": "inet6", "local": "2001:db8::2", "scope": "global", "temporary": true},
                {"family": "inet6", "local": "2001:db8::3", "scope": "global", "deprecated": true},
                {"family": "inet6", "local": "2001:db8::10", "scope": "global"},
                {"family": "inet6", "local": "fd12:3456::10", "scope": "global"}
            ]}
        ]);
        assert_eq!(
            pick_ipv6_lan_address(&json, Some("eth0")),
            Some("fd12:3456::10".parse().unwrap())
        );
        // Without a ULA, the stable global address is chosen, never a
        // temporary/deprecated/link-local one.
        let no_ula = serde_json::json!([
            {"ifname": "eth0", "addr_info": [
                {"family": "inet6", "local": "2001:db8::2", "scope": "global", "temporary": true},
                {"family": "inet6", "local": "2001:db8::10", "scope": "global"}
            ]}
        ]);
        assert_eq!(
            pick_ipv6_lan_address(&no_ula, None),
            Some("2001:db8::10".parse().unwrap())
        );
        // Nothing suitable: an IPv4-only Machine.
        let none = serde_json::json!([
            {"ifname": "eth0", "addr_info": [
                {"family": "inet6", "local": "fe80::1", "scope": "link"}
            ]}
        ]);
        assert_eq!(pick_ipv6_lan_address(&none, None), None);
    }

    #[test]
    fn detect_arch_returns_something() {
        // Whatever the host reports, it must not be empty or panic; placement
        // only compares these values for equality.
        let arch = detect_arch();
        assert!(!arch.is_empty());
        assert_ne!(
            arch, "unknown",
            "uname -m should work on any supported Machine"
        );
    }
}
