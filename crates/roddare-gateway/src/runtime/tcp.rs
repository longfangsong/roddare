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
use tokio::time::Instant;

/// How long a client may take for the TLS handshake, its first byte included.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The first byte of a TLS handshake record; a plain HTTP request starts with
/// its method instead.
const TLS_HANDSHAKE_RECORD: u8 = 0x16;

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
            let deadline = Instant::now() + TLS_HANDSHAKE_TIMEOUT;
            // The HTTPS port answers plain HTTP too: a client that speaks it
            // instead of TLS is served like on the HTTP port, and so gets the
            // redirect to HTTPS that its route asks for.
            let plain_http =
                role == TcpRole::Https && starts_with_tls(&stream, deadline).await == Some(false);
            if plain_http {
                http::serve_connection(stream, state, origin(false)).await;
                return;
            }
            let handshake = state.tls().accept(stream);
            let tls = match tokio::time::timeout_at(deadline, handshake).await {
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

/// Whether the client speaks TLS rather than plain HTTP, judged by its first
/// byte. That byte stays in the connection, for either of them to read.
/// `None` when nothing arrived before `deadline`.
async fn starts_with_tls(stream: &TcpStream, deadline: Instant) -> Option<bool> {
    let mut first = [0u8; 1];
    match tokio::time::timeout_at(deadline, stream.peek(&mut first)).await {
        Ok(Ok(1)) => Some(first[0] == TLS_HANDSHAKE_RECORD),
        // Closed or failed: the handshake is the one to report it.
        Ok(_) => Some(true),
        Err(_) => None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, Ports};
    use std::net::Ipv4Addr;
    use std::path::Path;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    const HTTP_PORT: u16 = 18080;
    const HTTPS_PORT: u16 = 18443;

    /// A gateway serving `localhost` from the fixture's manual certificate.
    fn state() -> Arc<GatewayState> {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let yaml = format!(
            "\
http:
  routes:
    - host: localhost
      service: site
      port: 3000
      tls:
        mode: manual
        cert: {}
        key: {}
",
            fixtures.join("localhost.crt").display(),
            fixtures.join("localhost.key").display(),
        );
        let config: config::Config = serde_yaml::from_str(&yaml).unwrap();
        let ports = Ports {
            http: HTTP_PORT,
            https: HTTPS_PORT,
        };
        let resolved = config::resolve(config, Path::new("/etc/roddare-gateway"), ports).unwrap();
        Arc::new(GatewayState::new(resolved).unwrap())
    }

    /// A listener whose first connection is handed to `handle_connection`.
    async fn listening(port: u16) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = state();
        let serving = tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            handle_connection(stream, peer, port, state).await;
        });
        (addr, serving)
    }

    #[tokio::test]
    async fn plain_http_on_the_https_port_gets_the_redirect_to_https() {
        let (addr, serving) = listening(HTTPS_PORT).await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /path?q=1 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8(response).unwrap().to_ascii_lowercase();
        assert!(response.starts_with("http/1.1 301"), "{response}");
        assert!(
            response.contains(&format!(
                "location: https://localhost:{HTTPS_PORT}/path?q=1"
            )),
            "{response}"
        );
        serving.await.unwrap();
    }

    #[tokio::test]
    async fn a_tls_client_hello_is_left_to_tls_whole() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let hello = [TLS_HANDSHAKE_RECORD, 0x03, 0x01, 0x00, 0x2f];
        client.write_all(&hello).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let deadline = Instant::now() + TLS_HANDSHAKE_TIMEOUT;
        assert_eq!(starts_with_tls(&stream, deadline).await, Some(true));
        let mut read_back = [0u8; 5];
        stream.peek(&mut read_back).await.unwrap();
        assert_eq!(read_back, hello);
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_says_nothing_is_left_to_the_handshake() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let deadline = Instant::now() + TLS_HANDSHAKE_TIMEOUT;
        assert_eq!(starts_with_tls(&stream, deadline).await, None);
        drop(client);
    }
}
