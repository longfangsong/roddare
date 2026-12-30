//! Starting the Coordinator: the state it starts from, and the addresses it
//! listens on. Outsiders use the external listener the operator chose; Instances
//! reach the Coordinator on this Machine's bridge gateways (ADR 0008).

use super::{CoordinatorAppService, CoordinatorAppServiceRef, router, state_file};
use crate::infra::access_key_file;
use crate::infra::network;
use crate::infra::random::random_token;
use crate::infra::tls::TlsListener;
use anyhow::{Context, Result};
use axum::Router;
use roddare_sdk::COORDINATOR_PORT;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;

pub struct Config {
    /// The Machine this Coordinator runs on.
    pub machine: String,
    /// Where the external listener binds.
    pub listen: SocketAddr,
    /// The state file (ADR 0003).
    pub state_path: PathBuf,
    /// Serve the external listener over TLS with these.
    pub tls: Option<TlsFiles>,
}

/// A certificate and its key, both PEM files.
type TlsFiles = (PathBuf, PathBuf);

/// How the Keeper in the same process reaches the Coordinator.
pub struct LocalAccess {
    pub url: String,
    pub access_key: String,
}

/// Start serving in the background. The first start creates an Access key and
/// prints it.
pub async fn start(cfg: Config) -> Result<LocalAccess> {
    let Config {
        machine,
        listen,
        state_path,
        tls,
    } = cfg;
    let mut desired = state_file::load(&state_path).await?;
    if desired.access_keys.is_empty() {
        let key = random_token()?;
        desired.create_access_key("default".to_string(), &key)?;
        state_file::save(&state_path, &desired).await?;
        println!("Access key 'default': {key}");
        // The standard local key file is what the install script's service and a
        // local command line read; a Machine that will not let the Coordinator
        // write it still runs, its commands just have to be told the key.
        if let Err(e) = access_key_file::save(&key) {
            eprintln!(
                "roddare: could not save the Access key to {}: {e:#}; pass --access-key or set RODDARE_ACCESS_KEY_FILE",
                access_key_file::path().display()
            );
        }
    }

    let port = listen.port();
    let coord = Arc::new(CoordinatorAppService::new(
        state_path.clone(),
        desired,
        machine,
        port,
    ));
    let app = router(coord.clone());
    let scheme = scheme(&tls);

    if listen.ip().is_unspecified() && port == COORDINATOR_PORT {
        // The internal listener owns the bridge gateways on port 7777, so the
        // external wildcard binds both loopbacks now and both LAN addresses
        // once the Keeper reports them (ADR 0008, ADR 0013).
        let v4_loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let listener = TcpListener::bind(v4_loopback)
            .await
            .with_context(|| format!("binding {v4_loopback}"))?;
        spawn_external_listener(app.clone(), listener, tls.clone());
        let v6_loopback = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port);
        match TcpListener::bind(v6_loopback).await {
            Ok(listener) => spawn_external_listener(app.clone(), listener, tls.clone()),
            Err(e) => eprintln!(
                "roddare: external IPv6 loopback listener unavailable ({v6_loopback}): {e}"
            ),
        }
        tokio::spawn(listen_on_lan(coord.clone(), app.clone(), port, tls));
    } else {
        let listener = TcpListener::bind(listen)
            .await
            .with_context(|| format!("binding {listen}"))?;
        spawn_external_listener(app.clone(), listener, tls);
    }
    tokio::spawn(listen_on_gateways(coord.clone(), app));

    eprintln!(
        "roddare: Coordinator listening on {listen}, state file {}",
        state_path.display()
    );

    // A wildcard listen address binds loopback for the local Keeper; an explicit
    // one is reached at that address.
    let url = if listen.ip().is_unspecified() {
        format!("{scheme}://127.0.0.1:{port}")
    } else {
        format!("{scheme}://{}:{port}", url_host(listen.ip()))
    };
    Ok(LocalAccess {
        url,
        access_key: coord.issue_local_keeper_key()?,
    })
}

