//! The in-Machine DNS responder: answers `*.roddare` A and AAAA queries from
//! the Coordinator's cluster mapping and forwards everything else to the
//! Machine's own resolver (ADR 0005, ADR 0013).
//!
//! This is *mechanism*: it answers "what addresses does this Service name have
//! on this Machine right now", never "should this Service exist" — the mapping
//! arrives from the Coordinator on the heartbeat. It runs as a task inside the
//! Keeper and binds the bridge gateways (`10.<index>.0.1:53` and
//! `fe00:<index>::1:53`), so one socket per family serves every Instance on the
//! Machine through the default gateway the Instances already have. No separate
//! daemon, no socket, no IPC.
//!
//! Hand-rolled rather than pulling in a DNS library: the subset is small (A and
//! AAAA answers for one suffix, everything else relayed byte-for-byte), and a
//! reply is a fixed 12-byte header + the question + at most two address
//! records. Both UDP and TCP are served on port 53: a truncated upstream UDP
//! reply is relayed with TC set, and the client's TCP retry is answered from
//! the upstream over TCP (address lookups for the cluster never truncate).

use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

/// The suffix every Service name resolves under. Instances get
/// `search roddare` in their resolv.conf, so a bare Service name works too.
pub const DOMAIN: &str = "roddare";

pub const PORT: u16 = 53;

/// How long a client may cache a cluster answer. Short because the mapping
/// changes with every heartbeat (an Instance replaced gets a new address).
const TTL_SECS: u32 = 5;

const HEADER_LEN: usize = 12;
const LABEL_LENGTH_MASK: u8 = 0xc0;
const LABEL_POINTER: u8 = 0xc0;
const POINTER_OFFSET_MASK: u8 = 0x3f;

const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;

const RCODE_NOERROR: u8 = 0;
const RCODE_NXDOMAIN: u8 = 3;
const RCODE_REFUSED: u8 = 5;

/// One Service's cluster DNS addresses: IPv4 always, IPv6 on a dual-stack
/// Machine (ADR 0013).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub ipv4: Ipv4Addr,
    pub ipv6: Option<Ipv6Addr>,
}

/// The live view of the cluster DNS mapping: Service name → Instance bridge
/// addresses. Written by the heartbeat task, read by the responder; a plain
/// `RwLock` because the reader must answer synchronously inside a packet
/// handler.
pub type Entries = Arc<RwLock<BTreeMap<String, Entry>>>;

/// Serve DNS on `bind:53` over UDP and TCP until the task is cancelled.
///
/// The upstream for non-cluster names is re-read from this Machine's
/// `/etc/resolv.conf` as queries arrive, so a resolver change is picked up
/// without restarting the Keeper. If the file is temporarily unreadable, the
/// last good upstream (the one read at start) is used.
pub async fn serve(bind: IpAddr, entries: Entries) -> Result<()> {
    let upstream = read_upstream()?;
    let addr = SocketAddr::new(bind, PORT);
    let udp = UdpSocket::bind(addr)
        .await
        .with_context(|| format!("binding DNS UDP on {addr} (does this process run as root?)"))?;
    let tcp = TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding DNS TCP on {addr} (does this process run as root?)"))?;
    eprintln!("roddare: DNS responder on {addr} (UDP and TCP, upstream {upstream})");

    tokio::try_join!(
        serve_udp(udp, entries.clone(), upstream),
        serve_tcp(tcp, entries, upstream)
    )?;
    Ok(())
}

async fn serve_udp(socket: UdpSocket, entries: Entries, fallback_upstream: IpAddr) -> Result<()> {
    let socket = Arc::new(socket);
    let mut buf = vec![0u8; 4096];
    loop {
        let (len, from) = socket.recv_from(&mut buf).await?;
        let query = buf[..len].to_vec();
        let socket = socket.clone();
        let entries = entries.clone();
        // One task per query: a slow upstream must not stall cluster lookups.
        tokio::spawn(async move {
            let upstream = read_upstream().unwrap_or(fallback_upstream);
            if let Some(reply) = answer(&query, &entries, upstream).await {
                let _ = socket.send_to(&reply, from).await;
            }
        });
    }
}

