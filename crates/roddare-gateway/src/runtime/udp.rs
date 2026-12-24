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

/// Which of a Service's addresses to use. Sending a datagram succeeds whether or
/// not anything listens there, so only what comes back tells: a Service may answer
/// on just one of its IPv4 and IPv6 addresses.
#[derive(Debug, Default)]
struct Experience {
    /// The address that last answered.
    answered: Option<SocketAddr>,
    /// The address that last refused a datagram.
    refused: Option<SocketAddr>,
}

impl Experience {
    fn note_answer(&mut self, addr: SocketAddr) {
        self.answered = Some(addr);
        if self.refused == Some(addr) {
            self.refused = None;
        }
    }

    fn note_refusal(&mut self, addr: SocketAddr) {
        self.refused = Some(addr);
        if self.answered == Some(addr) {
            self.answered = None;
        }
    }

    /// `addrs` in the order to try them: the one that answered first, the one that
    /// refused last. Only the latest refusal counts, so while a Service is down
    /// its addresses take turns.
    fn order(&self, mut addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
        addrs.sort_by_key(|addr| {
            if self.answered == Some(*addr) {
                0
            } else if self.refused == Some(*addr) {
                2
            } else {
                1
            }
        });
        addrs
    }
}

type SharedExperience = Arc<Mutex<Experience>>;

struct Session {
    upstream: Arc<UdpSocket>,
    target: SocketAddr,
    route: ServiceAddr,
    last_seen: Arc<Mutex<Instant>>,
    last_resolved: Instant,
    relay: JoinHandle<()>,
}

/// The relay holds the listening socket, so one that outlived its session would
/// keep the port bound.
impl Drop for Session {
    fn drop(&mut self) {
        self.relay.abort();
    }
}

pub(super) async fn serve(
    port: u16,
    socket: UdpSocket,
    state: Arc<GatewayState>,
    mut reset: watch::Receiver<u64>,
) {
    let socket = Arc::new(socket);
    let mut sessions: HashMap<SocketAddr, Session> = HashMap::new();
    let mut experience = SharedExperience::default();
    let mut buf = vec![0u8; 65535];
    let mut sweep = tokio::time::interval(SWEEP_INTERVAL);
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            result = socket.recv_from(&mut buf) => match result {
                Ok((len, from)) => {
                    let data = buf[..len].to_vec();
                    handle_datagram(from, &data, port, &socket, &mut sessions, &experience, &state)
                        .await;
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
                sessions.clear();
                experience = SharedExperience::default();
            }
            _ = sweep.tick() => {
                sweep_sessions(&socket, &mut sessions, &experience).await;
            }
        }
    }
}

async fn handle_datagram(
    from: SocketAddr,
    data: &[u8],
    port: u16,
    listener: &Arc<UdpSocket>,
    sessions: &mut HashMap<SocketAddr, Session>,
    experience: &SharedExperience,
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
                    experience.lock().unwrap().note_refusal(target);
                    rebuild = true;
                }
            }
        }
    }
    if rebuild {
        sessions.remove(&from);
    }

    let config = state.config();
    let Some(route) = config.udp_route(port) else {
        return;
    };
    let target = ServiceAddr::new(&route.service, route.port);
    let addrs = resolve_addresses(&target).await;
    let addrs = experience.lock().unwrap().order(addrs);
    let last_seen = Arc::new(Mutex::new(now));
    if let Some(session) = create_session(
        from,
        &target,
        addrs,
        Some(data),
        last_seen,
        listener,
        experience,
    )
    .await
    {
        insert_session(sessions, from, session);
    }
}

