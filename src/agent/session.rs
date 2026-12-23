use super::{Request, Role, Run, RunEvent, Runner, codex::*, sandbox::Sandbox};
use crate::engine::types::{Fault, Result};
use async_trait::async_trait;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, mpsc, oneshot, watch},
    time::{Instant, sleep_until, timeout},
};

type Quota = Arc<Mutex<HashMap<Option<String>, RateLimitSnapshot>>>;
type Slot = Arc<AsyncMutex<Option<Session>>>;

pub struct Codex {
    sandbox: Sandbox,
    launcher: PathBuf,
    sessions: Mutex<HashMap<String, Slot>>,
    quota: Quota,
}

impl Codex {
    pub fn new(sandbox: Sandbox) -> Self {
        Self::with_launcher(sandbox, "sbx".into())
    }

    /// Select the executable implementing the sbx exec stdio interface.
    pub fn with_launcher(sandbox: Sandbox, launcher: PathBuf) -> Self {
        Self {
            sandbox,
            launcher,
            sessions: Mutex::default(),
            quota: Arc::default(),
        }
    }
}

#[async_trait]
impl Runner for Codex {
    async fn execute(&self, mut request: Request) -> Result<Run> {
        let deadline = Instant::now() + request.timeout;
        let cancel = request.cancel.clone();
        let slot = self
            .sessions
            .lock()
            .unwrap()
            .entry(request.sandbox_id.clone())
            .or_default()
            .clone();
        let stop = async {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Fault::Cancelled,
                _ = sleep_until(deadline) => Fault::TurnRetry("Codex turn deadline".into(), None),
            }
        };
        tokio::pin!(stop);
        let mut session = tokio::select! {
            biased;
            fault = &mut stop => return Err(fault),
            session = slot.lock() => session,
        };
        if session
            .as_ref()
            .is_some_and(|session| session.events.is_closed())
        {
            session.take().unwrap().close().await;
        }

        let mut connecting = None;
        let result = tokio::select! {
            biased;
            fault = &mut stop => Err(fault),
            result = async {
                if session.is_none() {
                    // The REST API identifies sandboxes by UUID. Local sbx exec uses the name.
                    let name = self.sandbox.inspect(&request.sandbox_id).await?
                        .and_then(|sandbox| sandbox.display_name)
                        .filter(|name| !name.is_empty())
                        .ok_or_else(|| Fault::Block("saved sandbox is missing or has no display name".into()))?;
                    let command = CodexAppServer::command(&name, Some(self.sandbox.socket()), &self.launcher);
                    let (connection, messages) = CodexAppServer::launch(command).map_err(rpc)?;
                    let server_info = CodexAppServer::initialize(connecting.insert(connection)).await.map_err(rpc)?;
                    let server = CodexAppServer { connection: connecting.take().unwrap(), server_info };
                    *session = Some(Session::new(server, messages, self.quota.clone()));
                }
                session.as_mut().unwrap().execute(&mut request).await
            } => result
        };
        let result = if result.is_ok() && cancel.is_cancelled() {
            Err(Fault::Cancelled)
        } else {
            result
        };
        if let Some(connection) = connecting {
            let _ = connection.shutdown().await;
        }
        if result.is_err()
            && let Some(mut session) = session.take()
        {
            if matches!(result, Err(Fault::Cancelled))
                && let Some(active) = session.active.take()
            {
                let _ = timeout(
                    Duration::from_secs(1),
                    session.server.interrupt_turn(active),
                )
                .await;
            }
            session.close().await;
        }
        result
    }

    async fn close(&self, sandbox_id: &str) {
        let slot = self.sessions.lock().unwrap().get(sandbox_id).cloned();
        if let Some(slot) = slot {
            let mut session = slot.lock().await;
            if let Some(session) = session.take() {
                session.close().await;
            }
        }
    }

    fn rate_limits(&self) -> Vec<RateLimitSnapshot> {
        self.quota.lock().unwrap().values().cloned().collect()
    }
}

