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
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

/// How long a client may take over its TLS handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

type TlsConnection = (tokio_rustls::server::TlsStream<TcpStream>, SocketAddr);

pub struct TlsListener {
    inner: TcpListener,
    acceptor: TlsAcceptor,
    /// Handshakes in progress, each a task of its own: a client that connects and
    /// sends nothing holds up nobody else.
    handshakes: JoinSet<Option<TlsConnection>>,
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
            handshakes: JoinSet::new(),
        })
    }
}

impl Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            tokio::select! {
                Some(finished) = self.handshakes.join_next() => {
                    if let Ok(Some(connection)) = finished {
                        return connection;
                    }
                }
                accepted = self.inner.accept() => match accepted {
                    Ok((stream, addr)) => {
                        self.handshakes.spawn(handshake(self.acceptor.clone(), stream, addr));
                    }
                    Err(e) => {
                        eprintln!("roddare: accept error: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// Complete one client's handshake, or log why it has no connection.
async fn handshake(
    acceptor: TlsAcceptor,
    stream: TcpStream,
    addr: SocketAddr,
) -> Option<TlsConnection> {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
        Ok(Ok(tls)) => Some((tls, addr)),
        Ok(Err(e)) => {
            eprintln!("roddare: TLS handshake with {addr} failed: {e}");
            None
        }
        Err(_) => {
            eprintln!("roddare: TLS handshake with {addr} timed out");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn a_client_that_never_starts_its_handshake_blocks_nobody() {
        let fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/roddare-gateway/tests/fixtures");
        let inner = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = inner.local_addr().unwrap();
        let mut listener = TlsListener::new(
            inner,
            &fixtures.join("localhost.crt"),
            &fixtures.join("localhost.key"),
        )
        .unwrap();
        let _silent = TcpStream::connect(addr).await.unwrap();

        let ca = std::fs::read(fixtures.join("localhost.crt")).unwrap();
        let client = reqwest::Client::builder()
            .tls_danger_accept_invalid_certs(true)
            .add_root_certificate(reqwest::Certificate::from_pem(&ca).unwrap())
            .build()
            .unwrap();
        let request = tokio::spawn(client.get(format!("https://{addr}/")).send());
        let (mut tls, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("the silent client blocks the listener");
        let _ = tls.read(&mut [0u8; 1024]).await.unwrap();
        tls.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
        tls.flush().await.unwrap();
        assert_eq!(request.await.unwrap().unwrap().status(), 204);
    }
}
