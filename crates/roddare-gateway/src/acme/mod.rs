//! ACME (Let's Encrypt) certificate issuance: HTTP-01 and DNS-01.
//!
//! - `dns`: the DNS providers that publish a DNS-01 record;
//! - `propagation`: waiting until that record can be seen.

pub mod dns;
mod propagation;

use self::dns::DnsHooks;
use self::propagation::TxtPropagation;
use crate::certs::{PemPair, ensure_dir};
use crate::config::{ChallengeMode, ResolvedAcme};
use crate::private_file::{make_private, write_private};
use anyhow::{Context, Result, bail};
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, NewAccount,
    NewOrder, OrderStatus, RetryPolicy,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// The HTTP-01 challenge responder: the gateway owns the path convention and
/// token format, the HTTP listener only asks it for a response.
#[derive(Clone, Default)]
pub struct Http01Challenges {
    tokens: Arc<RwLock<HashMap<String, String>>>,
}

/// What the HTTP listener should answer for a request path.
pub enum ChallengeLookup {
    NotAChallenge,
    UnknownToken,
    KeyAuthorization(String),
}

impl Http01Challenges {
    pub fn new() -> Self {
        Self::default()
    }

    fn set(&self, token: String, key_authorization: String) {
        self.tokens
            .write()
            .unwrap()
            .insert(token, key_authorization);
    }

    fn clear(&self, token: &str) {
        self.tokens.write().unwrap().remove(token);
    }

    /// Whether `path` is an ACME HTTP-01 challenge and, if so, the
    /// key authorization to serve.
    pub fn lookup(&self, path: &str) -> ChallengeLookup {
        let Some(rest) = path.strip_prefix("/.well-known/acme-challenge/") else {
            return ChallengeLookup::NotAChallenge;
        };
        let token = rest.split('?').next().unwrap_or(rest);
        match self.tokens.read().unwrap().get(token) {
            Some(value) => ChallengeLookup::KeyAuthorization(value.clone()),
            None => ChallengeLookup::UnknownToken,
        }
    }
}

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

pub async fn issue_certificate(
    cfg: &ResolvedAcme,
    provider: Option<&dyn DnsHooks>,
    challenges: &Http01Challenges,
    host: &str,
) -> Result<PemPair> {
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

            match challenge_type {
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
        log_validation_errors(&mut order, host).await;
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

/// Say why the CA rejected the challenge, when it tells us.
async fn log_validation_errors(order: &mut instant_acme::Order, host: &str) {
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
        if let Err(e) = make_private(&path) {
            log!("other users may read {}: {e}", path.display());
        }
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

    ensure_dir(&cfg.storage_dir)?;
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

    #[test]
    fn challenge_lookup_owns_the_http01_path_convention() {
        let challenges = Http01Challenges::new();
        assert!(matches!(
            challenges.lookup("/other/path"),
            ChallengeLookup::NotAChallenge
        ));
        assert!(matches!(
            challenges.lookup("/.well-known/acme-challenge/abc"),
            ChallengeLookup::UnknownToken
        ));
        challenges.set("abc".to_string(), "abc.thumbprint".to_string());
        match challenges.lookup("/.well-known/acme-challenge/abc?x=1") {
            ChallengeLookup::KeyAuthorization(value) => assert_eq!(value, "abc.thumbprint"),
            _ => panic!("expected key authorization"),
        }
        challenges.clear("abc");
        assert!(matches!(
            challenges.lookup("/.well-known/acme-challenge/abc"),
            ChallengeLookup::UnknownToken
        ));
    }
}
