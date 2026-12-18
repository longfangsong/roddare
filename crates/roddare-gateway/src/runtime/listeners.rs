//! Listener bookkeeping: bind new ports, drop removed ones, keep the rest.

use crate::config::{Listener, ResolvedConfig};
use crate::runtime::{GatewayState, tcp, udp};
use anyhow::{Context, Result};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, UdpSocket};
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
}

impl ListenerSet {
    pub async fn prepare(&self, config: &ResolvedConfig) -> Result<PreparedListeners> {
        let desired = config.listeners();
        let mut bound = Vec::new();
        for key in &desired {
            if self.tasks.contains_key(key) {
                continue;
            }
            // IPv4 for now; IPv6 listeners (dual-stack or [::]) are a future
            // addition.
            match *key {
                Listener::Tcp(port) => {
                    let listener = TcpListener::bind(("0.0.0.0", port))
                        .await
                        .with_context(|| format!("binding TCP port {port}"))?;
                    bound.push((*key, Bound::Tcp(port, listener)));
                }
                Listener::Udp(port) => {
                    let socket = UdpSocket::bind(("0.0.0.0", port))
                        .await
                        .with_context(|| format!("binding UDP port {port}"))?;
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
        }
        for (key, listener) in prepared.bound {
            let handle = match listener {
                Bound::Tcp(port, listener) => {
                    let state = state.clone();
                    tokio::spawn(async move { tcp_accept_loop(port, listener, state).await })
                }
                Bound::Udp(port, socket) => {
                    let state = state.clone();
                    tokio::spawn(async move { udp::serve(port, socket, state).await })
                }
            };
            self.tasks.insert(key, handle);
        }
    }
}

async fn tcp_accept_loop(port: u16, listener: TcpListener, state: Arc<GatewayState>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let state = state.clone();
                tokio::spawn(async move {
                    tcp::handle_connection(stream, port, state).await;
                });
            }
            Err(e) => {
                log!("TCP accept on port {port} failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}
