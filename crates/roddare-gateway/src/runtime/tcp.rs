//! TCP connections: HTTP, raw TCP forwarding and HostSNI TLS termination.

use crate::address::ServiceAddr;
use crate::config::TcpRole;
use crate::runtime::{GatewayState, http};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

pub(super) async fn handle_connection(stream: TcpStream, port: u16, state: Arc<GatewayState>) {
    let config = state.config();
    let Some(role) = config.tcp_role(port) else {
        return;
    };
    match role {
        TcpRole::Http => http::serve_connection(stream, state, false).await,
        TcpRole::Raw => {
            if let Some(route) = config.tcp_route_for(port, None) {
                proxy_raw(stream, &ServiceAddr::new(&route.service, route.port)).await;
            }
        }
        TcpRole::Https | TcpRole::HostSni => {
            let tls = match state.tls().accept(stream).await {
                Ok(tls) => tls,
                Err(e) => {
                    log!("TLS handshake on port {port} failed: {e}");
                    return;
                }
            };
            let sni = tls
                .get_ref()
                .1
                .server_name()
                .map(|name| name.to_ascii_lowercase());
            if let Some(route) = config.tcp_route_for(port, sni.as_deref()) {
                proxy_raw(tls, &ServiceAddr::new(&route.service, route.port)).await;
            } else if role == TcpRole::Https {
                http::serve_connection(tls, state, true).await;
            }
        }
    }
}

async fn proxy_raw<S>(mut client: S, target: &ServiceAddr)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let authority = target.authority();
    let mut upstream = match TcpStream::connect(&authority).await {
        Ok(stream) => stream,
        Err(e) => {
            log!("cannot connect to {target}: {e}");
            return;
        }
    };
    if let Err(e) = tokio::io::copy_bidirectional(&mut client, &mut upstream).await {
        log!("proxy {target} ended: {e}");
    }
}
