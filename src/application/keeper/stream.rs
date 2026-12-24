//! The Keeper's long-lived bidirectional stream to the Coordinator.
//!
//! The Keeper opens it with an ordinary HTTP POST whose request body and
//! response body are both streamed as newline-delimited JSON. That keeps ADR
//! 0001 intact (Keepers initiate every connection) while giving the
//! Coordinator a reverse path for on-demand operations such as `exec`.

use super::CoordinatorClient;
use crate::infra::container;
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use bytes::Bytes;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

/// Messages the Coordinator sends down a Keeper's stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoordinatorMessage {
    Hello,
    ExecStart {
        id: u64,
        service: String,
        command: Vec<String>,
        #[serde(default)]
        tty: bool,
        #[serde(default)]
        interactive: bool,
    },
    ExecStdin {
        id: u64,
        /// Base64-encoded bytes to write to the command's stdin.
        data: String,
    },
    ExecCloseStdin {
        id: u64,
    },
    ExecCancel {
        id: u64,
    },
    LogsRequest {
        id: u64,
        service: String,
        #[serde(default)]
        previous: bool,
    },
}

/// Which output stream a chunk of an exec came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecOutputStream {
    Stdout,
    Stderr,
}

/// Messages a Keeper sends up its stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KeeperMessage {
    Hello,
    ExecOutput {
        id: u64,
        stream: ExecOutputStream,
        /// Base64-encoded output bytes.
        data: String,
    },
    ExecFinished {
        id: u64,
        exit_code: i32,
    },
    ExecFailed {
        id: u64,
        message: String,
    },
    LogsResult {
        id: u64,
        logs: String,
    },
    LogsFailed {
        id: u64,
        message: String,
    },
}

enum StdinCommand {
    Data(Vec<u8>),
    Close,
    Cancel,
}

type RunningExecs = Arc<tokio::sync::Mutex<HashMap<u64, mpsc::UnboundedSender<StdinCommand>>>>;

impl CoordinatorClient {
    /// Open one stream and keep reading commands until the Coordinator closes it.
    /// The caller reconnects in a loop after this returns.
    pub(super) async fn run_stream(&self) -> Result<()> {
        let cfg = &self.cfg;
        let (out_tx, out_rx) = mpsc::unbounded_channel::<Bytes>();
        let _ = out_tx.send(encode_message(&KeeperMessage::Hello)?);
        let body_stream = futures_util::stream::unfold(out_rx, |mut rx| async move {
            rx.recv()
                .await
                .map(|chunk| (Ok::<_, std::io::Error>(chunk), rx))
        });
        let url = format!("{}/api/v1/machines/{}/stream", cfg.coordinator, cfg.machine);
        let mut request = self
            .http
            .post(&url)
            .body(reqwest::Body::wrap_stream(body_stream));
        if let Some(key) = &cfg.access_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.context("opening Coordinator stream")?;
        if !response.status().is_success() {
            bail!(
                "stream rejected: HTTP {} {}",
                response.status(),
                response.text().await.unwrap_or_default()
            );
        }

        let running: RunningExecs = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        let mut stream = response.bytes_stream();
        let mut buffer = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("reading Coordinator stream")?;
            buffer.extend_from_slice(&chunk);
            while let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=pos).collect();
                let line = &line[..line.len() - 1];
                if line.is_empty() {
                    continue;
                }
                let message: CoordinatorMessage =
                    serde_json::from_slice(line).context("parsing Coordinator stream message")?;
                handle_coordinator_message(message, &out_tx, &running, &cfg.state_dir).await;
            }
        }

        // The stream is gone, so no result can reach the Coordinator any more;
        // stop any commands still attached to it.
        let mut running = running.lock().await;
        for (_, tx) in running.drain() {
            let _ = tx.send(StdinCommand::Cancel);
        }
        bail!("Coordinator closed the stream")
    }
}

fn encode_message<T: Serialize>(message: &T) -> Result<Bytes> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    Ok(Bytes::from(line))
}

fn send_message(out_tx: &mpsc::UnboundedSender<Bytes>, message: &KeeperMessage) -> Result<()> {
    let bytes = encode_message(message)?;
    out_tx
        .send(bytes)
        .map_err(|_| anyhow::anyhow!("Coordinator stream closed"))
}

