//! UDP forwarding: one upstream session per client.

use crate::address::ServiceAddr;
use crate::runtime::GatewayState;
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{UdpSocket, lookup_host};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const MAX_SESSIONS: usize = 1024;
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const RE_RESOLVE_INTERVAL: Duration = Duration::from_secs(30);
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);

struct Session {
    upstream: Arc<UdpSocket>,
    target: SocketAddr,
    route: ServiceAddr,
    last_seen: Arc<Mutex<Instant>>,
    last_resolved: Instant,
    relay: JoinHandle<()>,
}

pub(super) async fn serve(
    port: u16,
    socket: UdpSocket,
    state: Arc<GatewayState>,
    mut reset: watch::Receiver<u64>,
) {
    let socket = Arc::new(socket);
    let mut sessions: HashMap<SocketAddr, Session> = HashMap::new();
    let mut buf = vec![0u8; 65535];
    let mut sweep = tokio::time::interval(SWEEP_INTERVAL);
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            result = socket.recv_from(&mut buf) => match result {
                Ok((len, from)) => {
                    let data = buf[..len].to_vec();
                    handle_datagram(from, &data, port, &socket, &mut sessions, &state).await;
                }
                Err(e) => {
                    log!("UDP receive on port {port} failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            changed = reset.changed() => {
                if changed.is_err() {
                    break;
                }
                clear_sessions(&mut sessions);
            }
            _ = sweep.tick() => {
                sweep_sessions(&socket, &mut sessions).await;
            }
        }
    }
    clear_sessions(&mut sessions);
}

async fn handle_datagram(
    from: SocketAddr,
    data: &[u8],
    port: u16,
    listener: &Arc<UdpSocket>,
    sessions: &mut HashMap<SocketAddr, Session>,
    state: &Arc<GatewayState>,
) {
    let now = Instant::now();
    let mut rebuild = false;
    if let Some(session) = sessions.get_mut(&from) {
        *session.last_seen.lock().unwrap() = now;
        if session.relay.is_finished() {
            rebuild = true;
        } else {
            let target = session.target;
            match session.upstream.send(data).await {
                Ok(_) => return,
                Err(e) => {
                    log!("UDP send to {target} for client {from} failed: {e}");
                    rebuild = true;
                }
            }
        }
    }
    if rebuild {
        remove_session(sessions, from);
    }

    let config = state.config();
    let Some(route) = config.udp_route(port) else {
        return;
    };
    let target = ServiceAddr::new(&route.service, route.port);
    if let Some(session) = create_session(from, &target, Some(data), listener).await {
        insert_session(sessions, from, session);
    }
}

async fn create_session(
    client: SocketAddr,
    route: &ServiceAddr,
    data: Option<&[u8]>,
    listener: &Arc<UdpSocket>,
) -> Option<Session> {
    let addrs = resolve_addresses(route).await;
    for addr in addrs {
        let upstream = match bind_upstream(addr).await {
            Ok(socket) => socket,
            Err(e) => {
                log!("UDP connect to {addr} failed: {e}");
                continue;
            }
        };
        if let Some(data) = data
            && let Err(e) = upstream.send(data).await
        {
            log!("UDP send to {addr} failed: {e}");
            continue;
        }
        let upstream = Arc::new(upstream);
        let last_seen = Arc::new(Mutex::new(Instant::now()));
        let relay = spawn_relay(
            upstream.clone(),
            listener.clone(),
            client,
            last_seen.clone(),
        );
        return Some(Session {
            upstream,
            target: addr,
            route: route.clone(),
            last_seen,
            last_resolved: Instant::now(),
            relay,
        });
    }
    None
}

async fn resolve_addresses(route: &ServiceAddr) -> Vec<SocketAddr> {
    let authority = route.authority();
    match lookup_host(&authority).await {
        Ok(addrs) => addrs.collect(),
        Err(e) => {
            log!("UDP resolve {authority} failed: {e}");
            Vec::new()
        }
    }
}

