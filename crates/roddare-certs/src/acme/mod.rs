//! ACME certificate issuance: HTTP-01 and DNS-01, and the account that asks.
//!
//! - `dns`: the DNS providers that publish a DNS-01 record;
//! - `propagation`: waiting until that record can be seen.

pub mod dns;
mod propagation;

use self::dns::DnsHooks;
use self::propagation::TxtPropagation;
use crate::certs::PemPair;
use crate::challenges::Http01Challenges;
use crate::config::{ChallengeMode, ResolvedAcme, WildcardMode};
use crate::private_file::{make_private, write_private};
use anyhow::{Context, Result, bail};
use instant_acme::{
    Account, AccountBuilder, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier,
    NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// The ACME account credentials, kept in the Volume with the certificates.
const ACCOUNT_FILE: &str = "acme_account.json";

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

fn acme_retry_policy() -> RetryPolicy {
    RetryPolicy::new()
        .initial_delay(Duration::from_secs(1))
        .timeout(Duration::from_secs(180))
}

/// The challenge `cfg` resolves to, without looking at any host: `auto` takes
/// DNS-01 when a provider is configured, since it needs no route to port 80.
pub fn resolved_challenge(cfg: &ResolvedAcme) -> ChallengeType {
    match cfg.challenge {
        ChallengeMode::Auto => {
            if cfg.dns_provider.is_some() {
                ChallengeType::Dns01
            } else {
                ChallengeType::Http01
            }
        }
        ChallengeMode::Http01 => ChallengeType::Http01,
        ChallengeMode::Dns01 => ChallengeType::Dns01,
    }
}

/// Whether a challenge can issue a wildcard certificate.
pub fn supports_wildcard(challenge: &ChallengeType) -> bool {
    matches!(challenge, ChallengeType::Dns01)
}

/// The host whose certificate is issued for `host`: with DNS-01 and
/// `wildcard: auto` a host under a parent domain of at least two labels uses
/// `*.parent`; otherwise the host itself.
pub fn certificate_host(host: &str, cfg: &ResolvedAcme) -> String {
    if cfg.wildcard == WildcardMode::Off || !supports_wildcard(&resolved_challenge(cfg)) {
        return host.to_string();
    }
    if host.starts_with("*.") {
        return host.to_string();
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() >= 3 {
        format!("*.{}", labels[1..].join("."))
    } else {
        host.to_string()
    }
}

/// Which challenge `cfg` uses for `host`: `auto` takes DNS-01 when a provider
/// is configured, since it needs no route to port 80.
pub fn challenge_for(cfg: &ResolvedAcme, host: &str) -> Result<ChallengeType> {
    let challenge_type = resolved_challenge(cfg);
    if challenge_type == ChallengeType::Dns01 && cfg.dns_provider.is_none() {
        bail!("DNS-01 challenge for {host} requires a configured dns_provider");
    }
    if challenge_type == ChallengeType::Http01 && host.starts_with("*.") {
        bail!("wildcard certificate for {host} requires DNS-01 (configure a dns_provider)");
    }
    Ok(challenge_type)
}

pub async fn issue_certificate(
    cfg: &ResolvedAcme,
    provider: Option<&dyn DnsHooks>,
    challenges: &Http01Challenges,
    host: &str,
) -> Result<PemPair> {
    let challenge_type = challenge_for(cfg, host)?;
    let account = load_or_create_account(cfg).await?;
    let identifiers = [Identifier::Dns(host.to_string())];
    let mut order = account
        .new_order(&NewOrder::new(&identifiers))
        .await
        .with_context(|| format!("creating ACME order for {host}"))?;

    let mut dns_cleanups: Vec<DnsCleanup> = Vec::new();
    let mut http_tokens: Vec<String> = Vec::new();

    let outcome: Result<PemPair> = async {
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

            match &challenge_type {
                ChallengeType::Http01 => {
                    let token = challenge.token.clone();
                    challenges.set(token.clone(), key_authorization.as_str().to_string());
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
                    let visible = match TxtPropagation::system() {
                        Ok(propagation) => propagation.wait_for_txt(&record_name, &value).await,
                        Err(e) => {
                            log!("cannot check TXT record {record_name}: {e:#}");
                            false
                        }
                    };
                    if !visible {
                        log!(
                            "TXT record {record_name} not confirmed visible; asking the CA anyway"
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
        let status = order
            .poll_ready(&acme_retry_policy())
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
            .poll_certificate(&acme_retry_policy())
            .await
            .with_context(|| format!("downloading certificate for {host}"))?;
        Ok(PemPair {
            cert: cert_pem,
            key: private_key_pem,
        })
    }
    .await;

    for token in http_tokens {
        challenges.clear(&token);
    }
    if outcome.is_err() {
        log_validation_errors(&mut order, host, &challenge_type).await;
    }
    for cleanup in dns_cleanups {
        if let Some(provider) = provider
            && let Err(e) = provider
                .cleanup_txt(&cleanup.domain, &cleanup.record_name, &cleanup.value)
                .await
        {
            log!("DNS-01 cleanup for {host} failed: {e:#}");
        }
    }
    outcome
}

/// Say why the CA rejected the challenge, when it tells us, and what to check.
async fn log_validation_errors(
    order: &mut instant_acme::Order,
    host: &str,
    challenge_type: &ChallengeType,
) {
    let mut authorizations = order.authorizations();
    while let Some(Ok(mut authorization)) = authorizations.next().await {
        let Ok(state) = authorization.refresh().await else {
            continue;
        };
        for challenge in &state.challenges {
            if let Some(error) = &challenge.error {
                log!(
                    "{host} validation failed: {} {}",
                    error.r#type.as_deref().unwrap_or("unknown"),
                    error.detail.as_deref().unwrap_or("")
                );
            }
        }
    }
    if *challenge_type == ChallengeType::Http01 {
        log!(
            "the CA must reach http://{host}/.well-known/acme-challenge/ on port 80: route that \
             path of {host} to this Service, or give it Machine port 80 (docs/certs.md)"
        );
    }
}

fn account_builder(cfg: &ResolvedAcme) -> Result<AccountBuilder> {
    let builder = match &cfg.root_cert {
        Some(path) => Account::builder_with_root(path),
        None => Account::builder(),
    };
    builder.context("building ACME client")
}

async fn load_or_create_account(cfg: &ResolvedAcme) -> Result<Account> {
    let path = cfg.storage_dir.join(ACCOUNT_FILE);
    if let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(stored) = serde_json::from_str::<StoredAccount>(&text)
        && stored.directory_url == cfg.directory_url
        && let Ok(account) = account_builder(cfg)?
            .from_credentials(stored.credentials)
            .await
    {
        if let Err(e) = make_private(&path) {
            log!("other users may read {}: {e}", path.display());
        }
        return Ok(account);
    }

    let contact = cfg.email.as_ref().map(|email| format!("mailto:{email}"));
    let contacts: Vec<&str> = contact.iter().map(String::as_str).collect();
    let (account, credentials) = account_builder(cfg)?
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

    let stored = StoredAccount {
        directory_url: cfg.directory_url.clone(),
        credentials,
    };
    let json = serde_json::to_string_pretty(&stored)?;
    write_private(&path, json.as_bytes()).with_context(|| format!("writing {}", path.display()))?;
    Ok(account)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ExecHooks, ResolvedDnsProvider};

    fn acme(challenge: ChallengeMode, dns: bool, wildcard: WildcardMode) -> ResolvedAcme {
        ResolvedAcme {
            email: None,
            challenge,
            storage_dir: ".".into(),
            directory_url: String::new(),
            root_cert: None,
            dns_provider: dns.then(|| {
                ResolvedDnsProvider::Exec(ExecHooks {
                    present: vec!["true".to_string()],
                    cleanup: vec!["true".to_string()],
                })
            }),
            wildcard,
        }
    }

    #[test]
    fn a_host_maps_to_a_wildcard_only_when_dns_01_can_issue_one() {
        let auto = acme(ChallengeMode::Auto, true, WildcardMode::Auto);
        assert_eq!(certificate_host("a.example.com", &auto), "*.example.com");
        assert_eq!(
            certificate_host("a.b.example.com", &auto),
            "*.b.example.com"
        );
        assert_eq!(certificate_host("*.example.com", &auto), "*.example.com");
        assert_eq!(certificate_host("example.com", &auto), "example.com");
        assert_eq!(certificate_host("localhost", &auto), "localhost");

        let off = acme(ChallengeMode::Auto, true, WildcardMode::Off);
        assert_eq!(certificate_host("a.example.com", &off), "a.example.com");

        let http = acme(ChallengeMode::Auto, false, WildcardMode::Auto);
        assert_eq!(certificate_host("a.example.com", &http), "a.example.com");

        let forced_dns = acme(ChallengeMode::Dns01, true, WildcardMode::Auto);
        assert_eq!(
            certificate_host("a.example.com", &forced_dns),
            "*.example.com"
        );

        let forced_http = acme(ChallengeMode::Http01, true, WildcardMode::Auto);
        assert_eq!(
            certificate_host("a.example.com", &forced_http),
            "a.example.com"
        );
    }

    #[test]
    fn a_wildcard_host_needs_dns_01() {
        let http = acme(ChallengeMode::Auto, false, WildcardMode::Auto);
        let error = challenge_for(&http, "*.example.com").unwrap_err();
        assert!(error.to_string().contains("DNS-01"), "{error}");
        let dns = acme(ChallengeMode::Auto, true, WildcardMode::Auto);
        assert_eq!(
            challenge_for(&dns, "*.example.com").unwrap(),
            ChallengeType::Dns01
        );
    }
}
