//! Optional TLS for the Coordinator's external listener: an operator-provided
//! certificate and key, loaded once into a `TlsListener` that axum can serve.

use anyhow::{Context, Result, bail};
use axum::serve::Listener;
use roddare_wire::pem;
use rustls::ServerConfig;
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

pub struct TlsListener {
    inner: TcpListener,
    acceptor: TlsAcceptor,
}

impl TlsListener {
    pub fn new(inner: TcpListener, cert_path: &Path, key_path: &Path) -> Result<Self> {
        let cert_pem = std::fs::read_to_string(cert_path)
            .with_context(|| format!("reading TLS certificate {}", cert_path.display()))?;
        let key_pem = std::fs::read_to_string(key_path)
            .with_context(|| format!("reading TLS key {}", key_path.display()))?;

        let certs: Vec<CertificateDer<'static>> = pem::blocks(&cert_pem, "CERTIFICATE")
            .into_iter()
            .map(CertificateDer::from)
            .collect();
        if certs.is_empty() {
            bail!("no CERTIFICATE block in {}", cert_path.display());
        }

        let key = if let Some(bytes) = pem::blocks(&key_pem, "PRIVATE KEY").into_iter().next() {
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(bytes))
        } else if let Some(bytes) = pem::blocks(&key_pem, "RSA PRIVATE KEY").into_iter().next() {
            PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(bytes))
        } else if let Some(bytes) = pem::blocks(&key_pem, "EC PRIVATE KEY").into_iter().next() {
            PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(bytes))
        } else {
            bail!("no private key block in {}", key_path.display());
        };

        let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("selecting TLS protocol versions")?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .context("building TLS server config")?;
        Ok(TlsListener {
            inner,
            acceptor: TlsAcceptor::from(std::sync::Arc::new(config)),
        })
    }
}

impl Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => match self.acceptor.accept(stream).await {
                    Ok(tls) => return (tls, addr),
                    Err(e) => {
                        eprintln!("roddare: TLS handshake failed: {e}");
                        continue;
                    }
                },
                Err(e) => {
                    eprintln!("roddare: accept error: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}
