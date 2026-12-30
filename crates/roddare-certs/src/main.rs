//! roddare-certs: the certificate Service for roddare.
//!
//! It runs as an ordinary Container Service, gets certificates over ACME, keeps
//! them in a Volume, and hands them out two ways: into a Secret for a Service
//! that mounts it as a file, and over a small HTTP API for a program that knows
//! it (docs/certs.md).

#[macro_use]
mod log;
mod acme;
mod api;
mod certs;
mod challenges;
mod config;
mod hostname;
mod http;
mod private_file;
mod runtime;
mod secrets;
mod volume;

use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "roddare-certs", about = "Certificates for roddare Services")]
struct Cli {
    /// Path to the certificate Service's YAML configuration file.
    #[arg(
        long,
        env = "RODDARE_CERTS_CONFIG",
        default_value = config::DEFAULT_CONFIG_PATH
    )]
    config: PathBuf,

    /// HTTP listener port: ACME HTTP-01 challenges and the certificate API
    /// (defaults to 80; the CA looks at the host's port 80).
    #[arg(long, default_value_t = 80)]
    http_port: u16,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = config::load(&cli.config)?;
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", cli.http_port))
        .await
        .map_err(|e| anyhow::anyhow!("binding port {}: {e}", cli.http_port))?;
    let run = runtime::run(config, listener, roddare_sdk::Client::in_cluster());
    tokio::select! {
        result = run => result,
        _ = shutdown_signal() => Ok(()),
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).expect("register SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    log!("shutting down");
}
