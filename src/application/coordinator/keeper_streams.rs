//! The long-lived stream each Machine's Keeper holds open to the Coordinator, and
//! the requests that are answered over it: commands to run and logs to read. All
//! of it is in memory only; a caller whose Keeper goes away is told so.

use crate::application::protocol::{CoordinatorMessage, ExecOutputStream, KeeperMessage};
use anyhow::Result;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use roddare_sdk::ExecResult;
use std::collections::{BTreeMap, HashMap};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Mutex, oneshot};

/// What a Keeper reports about one running command.
pub(super) enum ExecEvent {
    Output {
        stream: ExecOutputStream,
        data: Vec<u8>,
    },
    Finished {
        exit_code: i32,
    },
    Failed {
        message: String,
    },
}

#[derive(Default)]
pub(super) struct KeeperStreams {
    hub: Mutex<StreamHub>,
    /// Commands in flight, and where their events go.
    exec: Mutex<Requests<UnboundedSender<ExecEvent>>>,
    /// Log reads in flight, and where their content goes.
    logs: Mutex<Requests<oneshot::Sender<Result<String, String>>>>,
}

/// Active Keeper streams, one per Machine (the latest connection wins if a Keeper
/// reconnects before its old stream is torn down).
#[derive(Default)]
struct StreamHub {
    next_connection: u64,
    machines: HashMap<String, MachineStream>,
}

struct MachineStream {
    connection_id: u64,
    tx: UnboundedSender<CoordinatorMessage>,
}

/// Requests waiting for a Machine's Keeper, each with the caller to answer.
struct Requests<C> {
    next_id: u64,
    pending: BTreeMap<u64, Request<C>>,
}

struct Request<C> {
    machine: String,
    caller: C,
}

impl<C> Default for Requests<C> {
    fn default() -> Self {
        Requests {
            next_id: 0,
            pending: BTreeMap::new(),
        }
    }
}

impl<C> Requests<C> {
    fn add(&mut self, machine: &str, caller: C) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let machine = machine.to_string();
        self.pending.insert(id, Request { machine, caller });
        id
    }

    /// The caller of request `id`, if it was sent to `machine`: a Keeper only
    /// answers for its own Machine.
    fn get(&self, machine: &str, id: u64) -> Option<&C> {
        self.pending
            .get(&id)
            .filter(|request| request.machine == machine)
            .map(|request| &request.caller)
    }

    /// Like [`Self::get`], for the answer that ends the request.
    fn finish(&mut self, machine: &str, id: u64) -> Option<C> {
        self.get(machine, id)?;
        self.pending.remove(&id).map(|request| request.caller)
    }

    /// End every request sent to `machine`.
    fn finish_all(&mut self, machine: &str) -> Vec<C> {
        self.pending
            .extract_if(.., |_, request| request.machine == machine)
            .map(|(_, request)| request.caller)
            .collect()
    }

    fn machine(&self, id: u64) -> Option<String> {
        self.pending.get(&id).map(|request| request.machine.clone())
    }
}

impl KeeperStreams {
    /// Take over as the stream of `machine`. Returns the id to unregister with.
    pub(super) async fn register(
        &self,
        machine: String,
        tx: UnboundedSender<CoordinatorMessage>,
    ) -> u64 {
        let mut hub = self.hub.lock().await;
        let connection_id = hub.next_connection;
        hub.next_connection = hub.next_connection.wrapping_add(1);
        hub.machines
            .insert(machine, MachineStream { connection_id, tx });
        connection_id
    }

    /// The stream closed: whatever waited for it fails, unless a newer stream has
    /// already taken over.
    pub(super) async fn unregister(&self, machine: &str, connection_id: u64) {
        {
            let mut hub = self.hub.lock().await;
            let current = hub.machines.get(machine).map(|s| s.connection_id);
            if current != Some(connection_id) {
                return;
            }
            hub.machines.remove(machine);
        }
        let message = format!("Keeper stream for Machine '{machine}' closed");
        for caller in self.exec.lock().await.finish_all(machine) {
            let _ = caller.send(ExecEvent::Failed {
                message: message.clone(),
            });
        }
        for caller in self.logs.lock().await.finish_all(machine) {
            let _ = caller.send(Err(message.clone()));
        }
    }