/// Listen on this Machine's LAN addresses, each once its Keeper has reported it.
async fn listen_on_lan(
    coord: CoordinatorAppServiceRef,
    router: Router,
    port: u16,
    tls: Option<TlsFiles>,
) {
    let scheme = scheme(&tls);
    let mut bound_v4 = false;
    let mut bound_v6 = false;
    loop {
        if !bound_v4 && let Some(ipv4) = coord.own_lan_ipv4().await {
            let addr = SocketAddr::new(IpAddr::V4(ipv4), port);
            if let Ok(listener) = TcpListener::bind(addr).await {
                eprintln!("roddare: external LAN listener on {scheme}://{addr}");
                spawn_external_listener(router.clone(), listener, tls.clone());
                bound_v4 = true;
            }
        }
        if !bound_v6 && let Some(ipv6) = coord.own_lan_ipv6().await {
            let addr = SocketAddr::new(IpAddr::V6(ipv6), port);
            if let Ok(listener) = TcpListener::bind(addr).await {
                eprintln!("roddare: external LAN listener on {scheme}://{addr}");
                spawn_external_listener(router.clone(), listener, tls.clone());
                bound_v6 = true;
            }
        }
        if bound_v4 && bound_v6 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Internal listeners: always on this Machine's bridge gateways, once its subnet
/// index is known and the bridges exist (ADR 0008, ADR 0013).
async fn listen_on_gateways(coord: CoordinatorAppServiceRef, router: Router) {
    let mut bound_v4 = false;
    let mut bound_v6 = false;
    loop {
        if let Some(index) = coord.own_subnet_index().await {
            if !bound_v4 {
                let addr: SocketAddr =
                    format!("{}:{COORDINATOR_PORT}", network::gateway_ipv4_for(index))
                        .parse()
                        .expect("bridge gateway address");
                if let Ok(listener) = TcpListener::bind(addr).await {
                    eprintln!("roddare: Coordinator internal listener on http://{addr}");
                    spawn_internal_listener(router.clone(), listener);
                    bound_v4 = true;
                }
            }
            if !bound_v6 && coord.own_lan_ipv6().await.is_some() {
                let addr: SocketAddr =
                    format!("[{}]:{COORDINATOR_PORT}", network::gateway_ipv6_for(index))
                        .parse()
                        .expect("IPv6 bridge gateway address");
                if let Ok(listener) = TcpListener::bind(addr).await {
                    eprintln!("roddare: Coordinator internal listener on http://{addr}");
                    spawn_internal_listener(router.clone(), listener);
                    bound_v6 = true;
                }
            }
        }
        if bound_v4 && bound_v6 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The URL scheme of the external listeners. The internal ones have no TLS.
fn scheme(tls: &Option<TlsFiles>) -> &'static str {
    if tls.is_some() { "https" } else { "http" }
}

/// Format an IP for a URL authority: IPv6 addresses need brackets.
fn url_host(addr: IpAddr) -> String {
    match addr {
        IpAddr::V4(ipv4) => ipv4.to_string(),
        IpAddr::V6(ipv6) => format!("[{ipv6}]"),
    }
}

/// Spawn the serving task for one external listener.
fn spawn_external_listener(router: Router, listener: TcpListener, tls: Option<TlsFiles>) {
    tokio::spawn(async move {
        if let Err(e) = serve_external(router, listener, tls).await {
            eprintln!("roddare: external Coordinator listener stopped: {e:#}");
        }
    });
}

/// Spawn the serving task for one internal listener.
fn spawn_internal_listener(router: Router, listener: TcpListener) {
    tokio::spawn(async move {
        let make = router.into_make_service_with_connect_info::<SocketAddr>();
        if let Err(e) = axum::serve(listener, make).await {
            eprintln!("roddare: internal Coordinator listener stopped: {e:#}");
        }
    });
}

/// Serve the external listener, with TLS when the operator supplied a
/// certificate and key.
async fn serve_external(
    router: Router,
    listener: TcpListener,
    tls: Option<TlsFiles>,
) -> Result<()> {
    let make = router.into_make_service_with_connect_info::<SocketAddr>();
    match tls {
        Some((cert, key)) => {
            use axum::serve::ListenerExt;
            let listener = TlsListener::new(listener, &cert, &key)?;
            let listener = listener.tap_io(|_| {});
            axum::serve(listener, make)
                .await
                .context("external TLS Coordinator server error")
        }
        None => axum::serve(listener, make)
            .await
            .context("external Coordinator server error"),
    }
}
