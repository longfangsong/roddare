//! DNS providers for ACME DNS-01 challenges.

mod dynu;
mod exec;

use crate::acme::dns::dynu::DynuProvider;
use crate::config::ResolvedDnsProvider;
use anyhow::Result;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One DNS provider behind one interface: TXT challenges.
pub trait DnsHooks: Send + Sync {
    fn present_txt<'a>(
        &'a self,
        domain: &'a str,
        record_name: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<()>>;
    fn cleanup_txt<'a>(
        &'a self,
        domain: &'a str,
        record_name: &'a str,
        value: &'a str,
    ) -> BoxFuture<'a, Result<()>>;
}

/// Build the configured provider, if any.
pub fn provider_from_config(cfg: &Option<ResolvedDnsProvider>) -> Option<Arc<dyn DnsHooks>> {
    cfg.as_ref().map(|cfg| match cfg {
        ResolvedDnsProvider::Dynu { api_key } => {
            Arc::new(DynuProvider::new(api_key.clone())) as Arc<dyn DnsHooks>
        }
        ResolvedDnsProvider::Exec(hooks) => Arc::new(hooks.clone()) as Arc<dyn DnsHooks>,
    })
}
