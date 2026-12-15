//! The in-Machine DNS responder: answers `*.roddare` A queries from the
//! Coordinator's cluster mapping and forwards everything else to the Machine's
//! own resolver (ADR 0005).
//!
//! This is *mechanism*: it answers "what address does this Service name have on
//! this Machine right now", never "should this Service exist" — the mapping
//! arrives from the Coordinator on the heartbeat. It runs as a task inside the
//! Keeper and binds the bridge gateway (`10.<index>.0.1:53`), so one socket
//! serves every Instance on the Machine through the default gateway the
//! Instances already have. No separate daemon, no socket, no IPC.
//!
//! Hand-rolled rather than pulling in a DNS library: the subset is small (A
//! answers for one suffix, everything else relayed byte-for-byte), and a reply
//! is a fixed 12-byte header + the question + at most one A record. Known gap:
//! UDP only — a truncated upstream reply is relayed as-is and the client's TCP
//! retry has nowhere to go; A lookups for the cluster never truncate.

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// The suffix every Service name resolves under. Instances get
/// `search roddare` in their resolv.conf, so a bare Service name works too.
pub const DOMAIN: &str = "roddare";

/// How long a client may cache a cluster answer. Short because the mapping
/// changes with every heartbeat (an Instance replaced gets a new address).
const TTL_SECS: u32 = 5;

const TYPE_A: u16 = 1;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;

const RCODE_NOERROR: u8 = 0;
const RCODE_NXDOMAIN: u8 = 3;
const RCODE_REFUSED: u8 = 5;

/// The live view of the cluster DNS mapping: Service name → Instance bridge IP.
/// Written by the heartbeat task, read by the responder; a plain `RwLock`
/// because the reader must answer synchronously inside a packet handler.
pub type Entries = Arc<RwLock<BTreeMap<String, String>>>;

/// Serve DNS on `bind:53` until the task is cancelled.
///
/// The upstream for non-cluster names is read from this Machine's
/// `/etc/resolv.conf` once, at start: roddare never touches that file (the
/// container's resolv.conf is a bind mount from the bundle), so it is stable.
pub async fn serve(bind: IpAddr, entries: Entries) -> Result<()> {
    let upstream = read_upstream()?;
    let socket = tokio::net::UdpSocket::bind(SocketAddr::new(bind, 53))
        .await
        .with_context(|| format!("binding DNS on {bind}:53 (does this process run as root?)"))?;
    eprintln!("roddare: DNS responder on {bind}:53 (upstream {upstream})");

    let socket = Arc::new(socket);
    let mut buf = vec![0u8; 4096];
    loop {
        let (len, from) = socket.recv_from(&mut buf).await?;
        let query = buf[..len].to_vec();
        let socket = socket.clone();
        let entries = entries.clone();
        // One task per query: a slow upstream must not stall cluster lookups.
        tokio::spawn(async move {
            if let Some(reply) = answer(&query, &entries, upstream).await {
                let _ = socket.send_to(&reply, from).await;
            }
        });
    }
}

/// The Machine's resolver from `/etc/resolv.conf`: the first `nameserver`.
fn read_upstream() -> Result<IpAddr> {
    let text = std::fs::read_to_string("/etc/resolv.conf")
        .context("reading /etc/resolv.conf for the upstream resolver")?;
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            match (words.next(), words.next()) {
                (Some("nameserver"), Some(addr)) => addr.parse().ok(),
                _ => None,
            }
        })
        .next()
        .context("no nameserver line in /etc/resolv.conf")
}

