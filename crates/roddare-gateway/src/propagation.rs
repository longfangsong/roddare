//! DNS-01 propagation check: wait until the CA's own view of the zone has the
//! TXT record before asking it to validate.
//!
//! The check is its own module with a `Resolver` seam so the behaviour can be
//! tested at the `TxtPropagation` interface with a fake resolver instead of
//! real nameservers.

use anyhow::{Context, Result};
use hickory_resolver::TokioResolver;
use hickory_resolver::config::{NameServerConfig, ResolveHosts, ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::rr::{Name, RData};
use std::future::Future;
use std::net::IpAddr;
use std::time::Duration;

const DNS_PROPAGATION_TIMEOUT: Duration = Duration::from_secs(120);
const DNS_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DNS_QUERY_TIMEOUT: Duration = Duration::from_secs(3);

/// The DNS lookups the check needs: finding a zone's authoritative nameservers
/// through the system's resolvers, and asking one of them directly.
pub trait Resolver: Send + Sync {
    /// The names of `zone`'s nameservers.
    fn nameservers(&self, zone: &str) -> impl Future<Output = Result<Vec<String>>> + Send;
    /// The IPv4 and IPv6 addresses of `host`.
    fn addresses(&self, host: &str) -> impl Future<Output = Result<Vec<IpAddr>>> + Send;
    /// The TXT values at `name` as `server` itself serves them now, never from a
    /// cache. None is an empty list; an error means that the server did not say.
    fn txt_values(
        &self,
        server: IpAddr,
        name: &str,
    ) -> impl Future<Output = Result<Vec<String>>> + Send;
}

/// The real resolver: the nameservers of `/etc/resolv.conf` for finding a zone's
/// nameservers, which are then queried directly.
pub struct SystemResolver {
    recursive: TokioResolver,
}

impl SystemResolver {
    pub fn from_system() -> Result<Self> {
        let mut builder =
            TokioResolver::builder_tokio().context("reading the system's DNS configuration")?;
        set_query_options(builder.options_mut());
        Ok(SystemResolver {
            recursive: builder.build().context("building the DNS resolver")?,
        })
    }
}

impl Resolver for SystemResolver {
    async fn nameservers(&self, zone: &str) -> Result<Vec<String>> {
        let lookup = self.recursive.ns_lookup(absolute(zone)?).await?;
        Ok(lookup
            .answers()
            .iter()
            .filter_map(|record| match &record.data {
                RData::NS(ns) => Some(ns.0.to_string()),
                _ => None,
            })
            .collect())
    }

    async fn addresses(&self, host: &str) -> Result<Vec<IpAddr>> {
        let host = absolute(host)?;
        let (ipv4, ipv6) = tokio::join!(
            self.recursive.ipv4_lookup(host.clone()),
            self.recursive.ipv6_lookup(host)
        );
        // Most hosts lack one family, which must not hide the other.
        Ok([ipv4, ipv6]
            .iter()
            .flatten()
            .flat_map(|lookup| lookup.answers())
            .filter_map(|record| record.data.ip_addr())
            .collect())
    }

    async fn txt_values(&self, server: IpAddr, name: &str) -> Result<Vec<String>> {
        txt_values_from(NameServerConfig::udp_and_tcp(server), name).await
    }
}

async fn txt_values_from(server: NameServerConfig, name: &str) -> Result<Vec<String>> {
    let config = ResolverConfig::from_name_servers(vec![server]);
    let mut builder = TokioResolver::builder_with_config(config, TokioRuntimeProvider::default());
    set_query_options(builder.options_mut());
    // The check polls, so the next poll is the retry.
    builder.options_mut().attempts = 0;
    let resolver = builder.build().context("building the DNS resolver")?;
    let lookup = match resolver.txt_lookup(absolute(name)?).await {
        Err(e) if e.is_no_records_found() => return Ok(Vec::new()),
        lookup => lookup?,
    };
    Ok(lookup
        .answers()
        .iter()
        .filter_map(|record| match &record.data {
            // One value may be split over several strings.
            RData::TXT(txt) => Some(String::from_utf8_lossy(&txt.txt_data.concat()).into_owned()),
            _ => None,
        })
        .collect())
}

/// Only DNS counts, and only as it is now: a cached "no such record" would hide
/// a record published a moment later.
fn set_query_options(options: &mut ResolverOpts) {
    options.timeout = DNS_QUERY_TIMEOUT;
    options.cache_size = 0;
    options.use_hosts_file = ResolveHosts::Never;
}

/// `name` as an absolute name, so that no search domain is appended to it: an
/// Instance's resolv.conf has the cluster domain as one.
fn absolute(name: &str) -> Result<Name> {
    let mut name = Name::from_utf8(name).with_context(|| format!("invalid DNS name {name:?}"))?;
    name.set_fqdn(true);
    Ok(name)
}

/// Poll a zone's authoritative nameservers until they all serve `value` as the TXT
/// record at `record_name`: the CA may ask any of them. Returns whether that was so
/// before the timeout.
///
/// One that does not answer is not waited for while another has the record. This
/// Machine may just not reach it, as a nameserver's IPv6 address without IPv6.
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

    pub async fn wait_for_txt(&self, record_name: &str, value: &str) -> bool {
        // The servers not seen to have the record yet.
        let mut pending = self.authoritative_servers(record_name).await;
        if pending.is_empty() {
            return false;
        }
        let mut seen = false;
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let mut lacking = false;
            for server in std::mem::take(&mut pending) {
                match self.resolver.txt_values(server, record_name).await {
                    Ok(values) if values.iter().any(|v| v == value) => {
                        seen = true;
                        continue;
                    }
                    Ok(_) => lacking = true,
                    Err(_) => {}
                }
                pending.push(server);
            }
            if seen && !lacking {
                return true;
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
            let Ok(nameservers) = self.resolver.nameservers(&zone).await else {
                continue;
            };
            let mut servers = Vec::new();
            for ns in nameservers {
                servers.extend(self.resolver.addresses(&ns).await.unwrap_or_default());
            }
            if !servers.is_empty() {
                return servers;
            }
        }
        Vec::new()
    }
}

