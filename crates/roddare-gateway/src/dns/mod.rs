//! DNS providers for ACME DNS-01 challenges and generated-subdomain CNAMEs.

mod dynu;
mod exec;

use crate::config::ResolvedDnsProvider;
use crate::dns::dynu::DynuProvider;
use anyhow::Result;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One DNS provider behind one interface: TXT challenges and optional CNAMEs.
pub trait DnsHooks: Send + Sync {
    fn supports_cname(&self) -> bool;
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
    fn ensure_cname<'a>(&'a self, name: &'a str, target: &'a str) -> BoxFuture<'a, Result<()>>;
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