async fn bind_upstream(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let local = if addr.is_ipv4() {
        SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0)
    } else {
        SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0)
    };
    let upstream = UdpSocket::bind(local).await?;
    upstream.connect(addr).await?;
    Ok(upstream)
}

fn spawn_relay(
    upstream: Arc<UdpSocket>,
    listener: Arc<UdpSocket>,
    client: SocketAddr,
    last_seen: Arc<Mutex<Instant>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut reply = vec![0u8; 65535];
        loop {
            match upstream.recv(&mut reply).await {
                Ok(n) => {
                    *last_seen.lock().unwrap() = Instant::now();
                    if let Err(e) = listener.send_to(&reply[..n], client).await {
                        log!("UDP reply to {client} failed: {e}");
                        break;
                    }
                }
                Err(e) => {
                    log!("UDP receive from upstream for {client} failed: {e}");
                    break;
                }
            }
        }
    })
}

fn insert_session(
    sessions: &mut HashMap<SocketAddr, Session>,
    client: SocketAddr,
    session: Session,
) {
    if let Some(old) = sessions.insert(client, session) {
        old.relay.abort();
    }
    if sessions.len() > MAX_SESSIONS {
        let victim = sessions
            .iter()
            .min_by_key(|(_, session)| last_seen_of(session))
            .map(|(&client, _)| client);
        if let Some(victim) = victim {
            remove_session(sessions, victim);
        }
    }
}

fn remove_session(sessions: &mut HashMap<SocketAddr, Session>, client: SocketAddr) {
    if let Some(session) = sessions.remove(&client) {
        session.relay.abort();
    }
}

fn clear_sessions(sessions: &mut HashMap<SocketAddr, Session>) {
    for (_, session) in sessions.drain() {
        session.relay.abort();
    }
}

fn last_seen_of(session: &Session) -> Instant {
    *session.last_seen.lock().unwrap()
}

async fn sweep_sessions(listener: &Arc<UdpSocket>, sessions: &mut HashMap<SocketAddr, Session>) {
    let now = Instant::now();
    let expired: Vec<SocketAddr> = sessions
        .iter()
        .filter(|(_, session)| now.duration_since(last_seen_of(session)) >= SESSION_IDLE_TIMEOUT)
        .map(|(&client, _)| client)
        .collect();
    for client in expired {
        remove_session(sessions, client);
    }

    let due: Vec<(SocketAddr, ServiceAddr, SocketAddr)> = sessions
        .iter()
        .filter(|(_, session)| now.duration_since(session.last_resolved) >= RE_RESOLVE_INTERVAL)
        .map(|(&client, session)| (client, session.route.clone(), session.target))
        .collect();
    for (client, route, old_target) in due {
        if let Some(session) = sessions.get_mut(&client) {
            session.last_resolved = Instant::now();
        }
        let addrs = resolve_addresses(&route).await;
        let Some(&new_target) = addrs.first() else {
            continue;
        };
        if new_target == old_target {
            continue;
        }
        let mut rebuilt = None;
        for addr in addrs {
            if addr == old_target {
                continue;
            }
            match bind_upstream(addr).await {
                Ok(socket) => {
                    rebuilt = Some((socket, addr));
                    break;
                }
                Err(e) => {
                    log!("UDP connect to {addr} failed: {e}");
                }
            }
        }
        let Some((socket, target)) = rebuilt else {
            continue;
        };
        let upstream = Arc::new(socket);
        let last_seen = match sessions.get(&client) {
            Some(session) => session.last_seen.clone(),
            None => Arc::new(Mutex::new(Instant::now())),
        };
        let relay = spawn_relay(
            upstream.clone(),
            listener.clone(),
            client,
            last_seen.clone(),
        );
        let session = Session {
            upstream,
            target,
            route,
            last_seen,
            last_resolved: Instant::now(),
            relay,
        };
        insert_session(sessions, client, session);
    }
}