impl TxtPropagation<SystemResolver> {
    pub fn system() -> Result<Self> {
        Ok(TxtPropagation::new(SystemResolver::from_system()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    use std::net::Ipv4Addr;
    use std::sync::Mutex;

    /// How a zone's nameservers answer: each one's TXT queries that find nothing
    /// before the value appears, or `None` for one that never answers.
    struct FakeResolver {
        empty_txt_polls: Vec<Option<usize>>,
        txt_polls: Mutex<Vec<usize>>,
    }

    fn propagation(empty_txt_polls: &[Option<usize>]) -> TxtPropagation<FakeResolver> {
        TxtPropagation::new(FakeResolver {
            empty_txt_polls: empty_txt_polls.to_vec(),
            txt_polls: Mutex::new(vec![0; empty_txt_polls.len()]),
        })
    }

    impl Resolver for FakeResolver {
        async fn nameservers(&self, zone: &str) -> Result<Vec<String>> {
            match zone {
                "example.com" => Ok(vec!["ns.example.com.".to_string()]),
                _ => bail!("no nameservers for {zone}"),
            }
        }

        async fn addresses(&self, host: &str) -> Result<Vec<IpAddr>> {
            assert_eq!(host, "ns.example.com.");
            Ok((0..self.empty_txt_polls.len())
                .map(|server| Ipv4Addr::new(192, 0, 2, server as u8).into())
                .collect())
        }

        async fn txt_values(&self, server: IpAddr, _name: &str) -> Result<Vec<String>> {
            let IpAddr::V4(server) = server else {
                unreachable!()
            };
            let server = server.octets()[3] as usize;
            let polls = {
                let mut polls = self.txt_polls.lock().unwrap();
                polls[server] += 1;
                polls[server]
            };
            match self.empty_txt_polls[server] {
                None => bail!("no answer"),
                Some(empty) if polls <= empty => Ok(Vec::new()),
                Some(_) => Ok(vec!["another challenge".to_string(), "value".to_string()]),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waits_until_every_nameserver_has_the_txt_record() {
        let propagation = propagation(&[Some(0), Some(2), Some(1)]);
        assert!(
            propagation
                .wait_for_txt("_acme-challenge.example.com", "value")
                .await
        );
        assert_eq!(*propagation.resolver.txt_polls.lock().unwrap(), [1, 3, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_nameserver_that_does_not_answer_is_not_waited_for() {
        let propagation = propagation(&[None, Some(2)]);
        assert!(
            propagation
                .wait_for_txt("_acme-challenge.example.com", "value")
                .await
        );
        assert_eq!(*propagation.resolver.txt_polls.lock().unwrap(), [3, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_the_timeout() {
        for servers in [&[Some(0), Some(1000)][..], &[None], &[]] {
            assert!(
                !propagation(servers)
                    .wait_for_txt("_acme-challenge.example.com", "value")
                    .await
            );
        }
    }

    #[tokio::test]
    async fn a_txt_value_split_over_several_strings_is_one_value() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut config = NameServerConfig::udp(Ipv4Addr::LOCALHOST.into());
        config.connections[0].port = server.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let (_, client) = server.recv_from(&mut buf).await.unwrap();
            let question_len = b"\x0f_acme-challenge\x07example\x03com\x00".len() + 4;
            // The query's ID and question, as a response with one answer.
            let mut reply = buf[..12 + question_len].to_vec();
            reply[2..12].copy_from_slice(&[0x84, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
            // The question's name, TXT, IN, no TTL, 7 bytes: "val" and "ue".
            reply.extend_from_slice(
                b"\xc0\x0c\x00\x10\x00\x01\x00\x00\x00\x00\x00\x07\x03val\x02ue",
            );
            server.send_to(&reply, client).await.unwrap();
        });
        assert_eq!(
            txt_values_from(config, "_acme-challenge.example.com")
                .await
                .unwrap(),
            vec!["value"]
        );
    }

    #[tokio::test]
    async fn a_nameserver_without_the_record_answers_with_none() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut config = NameServerConfig::udp(Ipv4Addr::LOCALHOST.into());
        config.connections[0].port = server.local_addr().unwrap().port();
        let resolved =
            tokio::spawn(
                async move { txt_values_from(config, "_acme-challenge.example.com").await },
            );
        let mut buf = [0u8; 512];
        let (_, client) = server.recv_from(&mut buf).await.unwrap();
        let question_len = b"\x0f_acme-challenge\x07example\x03com\x00".len() + 4;
        // The query's ID and question, as an authoritative NXDOMAIN.
        let mut reply = buf[..12 + question_len].to_vec();
        reply[2..12].copy_from_slice(&[0x84, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
        server.send_to(&reply, client).await.unwrap();
        assert!(resolved.await.unwrap().unwrap().is_empty());
    }
}