struct Session {
    server: CodexAppServer,
    threads: HashSet<String>,
    events: mpsc::Receiver<CodexMessage>,
    activity: watch::Receiver<Instant>,
    active: Option<TurnInterruptParams>,
}

impl Session {
    fn new(server: CodexAppServer, mut messages: CodexMessages, quota: Quota) -> Self {
        let (send, events) = mpsc::channel(64);
        let (active, activity) = watch::channel(Instant::now());
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    _ = send.closed() => break,
                    message = messages.recv() => match message {
                        Ok(message) => message,
                        Err(error) => {
                            tracing::debug!(%error, "Codex message stream ended");
                            break;
                        }
                    }
                };
                active.send_replace(Instant::now());
                let forward = match message {
                    CodexMessage::Event(CodexEvent::RateLimitsUpdated(event)) => {
                        let snapshot = event.rate_limits;
                        quota
                            .lock()
                            .unwrap()
                            .insert(snapshot.limit_id.clone(), snapshot);
                        continue;
                    }
                    CodexMessage::Event(
                        CodexEvent::TurnStarted(_) | CodexEvent::TurnCompleted(_),
                    )
                    | CodexMessage::ServerRequest(_) => message,
                    CodexMessage::Event(CodexEvent::ItemCompleted(ref event))
                        if answer(&event.item).is_some() || workspace_edit(&event.item) =>
                    {
                        message
                    }
                    _ => continue,
                };
                if send.try_send(forward).is_err() {
                    break;
                }
            }
        });
        Self {
            server,
            threads: HashSet::new(),
            events,
            activity,
            active: None,
        }
    }

    async fn close(self) {
        if let Err(error) = self.server.shutdown().await {
            tracing::debug!(%error, "closing Codex App Server");
        }
    }

    async fn execute(&mut self, request: &mut Request) -> Result<Run> {
        let cwd = request.workspace.to_string_lossy().into_owned();
        let config = request
            .agent
            .reasoning_effort
            .clone()
            .map(|model_reasoning_effort| ThreadConfig {
                model_reasoning_effort,
            });
        let sandbox = match request.role {
            Role::Developer => SandboxMode::WorkspaceWrite,
            Role::Reviewer => SandboxMode::ReadOnly,
        };
        let thread = if let Some(id) = &request.resume {
            if !self.threads.contains(id) {
                self.server
                    .resume_thread(ThreadResumeParams {
                        thread_id: id.clone(),
                        exclude_turns: true,
                        model: request.agent.model.clone(),
                        cwd: Some(cwd),
                        config,
                        sandbox: Some(sandbox),
                        approval_policy: Some(ApprovalPolicy::Never),
                        developer_instructions: Some(request.instructions.into()),
                        ..Default::default()
                    })
                    .await
                    .map_err(|error| match &error {
                        CodexError::Rpc(error)
                            if error.code == -32600
                                && error.message
                                    == format!("no rollout found for thread id {id}") =>
                        {
                            Fault::ThreadMissing
                        }
                        _ => rpc(error),
                    })?;
            }
            id.clone()
        } else {
            self.server
                .start_thread(ThreadStartParams {
                    model: request.agent.model.clone(),
                    cwd: Some(cwd),
                    config,
                    sandbox: Some(sandbox),
                    approval_policy: Some(ApprovalPolicy::Never),
                    developer_instructions: Some(request.instructions.into()),
                    dynamic_tools: Some(request.tools.clone()),
                    ..Default::default()
                })
                .await
                .map_err(rpc)?
                .thread
                .id
        };
        self.threads.insert(thread.clone());
        if request.role == Role::Developer && request.resume.is_some() {
            tracing::info!(issue = %request.issue, %thread, "Developer thread resumed");
        }

        // Save the thread before any prompt can execute in it.
        if request.resume.is_none() {
            let (ack, saved) = oneshot::channel();
            request
                .events
                .send(RunEvent::Thread(thread.clone(), ack))
                .await
                .map_err(|_| Fault::Cancelled)?;
            saved.await.map_err(|_| Fault::Cancelled)?;
        }

        let marker = format!("Looma attempt {}", request.attempt_id);
        let previous = if request.recover && request.resume.is_some() {
            let history = self
                .server
                .read_thread(ThreadReadParams {
                    thread_id: thread.clone(),
                    include_turns: true,
                })
                .await
                .map_err(rpc)?
                .thread;
            let previous = history.turns.into_iter().rev().find(|turn| {
                turn.items.iter().any(|item| matches!(&item.kind,
                    ThreadItemKind::UserMessage { content } if content.iter().any(|input| matches!(input,
                        UserInput::Text { text } if text.lines().next() == Some(marker.as_str())
                    ))
                ))
            });
            if previous
                .as_ref()
                .is_some_and(|turn| turn.status == TurnStatus::InProgress)
                && !matches!(history.status, ThreadStatus::Active { .. })
            {
                return Err(Fault::TurnRetry(
                    "Codex process stopped during the turn".into(),
                    None,
                ));
            }
            previous
        } else {
            None
        };
        let output = self.turn(request, &thread, marker, previous).await?;
        Ok(Run {
            session: Some(thread),
            output,
        })
    }

    async fn turn(
        &mut self,
        request: &mut Request,
        thread: &str,
        marker: String,
        previous: Option<Turn>,
    ) -> Result<String> {
        let mut output = previous.as_ref().and_then(final_answer);
        let identify = |turn: Turn, active: &mut Option<_>| {
            *active = (turn.status == TurnStatus::InProgress).then(|| TurnInterruptParams {
                thread_id: thread.into(),
                turn_id: turn.id.clone(),
            });
            turn.id
        };
        let mut turn_id = match previous {
            Some(turn) if turn.status != TurnStatus::InProgress => return completed(&turn, output),
            Some(turn) => Some(identify(turn, &mut self.active)),
            None => None,
        };

        let start = self.server.start_turn(TurnStartParams {
            thread_id: thread.into(),
            input: vec![UserInput::text(format!("{marker}\n\n{}", request.prompt))],
            effort: request.agent.reasoning_effort.clone(),
            output_schema: Some(request.output_schema.clone()),
            ..Default::default()
        });
        tokio::pin!(start);
        let mut starting = turn_id.is_none();
        let mut early = VecDeque::new();
        let mut steering = request.steering.take();
        let mut reported_edit = false;
        let started_at = Instant::now();
        loop {
            let idle_at = (*self.activity.borrow()).max(started_at) + request.idle;
            tokio::select! {
                response = &mut start, if starting => {
                    let turn = response.map_err(rpc)?.turn;
                    turn_id = Some(identify(turn, &mut self.active));
                    starting = false;
                }
                Some(input) = async { steering.as_mut()?.recv().await }, if !starting && early.is_empty() && steering.is_some() && output.is_none() => {
                    let expected_turn_id = turn_id.as_ref().unwrap();
                    tracing::info!(issue = %request.issue, thread, turn_id = %expected_turn_id, message_id = %input.id, "Codex steering requested");
                    let steer = self.server.steer_turn(TurnSteerParams {
                        thread_id: thread.into(),
                        expected_turn_id: expected_turn_id.clone(),
                        input: vec![UserInput::text(input.input)],
                    });
                    if let Ok(Ok(response)) = tokio::time::timeout(std::time::Duration::from_secs(3), steer).await
                        && response.turn_id == *expected_turn_id
                    {
                        tracing::info!(issue = %request.issue, thread, turn_id = %response.turn_id, message_id = %input.id, "Codex steering accepted");
                        request.events.send(RunEvent::Steered(input.id)).await.map_err(|_| Fault::Cancelled)?;
                    } else {
                        tracing::info!(issue = %request.issue, thread, turn_id = %expected_turn_id, message_id = %input.id, "Steering unavailable; input queued for the next turn");
                    }
                }
                _ = sleep_until(idle_at) => {
                    if (*self.activity.borrow()).max(started_at) + request.idle <= Instant::now() {
                        return Err(Fault::TurnRetry("Codex idle deadline".into(), None));
                    }
                }
                message = async {
                    if turn_id.is_some() && let Some(event) = early.pop_front() {
                        Some(CodexMessage::Event(event))
                    } else {
                        self.events.recv().await
                    }
                } => match message {
                    None => return Err(Fault::Retry("Codex App Server disconnected".into(), None)),
                    Some(CodexMessage::Event(CodexEvent::TurnStarted(event))) if event.thread_id == thread && starting => {
                        turn_id = Some(identify(event.turn, &mut self.active));
                    }
                    Some(CodexMessage::Event(CodexEvent::ItemCompleted(event))) if event.thread_id == thread && turn_id.is_none() => {
                        early.push_back(CodexEvent::ItemCompleted(event));
                    }
                    Some(CodexMessage::Event(CodexEvent::TurnCompleted(event))) if event.thread_id == thread && turn_id.is_none() => {
                        early.push_back(CodexEvent::TurnCompleted(event));
                    }
                    Some(CodexMessage::Event(CodexEvent::ItemCompleted(event))) if event.thread_id == thread && turn_id.as_ref() == Some(&event.turn_id) => {
                        if let Some(text) = answer(&event.item) {
                            output = Some(text.to_owned());
                        }
                        if !reported_edit
                            && workspace_edit(&event.item)
                        {
                            reported_edit = request.events.try_send(RunEvent::FilesChanged).is_ok();
                        }
                    }
                    Some(CodexMessage::Event(CodexEvent::TurnCompleted(event))) if event.thread_id == thread && turn_id.as_ref() == Some(&event.turn.id) => {
                        self.active = None;
                        if event.turn.status == TurnStatus::Completed && output.is_none() && final_answer(&event.turn).is_none() {
                            let history = self.server.read_thread(ThreadReadParams { thread_id: thread.into(), include_turns: true }).await.map_err(rpc)?;
                            output = history.thread.turns.iter().find(|turn| turn.id == event.turn.id).and_then(final_answer);
                        }
                        return completed(&event.turn, output);
                    }
                    Some(CodexMessage::ServerRequest(ServerRequest::DynamicToolCall(call))) => {
                        if call.params.thread_id == thread && turn_id.as_ref() == Some(&call.params.turn_id) {
                            request.events.send(RunEvent::Tool(call)).await.map_err(|_| Fault::Cancelled)?;
                        } else {
                            call.respond(DynamicToolCallResponse::Error { error_message: "Tool call has no active Looma turn".into() }).await.map_err(rpc)?;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn workspace_edit(item: &ThreadItem) -> bool {
    matches!(
        item.kind,
        ThreadItemKind::FileChange {
            status: super::codex::PatchApplyStatus::Completed
        }
    )
}

fn answer(item: &ThreadItem) -> Option<&str> {
    match &item.kind {
        ThreadItemKind::AgentMessage {
            text,
            phase: None | Some(MessagePhase::FinalAnswer),
        } => Some(text),
        _ => None,
    }
}

fn final_answer(turn: &Turn) -> Option<String> {
    turn.items.iter().rev().find_map(answer).map(str::to_owned)
}

fn completed(turn: &Turn, output: Option<String>) -> Result<String> {
    match turn.status {
        TurnStatus::Completed => final_answer(turn)
            .or(output)
            .ok_or_else(|| Fault::Block("Codex completed without a structured answer".into())),
        _ => Err(Fault::TurnRetry(
            turn.error.as_ref().map_or_else(
                || "Codex turn interrupted".into(),
                |error| error.message.clone(),
            ),
            None,
        )),
    }
}

fn rpc(error: CodexError) -> Fault {
    Fault::Retry(error.to_string(), None)
}

#[cfg(test)]
mod tests;