/// A session to the first of `addrs` that can be used, having sent it `data`.
async fn create_session(
    client: SocketAddr,
    route: &ServiceAddr,
    addrs: Vec<SocketAddr>,
    data: Option<&[u8]>,
    last_seen: Arc<Mutex<Instant>>,
    listener: &Arc<UdpSocket>,
    experience: &SharedExperience,
) -> Option<Session> {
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
        let relay = spawn_relay(
            upstream.clone(),
            addr,
            listener.clone(),
            client,
            last_seen.clone(),
            experience.clone(),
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
    target: SocketAddr,
    listener: Arc<UdpSocket>,
    client: SocketAddr,
    last_seen: Arc<Mutex<Instant>>,
    experience: SharedExperience,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut reply = vec![0u8; 65535];
        loop {
            match upstream.recv(&mut reply).await {
                Ok(n) => {
                    *last_seen.lock().unwrap() = Instant::now();
                    experience.lock().unwrap().note_answer(target);
                    if let Err(e) = listener.send_to(&reply[..n], client).await {
                        log!("UDP reply to {client} failed: {e}");
                        break;
                    }
                }
                Err(e) => {
                    log!("UDP receive from {target} for client {client} failed: {e}");
                    experience.lock().unwrap().note_refusal(target);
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
    sessions.insert(client, session);
    if sessions.len() > MAX_SESSIONS {
        let victim = sessions
            .iter()
            .min_by_key(|(_, session)| last_seen_of(session))
            .map(|(&client, _)| client);
        if let Some(victim) = victim {
            sessions.remove(&victim);
        }
    }
}

fn last_seen_of(session: &Session) -> Instant {
    *session.last_seen.lock().unwrap()
}

/// Drop the sessions nobody uses, and move those whose Service has moved.
async fn sweep_sessions(
    listener: &Arc<UdpSocket>,
    sessions: &mut HashMap<SocketAddr, Session>,
    experience: &SharedExperience,
) {
    let now = Instant::now();
    sessions.retain(|_, session| now.duration_since(last_seen_of(session)) < SESSION_IDLE_TIMEOUT);

    let due: Vec<SocketAddr> = sessions
        .iter()
        .filter(|(_, session)| now.duration_since(session.last_resolved) >= RE_RESOLVE_INTERVAL)
        .map(|(&client, _)| client)
        .collect();
    for client in due {
        let Some(session) = sessions.get_mut(&client) else {
            continue;
        };
        session.last_resolved = Instant::now();
        let route = session.route.clone();
        let addrs = resolve_addresses(&route).await;
        // Not merely the first: the session may be on the one that answers.
        if addrs.contains(&session.target) {
            continue;
        }
        let last_seen = session.last_seen.clone();
        let addrs = experience.lock().unwrap().order(addrs);
        if let Some(moved) =
            create_session(client, &route, addrs, None, last_seen, listener, experience).await
        {
            insert_session(sessions, client, moved);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    #[test]
    fn an_address_that_refused_is_tried_last_and_one_that_answered_first() {
        let (v6, v4) = (addr("[fe00:5::2]:53"), addr("10.5.0.2:53"));
        let resolved = || vec![v6, v4];
        let mut experience = Experience::default();
        assert_eq!(experience.order(resolved()), [v6, v4]);
        experience.note_refusal(v6);
        assert_eq!(experience.order(resolved()), [v4, v6]);
        experience.note_answer(v4);

        // While the Service restarts both refuse. It is found again however long
        // that takes, because the two take turns.
        experience.note_refusal(v4);
        assert_eq!(experience.order(resolved()), [v6, v4]);
        experience.note_refusal(v6);
        assert_eq!(experience.order(resolved()), [v4, v6]);
    }

    #[tokio::test]
    async fn a_dropped_session_lets_go_of_the_listening_socket() {
        let bind = || UdpSocket::bind((Ipv4Addr::LOCALHOST, 0));
        let listener = Arc::new(bind().await.unwrap());
        let service = bind().await.unwrap();
        let session = create_session(
            addr("127.0.0.1:9"),
            &ServiceAddr::new("dns", 53),
            vec![service.local_addr().unwrap()],
            None,
            Arc::new(Mutex::new(Instant::now())),
            &listener,
            &SharedExperience::default(),
        )
        .await
        .unwrap();
        tokio::task::yield_now().await;
        assert_eq!(Arc::strong_count(&listener), 2);

        drop(session);
        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&listener) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the relay still holds the listening socket");
    }
}
