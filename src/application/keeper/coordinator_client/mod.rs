//! The Keeper's side of the conversation with the Coordinator (ADR 0001 — Keepers
//! initiate all communication). It does not touch containers or the Machine's
//! network: it publishes what arrives and sends the reports it is given.
//!
//! - [`heartbeat`]: one heartbeat, and what to do with each kind of answer;
//! - [`inbox`]: what the answers have taught this Machine, in memory and on disk;
//! - [`stream`]: the long-lived stream for on-demand operations such as `exec`.

mod heartbeat;
mod inbox;
mod stream;

pub(super) use inbox::{Inbox, load_assignment};

use super::Config;
use crate::application::protocol::JoinRequest;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How this Machine talks to its Coordinator, and what it says about itself when it
/// does. None of it changes while the Keeper runs.
pub(in crate::application::keeper) struct CoordinatorClient {
    http: reqwest::Client,
    pub(in crate::application::keeper) cfg: Config,
    /// Labels detected from the Machine itself (`os`, `arch`).
    pub(in crate::application::keeper) detected: BTreeMap<String, String>,
    lan_ipv4: Option<Ipv4Addr>,
    lan_ipv6: Option<Ipv6Addr>,
}

impl CoordinatorClient {
    /// Trusts an operator-provided certificate if one was configured.
    pub(in crate::application::keeper) fn new(
        cfg: Config,
        detected: BTreeMap<String, String>,
        lan_ipv4: Option<Ipv4Addr>,
        lan_ipv6: Option<Ipv6Addr>,
    ) -> Result<Self> {
        // A Coordinator host that is down answers nothing at all; do not wait out the
        // kernel's own connect timeout, which is minutes.
        let mut builder = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT);
        if let Some(path) = &cfg.coordinator_cert {
            let pem = std::fs::read(path)
                .with_context(|| format!("reading Coordinator certificate {}", path.display()))?;
            let cert = reqwest::Certificate::from_pem(&pem)
                .with_context(|| format!("parsing Coordinator certificate {}", path.display()))?;
            builder = builder.add_root_certificate(cert);
        }
        Ok(Self {
            http: builder.build().context("building HTTP client")?,
            cfg,
            detected,
            lan_ipv4,
            lan_ipv6,
        })
    }
    /// Join the cluster under this Machine's name, or join again as the same one.
    pub(in crate::application::keeper) async fn join(&self) -> Result<()> {
        let cfg = &self.cfg;
        let mut labels = self.detected.clone();
        for (k, v) in &cfg.labels {
            labels.insert(k.clone(), v.clone());
        }
        let mut req = self
            .http
            .post(format!("{}/api/v1/join", cfg.coordinator))
            .json(&JoinRequest {
                name: cfg.machine.clone(),
                labels,
                lan_ipv4: self.lan_ipv4,
                lan_ipv6: self.lan_ipv6,
            });
        if let Some(key) = &cfg.access_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            anyhow::bail!(
                "join rejected: HTTP {} {}",
                resp.status(),
                resp.text().await.unwrap_or_default()
            );
        }
        Ok(())
    }
}
