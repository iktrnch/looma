use std::{
    collections::HashMap,
    io,
    process::ExitStatus,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::protocol::{
    CodexEvent, DynamicToolCallParams, DynamicToolCallResponse, RequestId, RpcError,
};

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum CodexError {
    #[error("Codex subprocess I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("Docker could not create the Codex sandbox: {0}")]
    SandboxCreation(ExitStatus),
    #[error("Codex App Server handshake timed out")]
    InitializeTimeout,
    #[error("Codex RPC error {}: {}", .0.code, .0.message)]
    Rpc(RpcError),
    #[error("Codex JSON payload error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Codex App Server disconnected: {0}")]
    Disconnected(String),
    #[error("Codex connection task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Outcome {
    Error { error: RpcError },
    Success { result: Value },
}

#[derive(Serialize)]
struct Request<P> {
    id: i64,
    method: &'static str,
    params: P,
}

struct Outgoing {
    frame: Vec<u8>,
    written: Option<oneshot::Sender<()>>,
}

fn encode(message: impl Serialize) -> Result<Vec<u8>, serde_json::Error> {
    let mut frame = serde_json::to_vec(&message)?;
    frame.push(b'\n');
    Ok(frame)
}

#[derive(Clone, Debug)]
struct Writer {
    outgoing: mpsc::Sender<Outgoing>,
    state: Arc<Mutex<State>>,
}

impl Writer {
    async fn send(&self, message: impl Serialize) -> Result<(), CodexError> {
        let frame = encode(message)?;
        let (written, sent) = oneshot::channel();
        self.outgoing
            .send(Outgoing {
                frame,
                written: Some(written),
            })
            .await
            .map_err(|_| self.state.lock().unwrap().disconnected())?;
        sent.await
            .map_err(|_| self.state.lock().unwrap().disconnected())
    }

    fn reject(&self, id: RequestId, code: i64, message: &str) -> anyhow::Result<()> {
        let frame =
            encode(serde_json::json!({"id": id, "error": {"code": code, "message": message}}))?;
        self.outgoing
            .try_send(Outgoing {
                frame,
                written: None,
            })
            .map_err(|error| anyhow::anyhow!("queueing server request rejection: {error}"))
    }
}

#[derive(Debug, Default)]
struct State {
    next_id: i64,
    pending: HashMap<i64, oneshot::Sender<Outcome>>,
    closed: Option<String>,
}

impl State {
    fn disconnected(&self) -> CodexError {
        CodexError::Disconnected(self.closed.as_deref().unwrap_or("stdio is closed").into())
    }
}

// A cancelled caller releases its pending entry even if Codex never replies.
struct Pending<'a> {
    state: &'a Mutex<State>,
    id: i64,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.state.lock().unwrap().pending.remove(&self.id);
    }
}

/// Notifications and server requests in wire order, independent of RPC replies.
#[derive(Debug)]
pub enum CodexMessage {
    Event(CodexEvent),
    ServerRequest(ServerRequest),
}

#[derive(Debug)]
pub enum ServerRequest {
    DynamicToolCall(DynamicToolCall),
}

/// A tool call and its single-use reply handle.
#[derive(Debug)]
pub struct DynamicToolCall {
    pub params: DynamicToolCallParams,
    id: RequestId,
    writer: Writer,
}

impl DynamicToolCall {
    pub fn id(&self) -> &RequestId {
        &self.id
    }

    /// Send the result on the same connection using the server's request ID.
    pub async fn respond(self, result: DynamicToolCallResponse) -> Result<(), CodexError> {
        #[derive(Serialize)]
        struct Reply {
            id: RequestId,
            result: DynamicToolCallResponse,
        }
        self.writer
            .send(Reply {
                id: self.id,
                result,
            })
            .await
    }
}

/// The connection's single-consumer message stream. Drain it alongside RPCs.
pub struct CodexMessages {
    incoming: mpsc::Receiver<CodexMessage>,
    state: Arc<Mutex<State>>,
}

impl CodexMessages {
    /// Receive the next message, or the termination reason after buffered messages drain.
    pub async fn recv(&mut self) -> Result<CodexMessage, CodexError> {
        self.incoming
            .recv()
            .await
            .ok_or_else(|| self.state.lock().unwrap().disconnected())
    }
}

pub(crate) struct Connection {
    writer: Writer,
    stop: CancellationToken,
    task: Option<JoinHandle<io::Result<ExitStatus>>>,
}

impl Connection {
    pub(crate) fn new(child: Child) -> (Self, CodexMessages) {
        let (outgoing, writes) = mpsc::channel(64);
        let (messages, incoming) = mpsc::channel(1024);
        let state = Arc::new(Mutex::new(State::default()));
        let writer = Writer {
            outgoing,
            state: state.clone(),
        };
        let stop = CancellationToken::new();
        let task = tokio::spawn(run(child, writes, messages, writer.clone(), stop.clone()));
        (
            Self {
                writer,
                stop,
                task: Some(task),
            },
            CodexMessages { incoming, state },
        )
    }