async fn handle_coordinator_message(
    message: CoordinatorMessage,
    out_tx: &mpsc::UnboundedSender<Bytes>,
    running: &RunningExecs,
    state_dir: &Path,
) {
    match message {
        CoordinatorMessage::Hello => {}
        CoordinatorMessage::ExecStart {
            id,
            service,
            command,
            tty,
            interactive,
        } => {
            let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
            running.lock().await.insert(id, stdin_tx);
            let out_tx = out_tx.clone();
            let running = running.clone();
            tokio::spawn(async move {
                run_exec(
                    id,
                    service,
                    command,
                    tty,
                    interactive,
                    stdin_rx,
                    out_tx.clone(),
                )
                .await;
                running.lock().await.remove(&id);
            });
        }
        CoordinatorMessage::ExecStdin { id, data } => {
            let data = match base64::engine::general_purpose::STANDARD.decode(data.as_bytes()) {
                Ok(data) => data,
                Err(e) => {
                    let _ = send_message(
                        out_tx,
                        &KeeperMessage::ExecFailed {
                            id,
                            message: format!("invalid stdin encoding: {e}"),
                        },
                    );
                    return;
                }
            };
            if let Some(tx) = running.lock().await.get(&id) {
                let _ = tx.send(StdinCommand::Data(data));
            }
        }
        CoordinatorMessage::ExecCloseStdin { id } => {
            if let Some(tx) = running.lock().await.get(&id) {
                let _ = tx.send(StdinCommand::Close);
            }
        }
        CoordinatorMessage::ExecCancel { id } => {
            if let Some(tx) = running.lock().await.get(&id) {
                let _ = tx.send(StdinCommand::Cancel);
            }
        }
        CoordinatorMessage::LogsRequest {
            id,
            service,
            previous,
        } => match crate::infra::logs::read_instance_log(state_dir, &service, previous) {
            Ok(logs) => {
                let _ = send_message(out_tx, &KeeperMessage::LogsResult { id, logs });
            }
            Err(e) => {
                let _ = send_message(
                    out_tx,
                    &KeeperMessage::LogsFailed {
                        id,
                        message: format!("{e:#}"),
                    },
                );
            }
        },
    }
}

async fn run_exec(
    id: u64,
    service: String,
    command: Vec<String>,
    tty: bool,
    interactive: bool,
    mut stdin_rx: mpsc::UnboundedReceiver<StdinCommand>,
    out_tx: mpsc::UnboundedSender<Bytes>,
) {
    let container::SpawnedExec {
        mut child,
        tty_master,
    } = match container::spawn_exec(&service, &command, tty, interactive) {
        Ok(spawned) => spawned,
        Err(e) => {
            let _ = send_message(
                &out_tx,
                &KeeperMessage::ExecFailed {
                    id,
                    message: format!("{e:#}"),
                },
            );
            return;
        }
    };
    let is_tty = tty_master.is_some();
    let stdout_handle = match tty_master {
        Some(master) => {
            let reader = tokio::fs::File::from_std(master);
            let out_tx = out_tx.clone();
            Some(tokio::spawn(read_output(
                id,
                ExecOutputStream::Stdout,
                reader,
                out_tx,
            )))
        }
        None => child.stdout.take().map(|stdout| {
            let out_tx = out_tx.clone();
            tokio::spawn(read_output(id, ExecOutputStream::Stdout, stdout, out_tx))
        }),
    };
    let stderr_handle = if is_tty {
        None
    } else {
        child.stderr.take().map(|stderr| {
            let out_tx = out_tx.clone();
            tokio::spawn(read_output(id, ExecOutputStream::Stderr, stderr, out_tx))
        })
    };
    let mut stdin = child.stdin.take();
    let mut stdin_open = stdin.is_some();
    let mut status = None;
    loop {
        tokio::select! {
            result = child.wait() => {
                match result {
                    Ok(s) => {
                        status = Some(s);
                        break;
                    }
                    Err(e) => {
                        let _ = send_message(
                            &out_tx,
                            &KeeperMessage::ExecFailed {
                                id,
                                message: format!("waiting for command: {e}"),
                            },
                        );
                        break;
                    }
                }
            }
            command = stdin_rx.recv(), if stdin_open => {
                match command {
                    Some(StdinCommand::Data(data)) => {
                        if let Some(pipe) = stdin.as_mut() {
                            if pipe.write_all(&data).await.is_err() {
                                // The child may already have exited; let wait()
                                // report its actual status instead of failing.
                                stdin = None;
                                stdin_open = false;
                            } else {
                                let _ = pipe.flush().await;
                            }
                        }
                    }
                    Some(StdinCommand::Close) | None => {
                        stdin = None;
                        stdin_open = false;
                    }
                    Some(StdinCommand::Cancel) => {
                        let _ = child.kill().await;
                    }
                }
            }
        }
    }
    drop(stdin);
    if let Some(handle) = stdout_handle {
        let _ = handle.await;
    }
    if let Some(handle) = stderr_handle {
        let _ = handle.await;
    }
    if let Some(status) = status {
        let exit_code = status.code().unwrap_or_else(|| {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                status.signal().map(|s| 128 + s).unwrap_or(1)
            }
            #[cfg(not(unix))]
            {
                1
            }
        });
        let _ = send_message(&out_tx, &KeeperMessage::ExecFinished { id, exit_code });
    }
}

