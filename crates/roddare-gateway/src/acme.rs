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
use std::sync::{Arc, RwLock};
use std::time::Duration;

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
                    dns_cleanups.push(DnsCleanup {
                        domain,
                        record_name,
                        value,
                    });
                    // Give the provider and resolvers a moment to publish the TXT record.
                    tokio::time::sleep(Duration::from_secs(10)).await;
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
