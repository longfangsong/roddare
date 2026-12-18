//! DNS-01 propagation check: wait until the CA's own view of the zone has the
//! TXT record before asking it to validate.
//!
//! The check is its own module with a `Resolver` seam so the behaviour can be
//! tested at the `TxtPropagation` interface with a fake resolver instead of a
//! real `/etc/resolv.conf` and UDP port 53.

use anyhow::{Context, Result, bail};
use roddare_wire::dns::{self, TYPE_A, TYPE_AAAA, TYPE_NS, TYPE_TXT};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

const DNS_PROPAGATION_TIMEOUT: Duration = Duration::from_secs(120);
const DNS_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DNS_QUERY_TIMEOUT: Duration = Duration::from_secs(3);
const FIRST_TXID: u16 = 0x2d21;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Where DNS queries go: recursive lookups (NS discovery) and direct queries to
/// a zone's authoritative nameservers.
pub trait Resolver: Send + Sync {
    fn recursive_query<'a>(&'a self, name: &'a str, qtype: u16) -> BoxFuture<'a, Result<Vec<u8>>>;
    fn authoritative_query<'a>(
        &'a self,
        server: IpAddr,
        name: &'a str,
        qtype: u16,
    ) -> BoxFuture<'a, Result<Vec<u8>>>;
}

/// The real resolver: `/etc/resolv.conf` for recursive queries, UDP port 53
/// for everything.
pub struct SystemResolver {
    recursive: Vec<SocketAddr>,
}

impl SystemResolver {
    pub fn from_system() -> Self {
        let text = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
        Self::from_resolv_conf(&text)
    }

    pub fn from_resolv_conf(text: &str) -> Self {
        SystemResolver {
            recursive: dns::resolvers_from_conf(text),
        }
    }
}

impl Resolver for SystemResolver {
    fn recursive_query<'a>(&'a self, name: &'a str, qtype: u16) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(async move {
            if self.recursive.is_empty() {
                bail!("no nameserver in /etc/resolv.conf");
            }
            let mut last_err = None;
            for server in &self.recursive {
                match query_udp(*server, name, qtype).await {
                    Ok(buf) => return Ok(buf),
                    Err(e) => last_err = Some(e),
                }
            }
            Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no nameserver answered")))
        })
    }

    fn authoritative_query<'a>(
        &'a self,
        server: IpAddr,
        name: &'a str,
        qtype: u16,
    ) -> BoxFuture<'a, Result<Vec<u8>>> {
        Box::pin(query_udp(SocketAddr::new(server, 53), name, qtype))
    }
}

static NEXT_TXID: AtomicU16 = AtomicU16::new(FIRST_TXID);

async fn query_udp(server: SocketAddr, name: &str, qtype: u16) -> Result<Vec<u8>> {
    let socket = tokio::net::UdpSocket::bind(match server {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    })
    .await
    .context("binding a socket for the DNS-01 check")?;
    let txid = NEXT_TXID.fetch_add(1, Ordering::Relaxed);
    socket
        .send_to(&dns::build_query(txid, name, qtype), server)
        .await
        .with_context(|| format!("asking {server} for {name}"))?;
    let mut buf = vec![0u8; 4096];
    let len = tokio::time::timeout(DNS_QUERY_TIMEOUT, socket.recv(&mut buf))
        .await
        .with_context(|| format!("waiting for the answer from {server}"))??;
    buf.truncate(len);
    if dns::is_truncated(&buf) {
        bail!("truncated DNS answer from {server} for {name}");
    }
    Ok(buf)
}

/// Poll a zone's authoritative nameservers until `value` is served as the TXT
/// record at `record_name`. Returns whether the record showed up before the
/// timeout.
pub struct TxtPropagation<R: Resolver> {
    resolver: R,
    timeout: Duration,
    interval: Duration,
}