    pub(crate) async fn request<P, R>(
        &self,
        method: &'static str,
        params: P,
    ) -> Result<R, CodexError>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        let (reply, response) = oneshot::channel();
        let state = &self.writer.state;
        let id = {
            let mut state = state.lock().unwrap();
            if state.closed.is_some() {
                return Err(state.disconnected());
            }
            state.next_id += 1;
            let id = state.next_id;
            state.pending.insert(id, reply);
            id
        };
        let _pending = Pending { state, id };
        self.writer.send(Request { id, method, params }).await?;
        match response
            .await
            .map_err(|_| state.lock().unwrap().disconnected())?
        {
            Outcome::Error { error } => Err(CodexError::Rpc(error)),
            Outcome::Success { result } => Ok(serde_json::from_value(result)?),
        }
    }

    pub(crate) async fn initialized(&self) -> Result<(), CodexError> {
        self.writer
            .send(serde_json::json!({"method": "initialized"}))
            .await
    }

    pub(crate) async fn shutdown(mut self) -> Result<ExitStatus, CodexError> {
        self.stop.cancel();
        Ok(self.task.take().unwrap().await??)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn run(
    mut child: Child,
    mut writes: mpsc::Receiver<Outgoing>,
    messages: mpsc::Sender<CodexMessage>,
    writer: Writer,
    stop: CancellationToken,
) -> io::Result<ExitStatus> {
    let mut stdin = child.stdin.take().expect("piped Codex stdin");
    let stdout = child.stdout.take().expect("piped Codex stdout");
    let reason = tokio::select! {
        () = stop.cancelled() => "connection shut down".into(),
        () = messages.closed() => "incoming message stream was dropped".into(),
        result = read_frames(stdout, &writer, &messages) => match result {
            Ok(()) => "stdout closed".into(),
            Err(error) => format!("{error:#}"),
        },
        result = write_frames(&mut stdin, &mut writes) => match result {
            Ok(()) => "stdin writer closed".into(),
            Err(error) => format!("writing stdin: {error}"),
        },
    };
    {
        let mut state = writer.state.lock().unwrap();
        state.closed = Some(reason);
        state.pending.clear();
    }
    drop(messages);
    drop(writes);
    drop(stdin);
    match timeout(SHUTDOWN_GRACE, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            child.kill().await?;
            child.wait().await
        }
    }
}

#[derive(Deserialize)]
struct Response {
    id: RequestId,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Deserialize)]
struct Method {
    method: String,
    #[serde(default)]
    params: Value,
}

async fn read_frames(
    stdout: ChildStdout,
    writer: &Writer,
    messages: &mpsc::Sender<CodexMessage>,
) -> anyhow::Result<()> {
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines.next_line().await.context("reading stdout")? {
        let frame: Value = serde_json::from_str(&line).context("invalid JSON-RPC frame")?;
        let message = if frame.get("method").is_none() {
            let response: Response =
                serde_json::from_value(frame).context("invalid JSON-RPC response")?;
            if let RequestId::Number(id) = response.id
                && let Some(reply) = writer.state.lock().unwrap().pending.remove(&id)
            {
                let _ = reply.send(response.outcome);
            }
            continue;
        } else if frame.get("id").is_some() {
            #[derive(Deserialize)]
            struct ServerCall {
                id: RequestId,
                #[serde(flatten)]
                call: Method,
            }
            let request: ServerCall =
                serde_json::from_value(frame).context("invalid server request")?;
            if request.call.method != "item/tool/call" {
                writer.reject(request.id, -32601, "Method not supported by Looma")?;
                continue;
            }
            let Ok(params) = serde_json::from_value(request.call.params) else {
                writer.reject(request.id, -32602, "Invalid dynamic tool call parameters")?;
                continue;
            };
            CodexMessage::ServerRequest(ServerRequest::DynamicToolCall(DynamicToolCall {
                params,
                id: request.id,
                writer: writer.clone(),
            }))
        } else {
            let notification: Method =
                serde_json::from_value(frame).context("invalid notification")?;
            let Some(event) = CodexEvent::decode(&notification.method, notification.params)
                .context("invalid Codex notification")?
            else {
                continue;
            };
            CodexMessage::Event(event)
        };
        match messages.try_send(message) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => bail!("incoming message queue is full"),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                bail!("incoming message stream was dropped")
            }
        }
    }
    Ok(())
}

async fn write_frames(
    stdin: &mut ChildStdin,
    writes: &mut mpsc::Receiver<Outgoing>,
) -> io::Result<()> {
    while let Some(Outgoing { frame, written }) = writes.recv().await {
        stdin.write_all(&frame).await?;
        if let Some(written) = written {
            let _ = written.send(());
        }
    }
    Ok(())
}
