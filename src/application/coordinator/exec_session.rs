//! One interactive command: passes the caller's input on to the Keeper running it,
//! and the command's output back, until either side is done.

use super::CoordinatorAppServiceRef;
use super::keeper_streams::ExecEvent;
use crate::application::protocol::ExecOutputStream;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use roddare_sdk::{ExecRequest, ExecStreamMessage};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

/// Run a command in the Instance of Service `name`. The first line of `input` is
/// the `ExecRequest`, everything after it is stdin. Returns what to tell the
/// caller: output, then how it ended.
pub(super) fn start<E: Send>(
    app: CoordinatorAppServiceRef,
    name: String,
    tty: bool,
    mut input: impl Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
) -> UnboundedReceiver<ExecStreamMessage> {
    let (tx, rx) = unbounded_channel::<ExecStreamMessage>();
    let _ = tx.send(ExecStreamMessage::Started);
    tokio::spawn(async move {
        let mut buffer = Vec::new();
        let first_line = loop {
            if let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=pos).collect();
                break Some(line[..line.len() - 1].to_vec());
            }
            match input.next().await {
                Some(Ok(chunk)) => buffer.extend_from_slice(&chunk),
                _ => break None,
            }
        };
        let Some(first_line) = first_line else {
            let _ = tx.send(ExecStreamMessage::Error {
                message: "missing exec command".to_string(),
            });
            return;
        };
        let request: ExecRequest = match serde_json::from_slice(&first_line) {
            Ok(request) => request,
            Err(e) => {
                let _ = tx.send(ExecStreamMessage::Error {
                    message: format!("invalid exec request: {e}"),
                });
                return;
            }
        };
        let (id, mut events) = match app.start_exec(&name, request.command, tty, true).await {
            Ok(started) => started,
            Err(e) => {
                let _ = tx.send(ExecStreamMessage::Error {
                    message: format!("{e:#}"),
                });
                return;
            }
        };
        if !buffer.is_empty() {
            let _ = app.streams.send_exec_stdin(id, buffer.clone()).await;
            buffer.clear();
        }
        let mut body_done = false;
        let mut finished = false;
        loop {
            tokio::select! {
                event = events.recv() => {
                    match event {
                        Some(ExecEvent::Output { stream, data }) => {
                            let data = STANDARD.encode(data);
                            let message = match stream {
                                ExecOutputStream::Stdout => ExecStreamMessage::Stdout { data },
                                ExecOutputStream::Stderr => ExecStreamMessage::Stderr { data },
                            };
                            if tx.send(message).is_err() {
                                break;
                            }
                        }
                        Some(ExecEvent::Finished { exit_code }) => {
                            let _ = tx.send(ExecStreamMessage::Finished { exit_code });
                            finished = true;
                            break;
                        }
                        Some(ExecEvent::Failed { message }) => {
                            let _ = tx.send(ExecStreamMessage::Error { message });
                            finished = true;
                            break;
                        }
                        None => {
                            let _ = tx.send(ExecStreamMessage::Error {
                                message: "Keeper stream closed before exec finished".to_string(),
                            });
                            break;
                        }
                    }
                }
                chunk = input.next(), if !body_done => {
                    match chunk {
                        Some(Ok(bytes)) => {
                            if !bytes.is_empty() {
                                let _ = app.streams.send_exec_stdin(id, bytes.to_vec()).await;
                            }
                        }
                        _ => {
                            body_done = true;
                            app.streams.close_exec_stdin(id).await;
                        }
                    }
                }
            }
        }
        if !finished {
            app.streams.cancel_exec(id).await;
        }
        if !body_done {
            app.streams.close_exec_stdin(id).await;
        }
    });
    rx
}