impl<R: Resolver> TxtPropagation<R> {
    pub fn new(resolver: R) -> Self {
        TxtPropagation {
            resolver,
            timeout: DNS_PROPAGATION_TIMEOUT,
            interval: DNS_POLL_INTERVAL,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    pub async fn wait_for_txt(&self, record_name: &str, value: &str) -> bool {
        let servers = self.authoritative_servers(record_name).await;
        if servers.is_empty() {
            return false;
        }
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            for server in &servers {
                if let Ok(buf) = self
                    .resolver
                    .authoritative_query(*server, record_name, TYPE_TXT)
                    .await
                    && let Some(values) = dns::txt_values(&buf)
                    && values.iter().any(|v| v == value)
                {
                    return true;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(self.interval).await;
        }
    }

    /// The addresses of the nameservers serving `name`'s zone: walk up its
    /// labels until a zone answers with NS records, then resolve those names.
    async fn authoritative_servers(&self, name: &str) -> Vec<IpAddr> {
        let labels: Vec<&str> = name.trim_end_matches('.').split('.').collect();
        for start in 1..labels.len() {
            let zone = labels[start..].join(".");
            let Ok(buf) = self.resolver.recursive_query(&zone, TYPE_NS).await else {
                continue;
            };
            let mut servers = Vec::new();
            for ns in dns::names(&buf, TYPE_NS).unwrap_or_default() {
                for qtype in [TYPE_A, TYPE_AAAA] {
                    let Ok(buf) = self.resolver.recursive_query(&ns, qtype).await else {
                        continue;
                    };
                    for answer in dns::answers(&buf).unwrap_or_default() {
                        if answer.rtype == qtype
                            && let Some(ip) =
                                dns::ip_from(&buf[answer.offset..answer.offset + answer.len])
                        {
                            servers.push(ip);
                        }
                    }
                }
            }
            if !servers.is_empty() {
                return servers;
            }
        }
        Vec::new()
    }
}

impl TxtPropagation<SystemResolver> {
    pub fn system() -> Self {
        TxtPropagation::new(SystemResolver::from_system())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A response for one question carrying one answer record: header,
    /// question, then the answer whose owner name is a compression pointer
    /// back to the question.
    fn response(question: &str, qtype: u16, rtype: u16, data: &[u8]) -> Vec<u8> {
        let mut buf = dns::build_query(0x2d21, question, qtype);
        buf[2] = 0x81; // response, recursion available
        buf[3] = 0x80;
        buf[7] = 1; // one answer
        buf.extend_from_slice(&[0xc0, 0x0c]); // pointer to the question name
        buf.extend_from_slice(&rtype.to_be_bytes());
        buf.extend_from_slice(&dns::CLASS_IN.to_be_bytes());
        buf.extend_from_slice(&[0; 4]); // TTL
        buf.extend_from_slice(&(data.len() as u16).to_be_bytes());
        buf.extend_from_slice(data);
        buf
    }

    fn txt(value: &str) -> Vec<u8> {
        let mut data = vec![value.len() as u8];
        data.extend_from_slice(value.as_bytes());
        data
    }

    struct FakeResolver {
        /// How many TXT queries return an empty answer before the value appears.
        empty_txt_polls: usize,
        txt_polls: Mutex<usize>,
    }

    impl FakeResolver {
        fn new(empty_txt_polls: usize) -> Self {
            FakeResolver {
                empty_txt_polls,
                txt_polls: Mutex::new(0),
            }
        }
    }

    impl Resolver for FakeResolver {
        fn recursive_query<'a>(
            &'a self,
            name: &'a str,
            qtype: u16,
        ) -> BoxFuture<'a, Result<Vec<u8>>> {
            Box::pin(async move {
                match (name, qtype) {
                    ("example.com", TYPE_NS) => {
                        let mut data = vec![2, b'n', b's'];
                        data.extend_from_slice(&[0xc0, 0x0c]);
                        Ok(response("example.com", TYPE_NS, TYPE_NS, &data))
                    }
                    ("ns.example.com", TYPE_A) => {
                        Ok(response("ns.example.com", TYPE_A, TYPE_A, &[192, 0, 2, 7]))
                    }
                    _ => bail!("unexpected recursive query {name} {qtype}"),
                }
            })
        }

        fn authoritative_query<'a>(
            &'a self,
            server: IpAddr,
            name: &'a str,
            qtype: u16,
        ) -> BoxFuture<'a, Result<Vec<u8>>> {
            Box::pin(async move {
                assert_eq!(server, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)));
                if qtype != TYPE_TXT {
                    bail!("unexpected authoritative query type {qtype}");
                }
                let mut polls = self.txt_polls.lock().unwrap();
                *polls += 1;
                if *polls <= self.empty_txt_polls {
                    let empty = response(name, TYPE_TXT, TYPE_TXT, &[]);
                    // A record with empty data: answers() sees it, txt_values
                    // returns "" which is not the value we are waiting for.
                    return Ok(empty);
                }
                Ok(response(name, TYPE_TXT, TYPE_TXT, &txt("value")))
            })
        }
    }

    #[tokio::test]
    async fn waits_until_the_txt_record_is_visible() {
        let propagation = TxtPropagation::new(FakeResolver::new(2))
            .with_timeout(Duration::from_secs(1))
            .with_interval(Duration::from_millis(5));
        assert!(
            propagation
                .wait_for_txt("_acme-challenge.example.com", "value")
                .await
        );
        assert_eq!(*propagation.resolver.txt_polls.lock().unwrap(), 3);
    }

    #[tokio::test]
    async fn gives_up_after_the_timeout() {
        let propagation = TxtPropagation::new(FakeResolver::new(1000))
            .with_timeout(Duration::from_millis(30))
            .with_interval(Duration::from_millis(5));
        assert!(
            !propagation
                .wait_for_txt("_acme-challenge.example.com", "value")
                .await
        );
    }
}
