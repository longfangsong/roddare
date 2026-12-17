//! roddare-gateway: the official ingress gateway for roddare.
//!
//! It runs as an ordinary Container Service, reads its routes and TLS settings
//! from a YAML file in a Volume, and forwards to Services by their cluster DNS
//! names (`<service>.roddare:<port>`).

mod acme;
mod certs;
mod config;
mod dns;
mod runtime;

use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "roddare-gateway", about = "The roddare ingress gateway")]
struct Cli {
    /// Path to the gateway's YAML configuration file.
    #[arg(
        long,
        env = "RODDARE_GATEWAY_CONFIG",
        default_value = config::DEFAULT_CONFIG_PATH
    )]
    config: PathBuf,

    /// HTTP listener port (defaults to 80; the external Machine port normally
    /// matches it).
    #[arg(long, default_value_t = 80, hide = true)]
    http_port: u16,
    /// HTTPS listener port (defaults to 443).
    #[arg(long, default_value_t = 443, hide = true)]
    https_port: u16,
}

#[tokio::main]
async fn main() -> Result<()> {
    // Both rustls providers can be compiled in by the workspace dependencies;
    // choose one explicitly before any TLS client or server is built.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cli = Cli::parse();
    let run = runtime::run_with_ports(cli.config, cli.http_port, cli.https_port);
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
    eprintln!("roddare-gateway: shutting down");
}
