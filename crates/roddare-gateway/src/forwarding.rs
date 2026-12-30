//! Asking the cluster to carry raw TCP and UDP routes straight to their
//! Services. The gateway always keeps listening and proxying on its own; when
//! the cluster cannot take a plan (the Coordinator is down, or an older cluster
//! has no such endpoint), traffic simply keeps going through the gateway.

use crate::config::ResolvedConfig;
use crate::runtime::GatewayState;
use roddare_sdk::{
    COORDINATOR_NAME, COORDINATOR_PORT, Client, Forwarding, ForwardingPlan, PortProtocol,
};
use std::sync::Arc;
use std::time::Duration;

/// How long to wait before asking again after a refusal or an unreachable
/// Coordinator. What was refused may be a Service that has not been created
/// yet; the gateway keeps working while it waits.
const RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// The routes that need no inspection of their traffic: plain TCP by listening
/// port and UDP. HTTP, HTTPS and HostSNI routes terminate or read the protocol
/// in the gateway and stay there.
pub(crate) fn plan(config: &ResolvedConfig) -> ForwardingPlan {
    let mut forwards: Vec<Forwarding> = Vec::new();
    for route in &config.tcp_routes {
        if route.sni.is_none() {
            forwards.push(Forwarding {
                port: route.listen,
                protocol: PortProtocol::Tcp,
                to_service: route.service.clone(),
                to_port: route.port,
            });
        }
    }
    for route in &config.udp_routes {
        forwards.push(Forwarding {
            port: route.listen,
            protocol: PortProtocol::Udp,
            to_service: route.service.clone(),
            to_port: route.port,
        });
    }
    forwards.sort_by_key(|forward| (forward.port, forward.protocol));
    ForwardingPlan { forwards }
}

pub(crate) async fn run(state: Arc<GatewayState>) {
    // The bare name goes through the `search roddare` suffix directly; the
    // fully-qualified one can make a resolver try `<name>.roddare.roddare`
    // first, which this in-cluster responder does not own.
    let client = Client::at(&format!("http://{COORDINATOR_NAME}:{COORDINATOR_PORT}"));
    let mut submitted: Option<ForwardingPlan> = None;
    let mut last_error: Option<String> = None;
    loop {
        let wanted = plan(&state.config());
        if submitted.as_ref() == Some(&wanted) {
            state.wait_for_config_notify().await;
            continue;
        }
        match client.set_forwarding(&wanted).await {
            Ok(()) => {
                if last_error.take().is_some() || !wanted.forwards.is_empty() {
                    log!(
                        "raw TCP/UDP forwarding handed to the cluster: {} route(s)",
                        wanted.forwards.len()
                    );
                }
                submitted = Some(wanted);
            }
            Err(e) => {
                let reason = e.to_string();
                if last_error.as_deref() != Some(reason.as_str()) {
                    log!("raw TCP/UDP forwarding unavailable, keeping the gateway's own: {reason}");
                    last_error = Some(reason);
                }
                tokio::select! {
                    _ = state.wait_for_config_notify() => {},
                    _ = tokio::time::sleep(RETRY_INTERVAL) => {},
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, Ports};

    fn config(yaml: &str) -> ResolvedConfig {
        let raw = serde_yaml::from_str(yaml).unwrap();
        config::resolve(
            raw,
            std::path::Path::new("/etc/roddare-gateway"),
            Ports::default(),
        )
        .unwrap()
    }

    #[test]
    fn only_raw_tcp_and_udp_routes_are_handed_to_the_cluster() {
        // SAFETY: this test is the only one touching this variable.
        unsafe { std::env::set_var("RODDARE_GATEWAY_TEST_TOKEN", "test-token") };
        let resolved = config(
            "\
base_domain: example.com
certificates_from: {service: certs, token_env: RODDARE_GATEWAY_TEST_TOKEN}
http:
  routes:
    - host: a.test
      service: web
      port: 80
tcp:
  routes:
    - listen: 5432
      service: db
      port: 5432
    - listen: 8443
      sni: db.test
      service: db
      port: 5433
    - listen: 9000
      subdomain: true
      service: admin
      port: 9000
udp:
  routes:
    - listen: 5353
      service: dns
      port: 53
",
        );
        let plan = plan(&resolved);
        assert_eq!(
            plan.forwards,
            vec![
                Forwarding {
                    port: 5353,
                    protocol: PortProtocol::Udp,
                    to_service: "dns".into(),
                    to_port: 53,
                },
                Forwarding {
                    port: 5432,
                    protocol: PortProtocol::Tcp,
                    to_service: "db".into(),
                    to_port: 5432,
                },
            ]
        );
    }

    #[test]
    fn a_config_with_no_raw_routes_hands_over_an_empty_plan() {
        let resolved = config("http: { routes: [] }");
        assert!(plan(&resolved).forwards.is_empty());
    }
}
