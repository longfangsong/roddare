//! A Service's cluster DNS address, `<service>.roddare:<port>`.

use roddare_sdk::DNS_DOMAIN;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceAddr {
    pub service: String,
    pub port: u16,
}

impl ServiceAddr {
    pub fn new(service: impl Into<String>, port: u16) -> Self {
        ServiceAddr {
            service: service.into(),
            port,
        }
    }

    /// `<service>.<cluster domain>:<port>`, the authority the data plane dials.
    pub fn authority(&self) -> String {
        format!("{}.{DNS_DOMAIN}:{}", self.service, self.port)
    }

    /// The plain-HTTP upstream URL for `path`.
    pub fn http_url(&self, path: &str) -> String {
        format!("http://{}{}", self.authority(), path)
    }
}

impl fmt::Display for ServiceAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.authority())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_is_the_cluster_dns_name() {
        let addr = ServiceAddr::new("web", 8080);
        assert_eq!(addr.authority(), "web.roddare:8080");
        assert_eq!(addr.http_url("/a?b=1"), "http://web.roddare:8080/a?b=1");
    }
}
