//! The DNS wire subset roddare speaks: build a query, read names (following
//! compression pointers), read the question section and the answer records,
//! and parse `/etc/resolv.conf` nameservers.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const HEADER_LEN: usize = 12;

const TC_BIT: u8 = 0x02;
const RCODE_MASK: u8 = 0x0f;
const LABEL_LENGTH_MASK: u8 = 0xc0;
const LABEL_POINTER: u8 = 0xc0;
const POINTER_OFFSET_MASK: u8 = 0x3f;

pub const TYPE_A: u16 = 1;
pub const TYPE_NS: u16 = 2;
pub const TYPE_TXT: u16 = 16;
pub const TYPE_AAAA: u16 = 28;
pub const TYPE_ANY: u16 = 255;
pub const CLASS_IN: u16 = 1;

/// One query packet with one question and no records. The recursion-desired
/// bit is set so recursive resolvers answer it.
pub fn build_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut packet = Vec::with_capacity(64);
    packet.extend_from_slice(&id.to_be_bytes());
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

/// Whether a response has the truncated (TC) bit set.
pub fn is_truncated(buf: &[u8]) -> bool {
    buf.get(2).is_some_and(|byte| byte & TC_BIT != 0)
}

/// Where the name at `pos` ends: labels are length-prefixed and a compression
/// pointer (two bytes) ends it.
pub fn skip_name(buf: &[u8], mut pos: usize) -> Option<usize> {
    loop {
        let len = *buf.get(pos)?;
        if len == 0 {
            return Some(pos + 1);
        }
        if len & LABEL_LENGTH_MASK == LABEL_POINTER {
            return Some(pos + 2);
        }
        if len & LABEL_LENGTH_MASK != 0 {
            return None;
        }
        pos += 1 + len as usize;
    }
}

/// The name at `pos`, following compression pointers, and the position just
/// past it.
pub fn read_name(buf: &[u8], pos: usize) -> Option<(String, usize)> {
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
pub fn parse_question(packet: &[u8]) -> Option<(String, u16, u16, usize)> {
    if packet.len() < HEADER_LEN {
        return None;
    }
    let (name, end) = read_name(packet, HEADER_LEN)?;
    let qtype = u16::from_be_bytes([*packet.get(end)?, *packet.get(end + 1)?]);
    let qclass = u16::from_be_bytes([*packet.get(end + 2)?, *packet.get(end + 3)?]);
    Some((name.to_lowercase(), qtype, qclass, end + 4))
}

/// One answer record: its type and where its data sits in the response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answer {
    pub rtype: u16,
    pub offset: usize,
    pub len: usize,
}

/// The answer records of a response. Non-success rcodes (NXDOMAIN and
/// friends) simply have no records, which is not an error here.
pub fn answers(buf: &[u8]) -> Option<Vec<Answer>> {
    if buf.len() < HEADER_LEN {
        return None;
    }
    if buf[3] & RCODE_MASK != 0 {
        return Some(Vec::new());
    }
    let questions = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let answer_count = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let mut pos = HEADER_LEN;
    for _ in 0..questions {
        pos = skip_name(buf, pos)? + 4;
    }
    let mut answers = Vec::new();
    for _ in 0..answer_count {
        pos = skip_name(buf, pos)?;
        let record = buf.get(pos..pos + 10)?;
        let rtype = u16::from_be_bytes([record[0], record[1]]);
        let len = u16::from_be_bytes([record[8], record[9]]) as usize;
        let offset = pos + 10;
        if offset + len > buf.len() {
            return None;
        }
        answers.push(Answer { rtype, offset, len });
        pos = offset + len;
    }
    Some(answers)
}

/// The TXT strings a response carries.
pub fn txt_values(buf: &[u8]) -> Option<Vec<String>> {
    let answers = answers(buf)?;
    Some(
        answers
            .into_iter()
            .filter(|answer| answer.rtype == TYPE_TXT)
            .map(|answer| txt_string(&buf[answer.offset..answer.offset + answer.len]))
            .collect(),
    )
}

/// The names of a response's records of one type (NS, for the zone lookup).
pub fn names(buf: &[u8], rtype: u16) -> Option<Vec<String>> {
    let mut names = Vec::new();
    for answer in answers(buf)? {
        if answer.rtype == rtype {
            let (name, _) = read_name(buf, answer.offset)?;
            names.push(name);
        }
    }
    Some(names)
}

/// An A or AAAA record's address bytes.
pub fn ip_from(data: &[u8]) -> Option<IpAddr> {
    match data.len() {
        4 => Some(IpAddr::V4(Ipv4Addr::new(
            data[0], data[1], data[2], data[3],
        ))),
        16 => {
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(data);
            Some(IpAddr::V6(Ipv6Addr::from(bytes)))
        }
        _ => None,
    }
}

/// TXT data is one or more length-prefixed strings; concatenate them.
pub fn txt_string(data: &[u8]) -> String {
    let mut text = String::new();
    let mut i = 0;
    while i < data.len() {
        let len = data[i] as usize;
        let end = (i + 1 + len).min(data.len());
        text.push_str(&String::from_utf8_lossy(&data[i + 1..end]));
        i = end;
    }
    text
}

/// The `nameserver` lines of a resolv.conf, as address:53 sockets.
pub fn resolvers_from_conf(resolv_conf: &str) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    for line in resolv_conf.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() != Some("nameserver") {
            continue;
        }
        let Some(addr) = fields.next() else { continue };
        if let Ok(ip) = addr.parse::<IpAddr>() {
            servers.push(SocketAddr::new(ip, 53));
        }
    }
    servers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_has_the_expected_shape() {
        let pkt = build_query(0x1234, "Web.Roddare", TYPE_A);
        let (name, qtype, qclass, end) = parse_question(&pkt).unwrap();
        assert_eq!(name, "web.roddare");
        assert_eq!(qtype, TYPE_A);
        assert_eq!(qclass, CLASS_IN);
        assert_eq!(end, pkt.len());
    }

    #[test]
    fn malformed_packets_yield_none() {
        assert!(parse_question(&[]).is_none());
        assert!(parse_question(&[0u8; 11]).is_none());
        let mut pkt = build_query(1, "web.roddare", TYPE_A);
        pkt.truncate(15);
        assert!(parse_question(&pkt).is_none());
    }

    #[test]
    fn resolvers_become_port_53_sockets() {
        let conf =
            "search roddare\nnameserver 10.1.0.1\nnameserver 2001:db8::1\n# nameserver 8.8.8.8\n";
        assert_eq!(
            resolvers_from_conf(conf),
            vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 1, 0, 1)), 53),
                SocketAddr::new(IpAddr::V6("2001:db8::1".parse::<Ipv6Addr>().unwrap()), 53),
            ]
        );
    }
}