/// Answer one query: cluster names from the mapping, anything else forwarded.
async fn answer(query: &[u8], entries: &Entries, upstream: IpAddr) -> Option<Vec<u8>> {
    let (name, qtype, qclass, question_end) = parse_question(query)?;
    if qclass != CLASS_IN {
        return Some(build_reply(query, question_end, RCODE_REFUSED, None));
    }
    let Some(service) = cluster_name(&name) else {
        return forward(query, upstream).await;
    };
    if qtype != TYPE_A && qtype != TYPE_ANY {
        // AAAA and the rest: a Service has only an A record. NOERROR with no
        // answers (not NXDOMAIN) tells the client the name exists and makes a
        // client that asked for AAAA fall back to A.
        return Some(build_reply(query, question_end, RCODE_NOERROR, None));
    }
    let ip = entries
        .read()
        .unwrap()
        .get(service)
        .and_then(|s| s.parse::<Ipv4Addr>().ok());
    Some(match ip {
        Some(ip) => build_reply(query, question_end, RCODE_NOERROR, Some(ip)),
        None => build_reply(query, question_end, RCODE_NXDOMAIN, None),
    })
}

/// The Service a name inside the cluster suffix names: `web.roddare` →
/// `Some("web")`. A name outside the suffix (or with more than one label
/// under it, which no Service has) is not ours and gets forwarded.
fn cluster_name(name: &str) -> Option<&str> {
    let service = name.strip_suffix(&format!(".{DOMAIN}"))?;
    if service.is_empty() || service.contains('.') {
        return None;
    }
    Some(service)
}

/// Parse the question section of a query: `(lowercased name, qtype, qclass,
/// offset just past the question)`. Compression pointers are followed even
/// though queries rarely use them; a malformed packet yields `None` and the
/// query is dropped.
fn parse_question(packet: &[u8]) -> Option<(String, u16, u16, usize)> {
    if packet.len() < 12 {
        return None;
    }
    let mut pos = 12;
    let mut labels: Vec<String> = Vec::new();
    let mut end: Option<usize> = None;
    let mut jumps = 0;
    loop {
        let len = *packet.get(pos)?;
        if len == 0 {
            pos += 1;
            end.get_or_insert(pos);
            break;
        }
        if len & 0xC0 == 0xC0 {
            let low = *packet.get(pos + 1)?;
            end.get_or_insert(pos + 2);
            pos = (((len & 0x3F) as usize) << 8) | low as usize;
            jumps += 1;
            if jumps > 8 {
                return None;
            }
            continue;
        }
        if len & 0xC0 != 0 {
            return None;
        }
        let label = packet.get(pos + 1..pos + 1 + len as usize)?;
        labels.push(String::from_utf8_lossy(label).to_lowercase());
        pos += 1 + len as usize;
    }
    let end = end?;
    let qtype = u16::from_be_bytes([*packet.get(end)?, *packet.get(end + 1)?]);
    let qclass = u16::from_be_bytes([*packet.get(end + 2)?, *packet.get(end + 3)?]);
    Some((labels.join("."), qtype, qclass, end + 4))
}

