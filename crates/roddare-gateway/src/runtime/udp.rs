//! UDP forwarding: one datagram in, at most one reply out.

use crate::address::ServiceAddr;
use crate::runtime::GatewayState;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{UdpSocket, lookup_host};

pub(super) async fn serve(port: u16, socket: UdpSocket, state: Arc<GatewayState>) {
    let socket = Arc::new(socket);
    let mut buf = vec![0u8; 65535];
    loop {
        match socket.recv_from(&mut buf).await {
            Ok((len, from)) => {
                let data = buf[..len].to_vec();
                let socket = socket.clone();
                let state = state.clone();
                tokio::spawn(async move {
                    let config = state.config();
                    let Some(route) = config.udp_route(port) else {
                        return;
                    };
                    let target = ServiceAddr::new(&route.service, route.port);
                    let authority = target.authority();
                    let Ok(mut addrs) = lookup_host(&authority).await else {
                        return;
                    };
                    let Some(addr) = addrs.next() else {
                        return;
                    };
                    let local = if addr.is_ipv4() {
                        SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0)
                    } else {
                        SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0)
                    };
                    let Ok(upstream) = UdpSocket::bind(local).await else {
                        return;
                    };
                    if upstream.connect(addr).await.is_err() || upstream.send(&data).await.is_err()
                    {
                        return;
                    }
                    let mut reply = vec![0u8; 65535];
                    if let Ok(Ok(n)) =
                        tokio::time::timeout(Duration::from_secs(5), upstream.recv(&mut reply))
                            .await
                    {
                        let _ = socket.send_to(&reply[..n], from).await;
                    }
                });
            }
            Err(e) => {
                log!("UDP receive on port {port} failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}
