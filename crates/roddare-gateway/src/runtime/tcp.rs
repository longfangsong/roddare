//! TCP connections: HTTP, raw TCP forwarding and HostSNI TLS termination.

use crate::address::ServiceAddr;
use crate::config::TcpRole;
use crate::runtime::http::Origin;
use crate::runtime::{GatewayState, http};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

/// How long a client may take for the TLS handshake.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    port: u16,
    state: Arc<GatewayState>,
) {
    let origin = |is_https| Origin {
        // The listeners are dual-stack, where an IPv4 client has a mapped address.
        client: peer.ip().to_canonical(),
        is_https,
    };
    let config = state.config();
    let Some(role) = config.tcp_role(port) else {
        return;
    };
    match role {
        TcpRole::Http => http::serve_connection(stream, state, origin(false)).await,
        TcpRole::Raw => {
            if let Some(route) = config.tcp_route_for(port, None) {
                proxy_raw(stream, &ServiceAddr::new(&route.service, route.port)).await;
            }
        }
        TcpRole::Https | TcpRole::HostSni => {
            let handshake = state.tls().accept(stream);
            let tls = match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, handshake).await {
                Ok(Ok(tls)) => tls,
                Ok(Err(e)) => {
                    log!("TLS handshake on port {port} failed: {e}");
                    return;
                }
                Err(_) => {
                    log!("TLS handshake on port {port} took too long");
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
                http::serve_connection(tls, state, origin(true)).await;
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
