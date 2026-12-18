//! ACME (Let's Encrypt) certificate issuance: HTTP-01 and DNS-01.

use crate::config::{ChallengeMode, ResolvedAcme};
use crate::dns::DnsProvider;
use anyhow::{Context, Result, bail};
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, NewAccount,
    NewOrder, OrderStatus, RetryPolicy,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// How long a DNS-01 TXT record may take to become visible before the CA is
/// asked to validate anyway.
const DNS_PROPAGATION_TIMEOUT: Duration = Duration::from_secs(120);

pub type ChallengeMap = Arc<RwLock<HashMap<String, String>>>;

#[derive(Serialize, Deserialize)]
struct StoredAccount {
    directory_url: String,
    credentials: AccountCredentials,
}

struct DnsCleanup {
    domain: String,
    record_name: String,
    value: String,
}

pub async fn issue_certificate(
    cfg: &ResolvedAcme,
    provider: Option<&DnsProvider>,
    challenges: ChallengeMap,
    host: &str,
) -> Result<(String, String)> {
    let challenge_type = match cfg.challenge {
        ChallengeMode::Auto => {
            if provider.is_some() || host.starts_with("*.") {
                ChallengeType::Dns01
            } else {
                ChallengeType::Http01
            }
        }
        ChallengeMode::Http01 => ChallengeType::Http01,
        ChallengeMode::Dns01 => ChallengeType::Dns01,
    };
    if challenge_type == ChallengeType::Dns01 && provider.is_none() {
        bail!("DNS-01 challenge for {host} requires a configured dns_provider");
    }
    if challenge_type == ChallengeType::Http01 && host.starts_with("*.") {
        bail!("wildcard certificate for {host} requires DNS-01");
    }

    let account = load_or_create_account(cfg).await?;
    let identifiers = [Identifier::Dns(host.to_string())];
    let mut order = account
        .new_order(&NewOrder::new(&identifiers))
        .await
        .with_context(|| format!("creating ACME order for {host}"))?;

    let mut dns_cleanups: Vec<DnsCleanup> = Vec::new();
    let mut http_tokens: Vec<String> = Vec::new();

    let outcome: Result<(String, String)> = async {
        let mut authorizations = order.authorizations();
        while let Some(result) = authorizations.next().await {
            let mut authz = result.context("fetching ACME authorization")?;
            match authz.status {
                AuthorizationStatus::Valid => continue,
                AuthorizationStatus::Pending => {}
                other => bail!("unexpected ACME authorization status: {other:?}"),
            }
            let mut challenge = authz.challenge(challenge_type.clone()).ok_or_else(|| {
                anyhow::anyhow!("ACME server offered no {challenge_type:?} challenge")
            })?;
            let key_authorization = challenge.key_authorization();
            let identifier = challenge.identifier().to_string();
            let domain = identifier
                .strip_prefix("*.")
                .unwrap_or(&identifier)
                .to_string();

            match challenge_type {
                ChallengeType::Http01 => {
                    let token = challenge.token.clone();
                    challenges
                        .write()
                        .unwrap()
                        .insert(token.clone(), key_authorization.as_str().to_string());
                    http_tokens.push(token);
                }
                ChallengeType::Dns01 => {
                    let record_name = format!("_acme-challenge.{domain}");
                    let value = key_authorization.dns_value();
                    let provider = provider.expect("checked above");
                    provider
                        .present_txt(&domain, &record_name, &value)
                        .await
                        .with_context(|| format!("presenting DNS-01 challenge for {host}"))?;
                    // A fixed sleep is not enough: the provider may publish
                    // slowly, and the CA validates the moment we say the
                    // challenge is ready. Wait until the record is visible.
                    if !wait_for_txt(&record_name, &value, DNS_PROPAGATION_TIMEOUT).await {
                        eprintln!(
                            "roddare-gateway: TXT record {record_name} not visible after {:?}; asking the CA anyway",
                            DNS_PROPAGATION_TIMEOUT
                        );
                    }
                    dns_cleanups.push(DnsCleanup {
                        domain,
                        record_name,
                        value,
                    });
                }
                other => bail!("unsupported ACME challenge type: {other:?}"),
            }

            challenge
                .set_ready()
                .await
                .with_context(|| format!("telling ACME the challenge for {host} is ready"))?;
        }
        let policy = RetryPolicy::new()
            .initial_delay(Duration::from_secs(1))
            .timeout(Duration::from_secs(180));
        let status = order
            .poll_ready(&policy)
            .await
            .with_context(|| format!("waiting for ACME order for {host}"))?;
        if status != OrderStatus::Ready {
            bail!("ACME order for {host} became {status:?} instead of ready");
        }

        let private_key_pem = order
            .finalize()
            .await
            .with_context(|| format!("finalizing ACME order for {host}"))?;
        let cert_pem = order
            .poll_certificate(
                &RetryPolicy::new()
                    .initial_delay(Duration::from_secs(1))
                    .timeout(Duration::from_secs(180)),
            )
            .await
            .with_context(|| format!("downloading certificate for {host}"))?;
        Ok((cert_pem, private_key_pem))
    }
    .await;

    for token in http_tokens {
        challenges.write().unwrap().remove(&token);
    }
    if outcome.is_err() {
        log_validation_errors(&mut order, host).await;
    }
    for cleanup in dns_cleanups {
        if let Some(provider) = provider
            && let Err(e) = provider
                .cleanup_txt(&cleanup.domain, &cleanup.record_name, &cleanup.value)
                .await
        {
            eprintln!("roddare-gateway: DNS-01 cleanup for {host} failed: {e:#}");
        }
    }
    outcome
}

