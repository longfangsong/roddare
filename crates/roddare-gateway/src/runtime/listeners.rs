//! Listener bookkeeping: bind new ports, drop removed ones, keep the rest.

use crate::config::{Listener, ResolvedConfig};
use crate::runtime::{GatewayState, tcp, udp};
use anyhow::{Context, Result, anyhow};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{BTreeSet, HashMap};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::watch;
use tokio::task::JoinHandle;

enum Bound {
    Tcp(u16, TcpListener),
    Udp(u16, UdpSocket),
}

pub(super) struct PreparedListeners {
    desired: BTreeSet<Listener>,
    bound: Vec<(Listener, Bound)>,
}

#[derive(Default)]
pub(super) struct ListenerSet {
    tasks: HashMap<Listener, JoinHandle<()>>,
    udp_routes: HashMap<u16, (String, u16)>,
    udp_resets: HashMap<u16, watch::Sender<u64>>,
}

impl ListenerSet {
    pub async fn prepare(&self, config: &ResolvedConfig) -> Result<PreparedListeners> {
        let desired = config.listeners();
        let mut bound = Vec::new();
        for key in &desired {
            if self.tasks.contains_key(key) {
                continue;
            }
            match *key {
                Listener::Tcp(port) => {
                    let listener = bind_tcp(port).await?;
                    bound.push((*key, Bound::Tcp(port, listener)));
                }
                Listener::Udp(port) => {
                    let socket = bind_udp(port).await?;
                    bound.push((*key, Bound::Udp(port, socket)));
                }
            }
        }
        Ok(PreparedListeners { desired, bound })
    }

    pub fn commit(&mut self, prepared: PreparedListeners, state: &Arc<GatewayState>) {
        let removed: Vec<Listener> = self
            .tasks
            .keys()
            .filter(|key| !prepared.desired.contains(key))
            .copied()
            .collect();
        for key in removed {
            if let Some(handle) = self.tasks.remove(&key) {
                handle.abort();
            }
            if let Listener::Udp(port) = key {
                self.udp_routes.remove(&port);
                self.udp_resets.remove(&port);
            }
        }
        let config = state.config();
        for key in &prepared.desired {
            if !self.tasks.contains_key(key) {
                continue;
            }
            if let Listener::Udp(port) = *key
                && let Some(route) = config.udp_route(port)
            {
                let route = (route.service.clone(), route.port);
                if self.udp_routes.get(&port) != Some(&route) {
                    self.udp_routes.insert(port, route);
                    if let Some(reset) = self.udp_resets.get(&port) {
                        reset.send_modify(|generation| {
                            *generation = generation.wrapping_add(1);
                        });
                    }
                }
            }
        }
        for (key, listener) in prepared.bound {
            let handle = match listener {
                Bound::Tcp(port, listener) => {
                    let state = state.clone();
                    tokio::spawn(async move { tcp_accept_loop(port, listener, state).await })
                }
                Bound::Udp(port, socket) => {
                    let state = state.clone();
                    let (reset_tx, reset_rx) = watch::channel(0u64);
                    if let Some(route) = config.udp_route(port) {
                        self.udp_routes
                            .insert(port, (route.service.clone(), route.port));
                    }
                    self.udp_resets.insert(port, reset_tx);
                    tokio::spawn(async move { udp::serve(port, socket, state, reset_rx).await })
                }
            };
            self.tasks.insert(key, handle);
        }
    }
}

/// Bind a dual-stack TCP listener (`[::]` with `IPV6_V6ONLY` off), falling
/// back to IPv4 only on hosts where IPv6 is unavailable.
async fn bind_tcp(port: u16) -> Result<TcpListener> {
    match dual_stack_tcp(port) {
        Ok(listener) => Ok(listener),
        Err(v6_err) => match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await {
            Ok(listener) => {
                log!("TCP port {port}: IPv6 unavailable ({v6_err}), listening on IPv4 only");
                Ok(listener)
            }
            Err(v4_err) => Err(anyhow!(
                "binding TCP port {port}: IPv6 dual-stack failed ({v6_err}); IPv4 fallback failed ({v4_err})"
            )),
        },
    }
}

/// Bind a dual-stack UDP listener, falling back to IPv4 only on hosts where
/// IPv6 is unavailable.
async fn bind_udp(port: u16) -> Result<UdpSocket> {
    match dual_stack_udp(port) {
        Ok(socket) => Ok(socket),
        Err(v6_err) => match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).await {
            Ok(socket) => {
                log!("UDP port {port}: IPv6 unavailable ({v6_err}), listening on IPv4 only");
                Ok(socket)
            }
            Err(v4_err) => Err(anyhow!(
                "binding UDP port {port}: IPv6 dual-stack failed ({v6_err}); IPv4 fallback failed ({v4_err})"
            )),
        },
    }
}

fn dual_stack_tcp(port: u16) -> Result<TcpListener> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    // Connections of an earlier listener may still occupy the port: those left by
    // a gateway that was killed, or of a route that was removed and is back.
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into()).with_context(|| format!("binding TCP port {port}"))
}

fn dual_stack_udp(port: u16) -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_only_v6(false)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())?;
    UdpSocket::from_std(socket.into()).with_context(|| format!("binding UDP port {port}"))
}

async fn tcp_accept_loop(port: u16, listener: TcpListener, state: Arc<GatewayState>) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let state = state.clone();
                tokio::spawn(async move {
                    tcp::handle_connection(stream, peer, port, state).await;
                });
            }
            Err(e) => {
                log!("TCP accept on port {port} failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn a_port_with_a_connection_left_on_it_can_be_bound_again() {
        let listener = bind_tcp(0).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _client = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let (_connection, _) = listener.accept().await.unwrap();
        drop(listener);
        assert!(bind_tcp(port).await.is_ok());
    }
}