async fn serve_tcp(
    listener: TcpListener,
    entries: Entries,
    fallback_upstream: IpAddr,
) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let entries = entries.clone();
        tokio::spawn(async move {
            let upstream = read_upstream().unwrap_or(fallback_upstream);
            let _ = handle_tcp(stream, &entries, upstream).await;
        });
    }
}

async fn handle_tcp(mut stream: TcpStream, entries: &Entries, upstream: IpAddr) -> Option<()> {
    loop {
        let mut len_buf = [0u8; 2];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut len_buf))
            .await
            .ok()?
            .ok()?;
        let len = u16::from_be_bytes(len_buf) as usize;
        let mut query = vec![0u8; len];
        tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut query))
            .await
            .ok()?
            .ok()?;
        let reply = answer_tcp(&query, entries, upstream).await?;
        let reply_len = u16::try_from(reply.len()).ok()?;
        tokio::time::timeout(Duration::from_secs(5), async {
            stream.write_all(&reply_len.to_be_bytes()).await?;
            stream.write_all(&reply).await?;
            stream.flush().await
        })
        .await
        .ok()?
        .ok()?;
    }
}

/// The Machine's resolver from `/etc/resolv.conf`: the first `nameserver`.
fn read_upstream() -> Result<IpAddr> {
    let text = std::fs::read_to_string("/etc/resolv.conf")
        .context("reading /etc/resolv.conf for the upstream resolver")?;
    first_nameserver(&text).context("no nameserver line in /etc/resolv.conf")
}

/// The first `nameserver` line of a resolv.conf that holds an IP address.
fn first_nameserver(resolv_conf: &str) -> Option<IpAddr> {
    resolv_conf.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("nameserver") {
            return None;
        }
        fields.next()?.parse().ok()
    })
}

#[derive(Clone, Copy)]
enum Transport {
    Udp,
    Tcp,
}

/// Answer one UDP query: cluster names from the mapping, anything else
/// forwarded over UDP.
async fn answer(query: &[u8], entries: &Entries, upstream: IpAddr) -> Option<Vec<u8>> {
    answer_with(query, entries, upstream, Transport::Udp).await
}

/// Answer one TCP query: cluster names from the mapping, anything else
/// forwarded to the upstream over TCP (falling back to UDP if TCP is
/// unreachable).
async fn answer_tcp(query: &[u8], entries: &Entries, upstream: IpAddr) -> Option<Vec<u8>> {
    answer_with(query, entries, upstream, Transport::Tcp).await
}

async fn answer_with(
    query: &[u8],
    entries: &Entries,
    upstream: IpAddr,
    transport: Transport,
) -> Option<Vec<u8>> {
    let (name, qtype, qclass, question_end) = parse_question(query)?;
    if qclass != CLASS_IN {
        return Some(build_reply(query, question_end, RCODE_REFUSED, &[]));
    }
    let Some(service) = cluster_name(&name) else {
        return match transport {
            Transport::Udp => forward(query, upstream).await,
            Transport::Tcp => {
                let upstream = SocketAddr::new(upstream, 53);
                match forward_tcp(query, upstream).await {
                    Some(reply) => Some(reply),
                    None => forward_udp(query, upstream).await,
                }
            }
        };
    };
    let entry = entries.read().unwrap().get(service).copied();
    let Some(entry) = entry else {
        return Some(build_reply(query, question_end, RCODE_NXDOMAIN, &[]));
    };
    let answers: Vec<AnswerRecord> = match qtype {
        TYPE_A => vec![AnswerRecord::A(entry.ipv4)],
        // An IPv4-only Service exists but has no AAAA: NOERROR with no answers
        // tells the client the name exists and makes it fall back to A.
        TYPE_AAAA => entry.ipv6.into_iter().map(AnswerRecord::Aaaa).collect(),
        TYPE_ANY => {
            let mut records = vec![AnswerRecord::A(entry.ipv4)];
            if let Some(ipv6) = entry.ipv6 {
                records.push(AnswerRecord::Aaaa(ipv6));
            }
            records
        }
        _ => Vec::new(),
    };
    Some(build_reply(query, question_end, RCODE_NOERROR, &answers))
}