/// Build a reply that echoes the question and carries at most one A record.
/// The answer name is a compression pointer to the question name at offset 12,
/// which is where the echoed question always starts.
fn build_reply(query: &[u8], question_end: usize, rcode: u8, answer: Option<Ipv4Addr>) -> Vec<u8> {
    let mut out = Vec::with_capacity(question_end + 16);
    out.push(query[0]);
    out.push(query[1]);
    // QR=1, AA=1 (we are authoritative for the cluster suffix), opcode and RD
    // echoed from the query.
    out.push(0x80 | 0x04 | (query[2] & 0x79));
    // RA=1: we do answer recursive queries, if only by forwarding.
    out.push(0x80 | (rcode & 0x0F));
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    out.extend_from_slice(&(answer.is_some() as u16).to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    out.extend_from_slice(&query[12..question_end]);
    if let Some(ip) = answer {
        out.extend_from_slice(&[0xC0, 0x0C]);
        out.extend_from_slice(&TYPE_A.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out.extend_from_slice(&TTL_SECS.to_be_bytes());
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&ip.octets());
    }
    out
}

/// Relay a query to the Machine's resolver and return its reply unchanged.
async fn forward(query: &[u8], upstream: IpAddr) -> Option<Vec<u8>> {
    let local: SocketAddr = if upstream.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    let socket = tokio::net::UdpSocket::bind(local).await.ok()?;
    socket
        .send_to(query, SocketAddr::new(upstream, 53))
        .await
        .ok()?;
    let mut buf = vec![0u8; 4096];
    let len = tokio::time::timeout(Duration::from_secs(5), socket.recv(&mut buf))
        .await
        .ok()?
        .ok()?;
    Some(buf[..len].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut pkt = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            pkt.push(label.len() as u8);
            pkt.extend_from_slice(label.as_bytes());
        }
        pkt.push(0);
        pkt.extend_from_slice(&qtype.to_be_bytes());
        pkt.extend_from_slice(&CLASS_IN.to_be_bytes());
        pkt
    }

    fn entries(pairs: &[(&str, &str)]) -> Entries {
        Arc::new(RwLock::new(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        ))
    }

    #[test]
    fn parses_the_question_section() {
        let pkt = query("Web.Roddare", TYPE_A);
        let (name, qtype, qclass, end) = parse_question(&pkt).unwrap();
        assert_eq!(name, "web.roddare");
        assert_eq!(qtype, TYPE_A);
        assert_eq!(qclass, CLASS_IN);
        assert_eq!(end, pkt.len());
    }

    #[test]
    fn a_query_for_a_known_service_gets_its_bridge_ip() {
        let entries = entries(&[("web", "10.1.0.2")]);
        let q = query("web.roddare", TYPE_A);
        let reply = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(answer(&q, &entries, "127.0.0.1".parse().unwrap()))
            .unwrap();
        // Same transaction id, QR + AA + RA set, NOERROR, one answer.
        assert_eq!(&reply[0..2], &[0x12, 0x34]);
        assert_eq!(reply[2] & 0x84, 0x84);
        assert_eq!(reply[3], 0x80 | RCODE_NOERROR);
        assert_eq!(u16::from_be_bytes([reply[6], reply[7]]), 1);
        // Answer is the question name (pointer), A, IN, TTL, 4 bytes, the IP.
        assert_eq!(reply.len(), q.len() + 16);
        assert_eq!(&reply[q.len()..q.len() + 2], &[0xC0, 0x0C]);
        assert_eq!(&reply[q.len() + 12..], &[10, 1, 0, 2]);
    }

    #[test]
    fn an_unknown_service_is_nxdomain() {
        let entries = entries(&[("web", "10.1.0.2")]);
        let q = query("api.roddare", TYPE_A);
        let reply = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(answer(&q, &entries, "127.0.0.1".parse().unwrap()))
            .unwrap();
        assert_eq!(reply[3] & 0x0F, RCODE_NXDOMAIN);
        assert_eq!(u16::from_be_bytes([reply[6], reply[7]]), 0);
    }

    #[test]
    fn aaaa_is_an_empty_noerror_so_clients_fall_back_to_a() {
        let entries = entries(&[("web", "10.1.0.2")]);
        let q = query("web.roddare", 28); // AAAA
        let reply = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(answer(&q, &entries, "127.0.0.1".parse().unwrap()))
            .unwrap();
        assert_eq!(reply[3] & 0x0F, RCODE_NOERROR);
        assert_eq!(u16::from_be_bytes([reply[6], reply[7]]), 0);
    }

    #[test]
    fn only_single_label_names_under_the_suffix_are_cluster_names() {
        assert_eq!(cluster_name("web.roddare"), Some("web"));
        assert_eq!(cluster_name("roddare"), None);
        assert_eq!(cluster_name("web.example.com"), None);
        assert_eq!(cluster_name(".roddare"), None);
        assert_eq!(cluster_name("a.b.roddare"), None);
    }

    #[test]
    fn malformed_packets_are_dropped_not_panicked_on() {
        assert!(parse_question(&[]).is_none());
        assert!(parse_question(&[0u8; 11]).is_none());
        // Truncated question name.
        let mut pkt = query("web.roddare", TYPE_A);
        pkt.truncate(15);
        assert!(parse_question(&pkt).is_none());
    }
}