async fn read_output<R: AsyncReadExt + Unpin + Send + 'static>(
    id: u64,
    stream: ExecOutputStream,
    mut reader: R,
    out_tx: mpsc::UnboundedSender<Bytes>,
) {
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(n) => {
                let data = base64::engine::general_purpose::STANDARD.encode(&buffer[..n]);
                if send_message(&out_tx, &KeeperMessage::ExecOutput { id, stream, data }).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Config;
    use super::*;
    use crate::application::coordinator::{CoordinatorAppService, router};
    use crate::domain::coordinator::DesiredState;
    use roddare_sdk::ServiceSpec;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn stream_round_trip_carries_an_exec_and_its_failure() {
        let path = std::env::temp_dir().join(format!(
            "roddare-keeper-stream-test-{}.json",
            std::process::id()
        ));
        let app = Arc::new(CoordinatorAppService::new(
            path,
            DesiredState::default(),
            "m1".to_string(),
            7777,
        ));
        app.join("m1".to_string(), BTreeMap::new(), None, None)
            .await
            .unwrap();
        let spec = ServiceSpec {
            name: "web".to_string(),
            image: "nginx:alpine".to_string(),
            command: None,
            env: BTreeMap::new(),
            user: None,
            on: Some("m1".to_string()),
            constraints: Vec::new(),
            ports: Vec::new(),
            mounts: Vec::new(),
            files: Vec::new(),
            cap_add: Vec::new(),
        };
        app.handle_heartbeat("m1".into(), BTreeMap::new(), vec![], None, None, vec![])
            .await
            .unwrap();
        app.create_service(spec).await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_app = app.clone();
        let server = tokio::spawn(async move {
            let make =
                router(server_app).into_make_service_with_connect_info::<std::net::SocketAddr>();
            let _ = axum::serve(listener, make).await;
        });

        let cfg = Config {
            machine: "m1".to_string(),
            coordinator: format!("http://{addr}"),
            labels: BTreeMap::new(),
            state_dir: std::env::temp_dir(),
            access_key: Some(app.issue_local_keeper_key().unwrap()),
            coordinator_cert: None,
        };
        let client = CoordinatorClient::new(cfg, BTreeMap::new(), None, None).unwrap();
        let stream_task = tokio::spawn(async move {
            let _ = client.run_stream().await;
        });

        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match app
                    .exec_service(
                        "web".to_string(),
                        vec!["echo".to_string(), "hi".to_string()],
                    )
                    .await
                {
                    Ok(result) => break result,
                    Err(e) if e.to_string().contains("no active stream") => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Err(e) => panic!("exec failed: {e:#}"),
                }
            }
        })
        .await
        .expect("stream round trip timed out");
        assert_eq!(result.exit_code, 1);
        assert!(result.stderr.contains("config.json"));
        stream_task.abort();
        server.abort();
    }
}