/// The name at `pos`, following compression pointers, and the position just
/// past it.
fn read_name(buf: &[u8], pos: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut pos = pos;
    let mut end = None;
    let mut jumps = 0;
    loop {
        let len = *buf.get(pos)?;
        if len == 0 {
            return Some((labels.join("."), end.unwrap_or(pos + 1)));
        }
        if len & LABEL_LENGTH_MASK == LABEL_POINTER {
            let low = *buf.get(pos + 1)?;
            let pointer = (((len & POINTER_OFFSET_MASK) as usize) << 8) | low as usize;
            end.get_or_insert(pos + 2);
            jumps += 1;
            if jumps > 16 {
                return None;
            }
            pos = pointer;
            continue;
        }
        if len & LABEL_LENGTH_MASK != 0 {
            return None;
        }
        let label = buf.get(pos + 1..pos + 1 + len as usize)?;
        labels.push(String::from_utf8_lossy(label).to_string());
        pos += 1 + len as usize;
    }
}

/// Parse the question section of a query: `(lowercased name, qtype, qclass,
/// offset just past the question)`. A malformed packet yields `None`.
fn parse_question(packet: &[u8]) -> Option<(String, u16, u16, usize)> {
    if packet.len() < HEADER_LEN {
        return None;
    }
    let (name, end) = read_name(packet, HEADER_LEN)?;
    let qtype = u16::from_be_bytes([*packet.get(end)?, *packet.get(end + 1)?]);
    let qclass = u16::from_be_bytes([*packet.get(end + 2)?, *packet.get(end + 3)?]);
    Some((name.to_lowercase(), qtype, qclass, end + 4))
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

enum AnswerRecord {
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
}

/// Build a reply that echoes the question and carries the given address
/// records. The answer name is a compression pointer to the question name at
/// offset 12, which is where the echoed question always starts.
fn build_reply(query: &[u8], question_end: usize, rcode: u8, answers: &[AnswerRecord]) -> Vec<u8> {
    let mut out = Vec::with_capacity(question_end + answers.len() * 28);
    out.push(query[0]);
    out.push(query[1]);
    // QR=1, AA=1 (we are authoritative for the cluster suffix), opcode and RD
    // echoed from the query.
    out.push(0x80 | 0x04 | (query[2] & 0x79));
    // RA=1: we do answer recursive queries, if only by forwarding.
    out.push(0x80 | (rcode & 0x0F));
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    out.extend_from_slice(&(answers.len() as u16).to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    out.extend_from_slice(&query[12..question_end]);
    for answer in answers {
        out.extend_from_slice(&[0xC0, 0x0C]);
        match answer {
            AnswerRecord::A(ipv4) => {
                out.extend_from_slice(&TYPE_A.to_be_bytes());
                out.extend_from_slice(&CLASS_IN.to_be_bytes());
                out.extend_from_slice(&TTL_SECS.to_be_bytes());
                out.extend_from_slice(&4u16.to_be_bytes());
                out.extend_from_slice(&ipv4.octets());
            }
            AnswerRecord::Aaaa(ipv6) => {
                out.extend_from_slice(&TYPE_AAAA.to_be_bytes());
                out.extend_from_slice(&CLASS_IN.to_be_bytes());
                out.extend_from_slice(&TTL_SECS.to_be_bytes());
                out.extend_from_slice(&16u16.to_be_bytes());
                out.extend_from_slice(&ipv6.octets());
            }
        }
    }
    out
}

/// Relay a query to the Machine's resolver over UDP and return its reply
/// unchanged (including a truncated reply, so the client retries over TCP).
async fn forward(query: &[u8], upstream: IpAddr) -> Option<Vec<u8>> {
    forward_udp(query, SocketAddr::new(upstream, 53)).await
}

async fn forward_udp(query: &[u8], upstream: SocketAddr) -> Option<Vec<u8>> {
    let local: SocketAddr = if upstream.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    let socket = UdpSocket::bind(local).await.ok()?;
    socket.send_to(query, upstream).await.ok()?;
    let mut buf = vec![0u8; 4096];
    let len = tokio::time::timeout(Duration::from_secs(5), socket.recv(&mut buf))
        .await
        .ok()?
        .ok()?;
    Some(buf[..len].to_vec())
}

/// Relay a query to the Machine's resolver over TCP (length-prefixed, as DNS
/// over TCP requires) and return its reply unchanged.
async fn forward_tcp(query: &[u8], upstream: SocketAddr) -> Option<Vec<u8>> {
    let query_len = u16::try_from(query.len()).ok()?;
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(upstream).await.ok()?;
        stream.write_all(&query_len.to_be_bytes()).await.ok()?;
        stream.write_all(query).await.ok()?;
        stream.flush().await.ok()?;
        let mut len_buf = [0u8; 2];
        stream.read_exact(&mut len_buf).await.ok()?;
        let len = u16::from_be_bytes(len_buf) as usize;
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).await.ok()?;
        Some(buf)
    })
    .await
    .ok()?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One query packet with one question and no records. The recursion-desired
    /// bit is set so recursive resolvers answer it.
    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut packet = Vec::with_capacity(64);
        packet.extend_from_slice(&0x1234u16.to_be_bytes());
        packet.extend_from_slice(&0x0100u16.to_be_bytes()); // recursion desired
        packet.extend_from_slice(&1u16.to_be_bytes()); // one question
        packet.extend_from_slice(&[0; 6]); // no answers, authority or additional
        for label in name.trim_end_matches('.').split('.') {
            packet.push(label.len() as u8);
            packet.extend_from_slice(label.as_bytes());
        }
        packet.push(0);
        packet.extend_from_slice(&qtype.to_be_bytes());
        packet.extend_from_slice(&CLASS_IN.to_be_bytes());
        packet
    }

    fn entries(pairs: &[(&str, &str, Option<&str>)]) -> Entries {
        Arc::new(RwLock::new(
            pairs
                .iter()
                .map(|(k, v4, v6)| {
                    (
                        k.to_string(),
                        Entry {
                            ipv4: v4.parse().unwrap(),
                            ipv6: v6.map(|s| s.parse().unwrap()),
                        },
                    )
                })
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
    fn a_query_for_a_known_service_gets_its_bridge_ipv4() {
        let entries = entries(&[("web", "10.1.0.2", None)]);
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
        let entries = entries(&[("web", "10.1.0.2", None)]);
        let q = query("api.roddare", TYPE_A);
        let reply = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(answer(&q, &entries, "127.0.0.1".parse().unwrap()))
            .unwrap();
        assert_eq!(reply[3] & 0x0F, RCODE_NXDOMAIN);
        assert_eq!(u16::from_be_bytes([reply[6], reply[7]]), 0);
    }

    #[test]
    fn aaaa_is_an_empty_noerror_when_the_service_has_no_ipv6() {
        let entries = entries(&[("web", "10.1.0.2", None)]);
        let q = query("web.roddare", TYPE_AAAA);
        let reply = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(answer(&q, &entries, "127.0.0.1".parse().unwrap()))
            .unwrap();
        assert_eq!(reply[3] & 0x0F, RCODE_NOERROR);
        assert_eq!(u16::from_be_bytes([reply[6], reply[7]]), 0);
    }

    #[test]
    fn aaaa_returns_the_instance_ipv6_address_when_present() {
        let entries = entries(&[("web", "10.1.0.2", Some("fe00:1::2"))]);
        let q = query("web.roddare", TYPE_AAAA);
        let reply = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(answer(&q, &entries, "127.0.0.1".parse().unwrap()))
            .unwrap();
        assert_eq!(reply[3] & 0x0F, RCODE_NOERROR);
        assert_eq!(u16::from_be_bytes([reply[6], reply[7]]), 1);
        // Pointer, AAAA type, IN, TTL, 16 bytes, the address.
        assert_eq!(reply.len(), q.len() + 28);
        assert_eq!(&reply[q.len()..q.len() + 2], &[0xC0, 0x0C]);
        assert_eq!(&reply[q.len() + 2..q.len() + 4], &TYPE_AAAA.to_be_bytes());
        let expected = "fe00:1::2".parse::<Ipv6Addr>().unwrap().octets();
        assert_eq!(&reply[reply.len() - 16..], &expected);
    }

    #[test]
    fn any_query_returns_both_families() {
        let entries = entries(&[("web", "10.1.0.2", Some("fe00:1::2"))]);
        let q = query("web.roddare", TYPE_ANY);
        let reply = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(answer(&q, &entries, "127.0.0.1".parse().unwrap()))
            .unwrap();
        assert_eq!(u16::from_be_bytes([reply[6], reply[7]]), 2);
        assert_eq!(reply.len(), q.len() + 16 + 28);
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
    fn the_upstream_is_the_first_usable_nameserver() {
        let conf = "search lan\n# nameserver 8.8.8.8\nnameserver nonsense\n\
                    nameserver 2001:db8::1\nnameserver 10.1.0.1\n";
        assert_eq!(first_nameserver(conf), Some("2001:db8::1".parse().unwrap()));
        assert_eq!(first_nameserver("search lan\n"), None);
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

    #[test]
    fn tcp_answers_cluster_queries_with_the_same_reply() {
        let entries = entries(&[("web", "10.1.0.2", Some("fe00:1::2"))]);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                handle_tcp(stream, &entries, "127.0.0.1".parse().unwrap()).await
            });
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let q = query("web.roddare", TYPE_A);
            stream
                .write_all(&(q.len() as u16).to_be_bytes())
                .await
                .unwrap();
            stream.write_all(&q).await.unwrap();
            let mut len_buf = [0u8; 2];
            stream.read_exact(&mut len_buf).await.unwrap();
            let mut reply = vec![0u8; u16::from_be_bytes(len_buf) as usize];
            stream.read_exact(&mut reply).await.unwrap();
            assert_eq!(reply[3] & 0x0f, RCODE_NOERROR);
            assert_eq!(&reply[reply.len() - 4..], &[10, 1, 0, 2]);
            drop(stream);
            assert!(server.await.unwrap().is_none());
        });
    }

    #[test]
    fn tcp_forwards_to_the_upstream_with_length_prefixes() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let upstream = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut len_buf = [0u8; 2];
                stream.read_exact(&mut len_buf).await.unwrap();
                let mut q = vec![0u8; u16::from_be_bytes(len_buf) as usize];
                stream.read_exact(&mut q).await.unwrap();
                let reply = build_reply(
                    &q,
                    q.len(),
                    RCODE_NOERROR,
                    &[AnswerRecord::A(Ipv4Addr::new(203, 0, 113, 7))],
                );
                stream
                    .write_all(&(reply.len() as u16).to_be_bytes())
                    .await
                    .unwrap();
                stream.write_all(&reply).await.unwrap();
                q
            });
            let q = query("example.com", TYPE_A);
            let reply = forward_tcp(&q, addr).await.unwrap();
            assert_eq!(upstream.await.unwrap(), q);
            assert_eq!(&reply[reply.len() - 4..], &[203, 0, 113, 7]);
        });
    }

    #[test]
    fn udp_forwards_a_truncated_reply_unchanged() {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = server.local_addr().unwrap();
            let q = query("large.example.com", TYPE_A);
            let q_copy = q.clone();
            let responder = tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let (len, from) = server.recv_from(&mut buf).await.unwrap();
                assert_eq!(&buf[..len], &q_copy);
                let mut reply = buf[..len].to_vec();
                reply[2] |= 0x02; // TC
                server.send_to(&reply, from).await.unwrap();
            });
            let reply = forward_udp(&q, addr).await.unwrap();
            responder.await.unwrap();
            assert!(reply[2] & 0x02 != 0, "TC is relayed");
        });
    }
}