    /// Take in what the Keeper of `machine` sends, one JSON document per line, until
    /// it closes its side.
    pub(super) async fn receive<E>(
        &self,
        machine: &str,
        mut messages: impl Stream<Item = Result<Bytes, E>> + Unpin,
    ) {
        let mut buffer = Vec::new();
        while let Some(Ok(chunk)) = messages.next().await {
            buffer.extend_from_slice(&chunk);
            while let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=pos).collect();
                let line = &line[..line.len() - 1];
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_slice::<KeeperMessage>(line) {
                    Ok(message) => self.handle(machine, message).await,
                    Err(e) => {
                        eprintln!("roddare: bad Keeper stream message from {machine}: {e}")
                    }
                }
            }
        }
        if !buffer.is_empty()
            && let Ok(message) = serde_json::from_slice::<KeeperMessage>(&buffer)
        {
            self.handle(machine, message).await;
        }
    }

    async fn send(&self, machine: &str, message: CoordinatorMessage) -> Result<()> {
        let tx = {
            let hub = self.hub.lock().await;
            hub.machines.get(machine).map(|stream| stream.tx.clone())
        };
        let Some(tx) = tx else {
            anyhow::bail!("Machine '{machine}' has no active stream");
        };
        tx.send(message)
            .map_err(|_| anyhow::anyhow!("Machine '{machine}' stream is closed"))
    }

    /// Pass what the Keeper of `machine` says on to whoever asked.
    pub(super) async fn handle(&self, machine: &str, message: KeeperMessage) {
        match message {
            KeeperMessage::Hello => {}
            KeeperMessage::ExecOutput { id, stream, data } => match STANDARD.decode(data) {
                Ok(data) => {
                    if let Some(caller) = self.exec.lock().await.get(machine, id) {
                        let _ = caller.send(ExecEvent::Output { stream, data });
                    }
                }
                Err(e) => {
                    let message = format!("invalid exec output encoding: {e}");
                    self.finish_exec(machine, id, ExecEvent::Failed { message })
                        .await;
                }
            },
            KeeperMessage::ExecFinished { id, exit_code } => {
                self.finish_exec(machine, id, ExecEvent::Finished { exit_code })
                    .await;
            }
            KeeperMessage::ExecFailed { id, message } => {
                self.finish_exec(machine, id, ExecEvent::Failed { message })
                    .await;
            }
            KeeperMessage::LogsResult { id, logs } => {
                self.finish_logs(machine, id, Ok(logs)).await;
            }
            KeeperMessage::LogsFailed { id, message } => {
                self.finish_logs(machine, id, Err(message)).await;
            }
        }
    }

    async fn finish_exec(&self, machine: &str, id: u64, event: ExecEvent) {
        if let Some(caller) = self.exec.lock().await.finish(machine, id) {
            let _ = caller.send(event);
        }
    }

    async fn finish_logs(&self, machine: &str, id: u64, logs: Result<String, String>) {
        if let Some(caller) = self.logs.lock().await.finish(machine, id) {
            let _ = caller.send(logs);
        }
    }

    /// Have the Keeper of `machine` run a command in the Instance of `service`.
    /// Returns the id to address it by and the events it streams back.
    pub(super) async fn start_exec(
        &self,
        machine: &str,
        service: &str,
        command: Vec<String>,
        tty: bool,
        interactive: bool,
    ) -> Result<(u64, UnboundedReceiver<ExecEvent>)> {
        let (tx, rx) = unbounded_channel();
        let id = self.exec.lock().await.add(machine, tx);
        let message = CoordinatorMessage::ExecStart {
            id,
            service: service.to_string(),
            command,
            tty,
            interactive,
        };
        if let Err(e) = self.send(machine, message).await {
            self.exec.lock().await.finish(machine, id);
            return Err(unreachable(machine, service, &e));
        }
        Ok((id, rx))
    }

    pub(super) async fn send_exec_stdin(&self, id: u64, data: Vec<u8>) -> Result<()> {
        let machine = self.exec.lock().await.machine(id);
        let machine = machine.ok_or_else(|| anyhow::anyhow!("exec request is no longer active"))?;
        let data = STANDARD.encode(data);
        self.send(&machine, CoordinatorMessage::ExecStdin { id, data })
            .await
    }

    pub(super) async fn close_exec_stdin(&self, id: u64) {
        let machine = self.exec.lock().await.machine(id);
        if let Some(machine) = machine {
            let _ = self
                .send(&machine, CoordinatorMessage::ExecCloseStdin { id })
                .await;
        }
    }

    pub(super) async fn cancel_exec(&self, id: u64) {
        let request = self.exec.lock().await.pending.remove(&id);
        if let Some(request) = request {
            let _ = self
                .send(&request.machine, CoordinatorMessage::ExecCancel { id })
                .await;
        }
    }

    /// Have the Keeper of `machine` read the log of `service`, or that of its
    /// Instance before the current one.
    pub(super) async fn read_logs(
        &self,
        machine: &str,
        service: &str,
        previous: bool,
    ) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        let id = self.logs.lock().await.add(machine, tx);
        let message = CoordinatorMessage::LogsRequest {
            id,
            service: service.to_string(),
            previous,
        };
        if let Err(e) = self.send(machine, message).await {
            self.logs.lock().await.finish(machine, id);
            return Err(unreachable(machine, service, &e));
        }
        match rx.await {
            Ok(logs) => logs.map_err(anyhow::Error::msg),
            Err(_) => anyhow::bail!("Keeper stream closed before logs arrived"),
        }
    }
}

fn unreachable(machine: &str, service: &str, e: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("Machine '{machine}' for service '{service}' has no active stream: {e:#}")
}

/// Wait for a command to end and gather what it wrote. One that could not run
/// reads as exit code 1, with the reason in its stderr.
pub(super) async fn collect_exec(mut events: UnboundedReceiver<ExecEvent>) -> Result<ExecResult> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    while let Some(event) = events.recv().await {
        let exit_code = match event {
            ExecEvent::Output { stream, data } => {
                match stream {
                    ExecOutputStream::Stdout => stdout.extend(data),
                    ExecOutputStream::Stderr => stderr.extend(data),
                }
                continue;
            }
            ExecEvent::Finished { exit_code } => exit_code,
            ExecEvent::Failed { message } => {
                stderr.extend_from_slice(message.as_bytes());
                1
            }
        };
        return Ok(ExecResult {
            exit_code,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        });
    }
    anyhow::bail!("Keeper stream closed before exec finished")
}