// ---- DNS-01 propagation check -----------------------------------------------

const TYPE_A: u16 = 1;
const TYPE_NS: u16 = 2;
const TYPE_TXT: u16 = 16;
const TYPE_AAAA: u16 = 28;

/// Wait until `value` is served as the TXT record at `record_name` by the
/// zone's own nameservers — what the CA will check. Recursive resolvers are no
/// use here: they cache the "no such record" answer from the polls made before
/// the provider published it.
///
/// Returns whether the record showed up.
async fn wait_for_txt(record_name: &str, value: &str, timeout: Duration) -> bool {
    let servers = authoritative_servers(record_name).await;
    if servers.is_empty() {
        return false;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        for server in &servers {
            if let Ok(buf) = query(SocketAddr::new(*server, 53), record_name, TYPE_TXT).await
                && let Ok(values) = txt_values_in(&buf)
                && values.iter().any(|v| v == value)
            {
                return true;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// The addresses of the nameservers serving `name`'s zone: walk up its labels
/// until a zone answers with NS records, then resolve those names.
async fn authoritative_servers(name: &str) -> Vec<IpAddr> {
    let labels: Vec<&str> = name.trim_end_matches('.').split('.').collect();
    for start in 1..labels.len() {
        let zone = labels[start..].join(".");
        let Ok(buf) = query_via_resolvers(&zone, TYPE_NS).await else {
            continue;
        };
        let mut servers = Vec::new();
        for ns in names_in(&buf, TYPE_NS).unwrap_or_default() {
            for qtype in [TYPE_A, TYPE_AAAA] {
                let Ok(buf) = query_via_resolvers(&ns, qtype).await else {
                    continue;
                };
                for answer in answers_in(&buf).unwrap_or_default() {
                    if answer.rtype == qtype
                        && let Some(ip) = ip_from(&buf[answer.offset..answer.offset + answer.len])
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

/// Ask the resolvers in `/etc/resolv.conf`, which is all an Instance has.
async fn query_via_resolvers(name: &str, qtype: u16) -> Result<Vec<u8>> {
    let text = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let servers = resolvers_in(&text);
    if servers.is_empty() {
        bail!("no nameserver in /etc/resolv.conf");
    }
    let mut last_err = None;
    for server in servers {
        match query(server, name, qtype).await {
            Ok(buf) => return Ok(buf),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no nameserver answered")))
}

/// The `nameserver` lines of a resolv.conf, as address:53 sockets.
fn resolvers_in(resolv_conf: &str) -> Vec<SocketAddr> {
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

/// One DNS query over UDP, returning the raw response.
async fn query(server: SocketAddr, name: &str, qtype: u16) -> Result<Vec<u8>> {
    let socket = tokio::net::UdpSocket::bind(match server {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    })
    .await
    .context("binding a socket for the DNS-01 check")?;
    socket
        .send_to(&build_query(0x2d21, name, qtype), server)
        .await
        .with_context(|| format!("asking {server} for {name}"))?;
    let mut buf = vec![0u8; 4096];
    let len = tokio::time::timeout(Duration::from_secs(3), socket.recv(&mut buf))
        .await
        .with_context(|| format!("waiting for the answer from {server}"))??;
    buf.truncate(len);
    Ok(buf)
}

fn build_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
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
    packet.extend_from_slice(&1u16.to_be_bytes()); // IN
    packet
}

/// One answer record: its type and where its data sits in the response.
struct Answer {
    rtype: u16,
    offset: usize,
    len: usize,
}

fn answers_in(buf: &[u8]) -> Result<Vec<Answer>> {
    if buf.len() < 12 {
        bail!("DNS response is only {} bytes", buf.len());
    }
    if buf[3] & 0x0f != 0 {
        // NXDOMAIN and friends: no records, which is not an error here.
        return Ok(Vec::new());
    }
    let questions = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let answer_count = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let mut pos = 12;
    for _ in 0..questions {
        pos = skip_name(buf, pos)? + 4;
    }
    let mut answers = Vec::new();
    for _ in 0..answer_count {
        pos = skip_name(buf, pos)?;
        let record = buf.get(pos..pos + 10).context("truncated DNS answer")?;
        let rtype = u16::from_be_bytes([record[0], record[1]]);
        let len = u16::from_be_bytes([record[8], record[9]]) as usize;
        let offset = pos + 10;
        if offset + len > buf.len() {
            bail!("truncated DNS answer data");
        }
        answers.push(Answer { rtype, offset, len });
        pos = offset + len;
    }
    Ok(answers)
}

/// The TXT strings a response carries.
fn txt_values_in(buf: &[u8]) -> Result<Vec<String>> {
    Ok(answers_in(buf)?
        .iter()
        .filter(|answer| answer.rtype == TYPE_TXT)
        .map(|answer| txt_string(&buf[answer.offset..answer.offset + answer.len]))
        .collect())
}

/// The names of a response's records of one type (NS, for the zone lookup).
fn names_in(buf: &[u8], rtype: u16) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for answer in answers_in(buf)? {
        if answer.rtype == rtype {
            let (name, _) = read_name(buf, answer.offset)?;
            names.push(name);
        }
    }
    Ok(names)
}

fn ip_from(data: &[u8]) -> Option<IpAddr> {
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
fn txt_string(data: &[u8]) -> String {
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

/// Where the name at `pos` ends: labels are length-prefixed and a compression
/// pointer (two bytes) ends it.
fn skip_name(buf: &[u8], mut pos: usize) -> Result<usize> {
    loop {
        let len = *buf.get(pos).context("truncated DNS name")?;
        if len == 0 {
            return Ok(pos + 1);
        }
        if len & 0xc0 == 0xc0 {
            return Ok(pos + 2);
        }
        pos += 1 + len as usize;
    }
}

/// The name at `pos`, following compression pointers, and the position just
/// past it.
fn read_name(buf: &[u8], pos: usize) -> Result<(String, usize)> {
    let mut labels = Vec::new();
    let mut pos = pos;
    let mut end = None;
    let mut jumps = 0;
    loop {
        let len = *buf.get(pos).context("truncated DNS name")?;
        if len == 0 {
            return Ok((labels.join("."), end.unwrap_or(pos + 1)));
        }
        if len & 0xc0 == 0xc0 {
            let pointer =
                u16::from_be_bytes([len, *buf.get(pos + 1).context("truncated pointer")?]);
            end.get_or_insert(pos + 2);
            jumps += 1;
            if jumps > 16 {
                bail!("DNS name compression loops");
            }
            pos = (pointer & 0x3fff) as usize;
            continue;
        }
        let label = buf
            .get(pos + 1..pos + 1 + len as usize)
            .context("truncated DNS label")?;
        labels.push(String::from_utf8_lossy(label).to_string());
        pos += 1 + len as usize;
    }
}

/// Say why the CA rejected the challenge, when it tells us.
async fn log_validation_errors(order: &mut instant_acme::Order, host: &str) {
    let mut authorizations = order.authorizations();
    while let Some(Ok(mut authorization)) = authorizations.next().await {
        let Ok(state) = authorization.refresh().await else {
            continue;
        };
        for challenge in &state.challenges {
            if let Some(error) = &challenge.error {
                eprintln!(
                    "roddare-gateway: {host} validation failed: {} {}",
                    error.r#type.as_deref().unwrap_or("unknown"),
                    error.detail.as_deref().unwrap_or("")
                );
            }
        }
    }
}

async fn load_or_create_account(cfg: &ResolvedAcme) -> Result<Account> {
    let path = cfg.storage_dir.join("acme_account.json");
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(stored) = serde_json::from_str::<StoredAccount>(&text)
        && stored.directory_url == cfg.directory_url
        && let Ok(account) = Account::builder()
            .context("building ACME client")?
            .from_credentials(stored.credentials)
            .await
    {
        return Ok(account);
    }

    let contact = cfg.email.as_ref().map(|email| format!("mailto:{email}"));
    let contacts: Vec<&str> = contact.iter().map(String::as_str).collect();
    let (account, credentials) = Account::builder()
        .context("building ACME client")?
        .create(
            &NewAccount {
                contact: &contacts,
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            cfg.directory_url.clone(),
            None,
        )
        .await
        .with_context(|| format!("creating ACME account at {}", cfg.directory_url))?;

    std::fs::create_dir_all(&cfg.storage_dir).with_context(|| {
        format!(
            "creating certificate directory {}",
            cfg.storage_dir.display()
        )
    })?;
    let stored = StoredAccount {
        directory_url: cfg.directory_url.clone(),
        credentials,
    };
    let json = serde_json::to_string_pretty(&stored)?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, json).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("renaming {}", path.display()))?;
    Ok(account)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A response for one question carrying one answer record: header,
    /// question, then the answer whose owner name is a compression pointer
    /// back to the question.
    fn response(question: &str, qtype: u16, rtype: u16, data: &[u8]) -> Vec<u8> {
        let mut buf = build_query(0x2d21, question, qtype);
        buf[2] = 0x81; // response, recursion available
        buf[3] = 0x80;
        buf[7] = 1; // one answer
        buf.extend_from_slice(&[0xc0, 0x0c]); // pointer to the question name
        buf.extend_from_slice(&rtype.to_be_bytes());
        buf.extend_from_slice(&1u16.to_be_bytes());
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

    #[test]
    fn a_txt_answer_is_read_back() {
        let buf = response(
            "_acme-challenge.example.com",
            TYPE_TXT,
            TYPE_TXT,
            &txt("abc123"),
        );
        assert_eq!(txt_values_in(&buf).unwrap(), vec!["abc123".to_string()]);
    }

    #[test]
    fn txt_strings_are_concatenated() {
        // Long values arrive as several length-prefixed strings.
        let mut data = vec![3];
        data.extend_from_slice(b"abc");
        data.push(3);
        data.extend_from_slice(b"def");
        let buf = response("_acme-challenge.example.com", TYPE_TXT, TYPE_TXT, &data);
        assert_eq!(txt_values_in(&buf).unwrap(), vec!["abcdef".to_string()]);
    }

    #[test]
    fn other_record_types_are_skipped() {
        let buf = response(
            "_acme-challenge.example.com",
            TYPE_TXT,
            TYPE_A,
            &[10, 0, 0, 1],
        );
        assert!(txt_values_in(&buf).unwrap().is_empty());
    }

    #[test]
    fn an_nxdomain_response_has_no_values() {
        let mut buf = response(
            "_acme-challenge.example.com",
            TYPE_TXT,
            TYPE_TXT,
            &txt("abc"),
        );
        buf[3] = 0x83; // NXDOMAIN
        assert!(txt_values_in(&buf).unwrap().is_empty());
    }

    #[test]
    fn ns_names_and_addresses_are_read_back() {
        // NS data is a name that may be compressed against the question.
        let mut data = Vec::new();
        data.push(2);
        data.extend_from_slice(b"ns");
        data.extend_from_slice(&[0xc0, 0x0c]);
        let buf = response("example.com", TYPE_NS, TYPE_NS, &data);
        assert_eq!(names_in(&buf, TYPE_NS).unwrap(), vec!["ns.example.com"]);

        let buf = response("ns.example.com", TYPE_A, TYPE_A, &[192, 0, 2, 7]);
        let answers = answers_in(&buf).unwrap();
        assert_eq!(
            ip_from(&buf[answers[0].offset..answers[0].offset + answers[0].len]),
            Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)))
        );
    }

    #[test]
    fn resolv_conf_nameservers_become_port_53_sockets() {
        let conf =
            "search roddare\nnameserver 10.1.0.1\nnameserver 2001:db8::1\n# nameserver 8.8.8.8\n";
        assert_eq!(
            resolvers_in(conf),
            vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 1, 0, 1)), 53),
                SocketAddr::new(IpAddr::V6("2001:db8::1".parse::<Ipv6Addr>().unwrap()), 53),
            ]
        );
    }
}
