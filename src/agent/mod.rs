//! Run Codex inside a persistent issue sandbox and consume its JSONL events.

use crate::engine::types::{Fault, Result};
use async_trait::async_trait;
use sandbox::{Process, Sandbox};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};
use tokio::time::{Instant, sleep, sleep_until, timeout_at};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod cli;
pub mod codex;
pub mod sandbox;
mod stream;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Role {
    Developer,
    Reviewer,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct Agent {
    pub model: Option<String>,
}
pub struct Request {
    pub attempt_id: String,
    pub agent: Agent,
    pub role: Role,
    pub workspace: PathBuf,
    pub sandbox_id: String,
    pub review_round: u32,
    pub session_updates: tokio::sync::watch::Sender<Option<String>>,
    pub prompt: String,
    pub resume: Option<String>,
    pub timeout: Duration,
    pub idle: Duration,
    pub cancel: CancellationToken,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    pub session: Option<String>,
    pub output: String,
}
#[async_trait]
pub trait Runner: Send + Sync {
    async fn execute(&self, request: Request) -> Result<Run>;
}

const POLL_INTERVAL: Duration = Duration::from_millis(300);
const MAX_OUTPUT: usize = 32 * 1024 * 1024;
const MAX_PROMPT: usize = 10_000_000;

pub struct Codex {
    sandbox: Sandbox,
}

impl Codex {
    pub fn new(sandbox: Sandbox) -> Self {
        Self { sandbox }
    }

    async fn start(&self, r: &Request, id: Uuid, cwd: &str) -> Result<Process> {
        if let Some(process) = self
            .sandbox
            .find_process(&r.sandbox_id, &r.attempt_id)
            .await?
        {
            return Ok(process);
        }
        let prompt = format!("/tmp/looma-{id}.prompt");
        let schema_path = match r.role {
            Role::Developer => "/tmp/looma-developer.schema.json",
            Role::Reviewer => "/tmp/looma-reviewer.schema.json",
        };
        let cmd = cli::launch(r, &prompt, schema_path);
        self.sandbox
            .upload(
                &r.sandbox_id,
                schema_path,
                schema(r.role).to_string().into_bytes(),
            )
            .await?;
        self.sandbox
            .upload(&r.sandbox_id, &prompt, r.prompt.clone().into_bytes())
            .await?;
        if r.cancel.is_cancelled() {
            return Err(Fault::Cancelled);
        }
        self.sandbox
            .start_process(
                &r.sandbox_id,
                &r.attempt_id,
                &cmd,
                Some(cwd),
                &BTreeMap::new(),
            )
            .await
    }

    async fn collect(&self, r: &Request, process: &Process) -> Result<Run> {
        let mut cursor = 0;
        let mut total = 0;
        let mut diagnostics = Vec::new();
        let mut events = stream::Stream::default();
        let mut idle = Instant::now() + r.idle;
        loop {
            let out = timeout_at(
                idle,
                self.sandbox.output(&r.sandbox_id, &process.id, cursor),
            )
            .await
            .map_err(|_| retry("Codex idle deadline"))??;
            let received = out.stdout.len() + out.stderr.len();
            total += received;
            if total > MAX_OUTPUT {
                return Err(block("Codex output exceeds the transport limit"));
            }
            if received != 0 {
                idle = Instant::now() + r.idle;
            }
            let remaining = 8192_usize.saturating_sub(diagnostics.len());
            diagnostics.extend(out.stderr.iter().take(remaining));
            events.feed(r, &out.stdout)?;

            // An exited process can have more output after the current
            // bounded page. Drain the cursor before accepting the result.
            if out.next == cursor {
                if let Some(code) = out.exit_code {
                    return events.finish(r, code, &diagnostics);
                }
                timeout_at(idle, sleep(POLL_INTERVAL))
                    .await
                    .map_err(|_| retry("Codex idle deadline"))?;
            }
            cursor = out.next;
        }
    }
    async fn cancel_attempt(&self, sandbox_id: &str, attempt_id: &str) -> Result<()> {
        if let Some(process) = self.sandbox.find_process(sandbox_id, attempt_id).await? {
            self.sandbox.cancel(sandbox_id, &process.id).await?;
        }
        Ok(())
    }
}

fn retry(reason: &str) -> Fault {
    Fault::Retry(reason.into(), None)
}

fn block(reason: &str) -> Fault {
    Fault::Block(reason.into())
}

#[async_trait]
impl Runner for Codex {
    #[tracing::instrument(skip_all, fields(attempt_id=%r.attempt_id, role=?r.role))]
    async fn execute(&self, r: Request) -> Result<Run> {
        if r.prompt.len() > MAX_PROMPT {
            return Err(block("Codex prompt exceeds the transport limit"));
        }
        let attempt = Uuid::parse_str(&r.attempt_id).map_err(|_| block("invalid attempt ID"))?;
        let cwd = r
            .workspace
            .to_str()
            .filter(|_| r.workspace.is_absolute())
            .ok_or_else(|| block("invalid guest working directory"))?;
        if r.resume
            .as_ref()
            .is_some_and(|id| Uuid::parse_str(id).is_err())
        {
            return Err(Fault::Resume);
        }
        let mut process = None;
        let result = tokio::select! {
            biased;
            _ = r.cancel.cancelled() => Err(Fault::Cancelled),
            _ = sleep_until(Instant::now() + r.timeout) => Err(retry("Codex deadline")),
            result = async {
                let running = self.start(&r, attempt, cwd).await?;
                let running = process.insert(running);
                self.collect(&r, running).await
            } => result,
        };
        if result.is_err() {
            if let Some(process) = &process {
                self.sandbox.cancel(&r.sandbox_id, &process.id).await?;
            } else if matches!(result, Err(Fault::Cancelled)) {
                self.cancel_attempt(&r.sandbox_id, &r.attempt_id).await?;
            }
        }
        match result {
            Err(Fault::Retry(reason, after)) if process.is_some() => {
                Err(Fault::TurnRetry(reason, after))
            }
            other => other,
        }
    }
}

pub fn schema(role: Role) -> Value {
    let string = json!({"type":"string"});
    let list = json!({"type":"array","items":string});
    let object = |props: Value| json!({"type":"object","additionalProperties":false,"required":props.as_object().unwrap().keys().collect::<Vec<_>>(),"properties":props});
    match role {
        Role::Developer => object(json!({
            "status": {
                "type": "string",
                "enum": ["candidate", "needs_input", "failed"],
                "description": "Use needs_input if development needs an answer from a human."
            },
            "summary": {
                "type": "string",
                "description": "Summarize the result, including useful implementation choices already made."
            },
            "tests": string,
            "limitations": list,
            "human_questions": {
                "type": "array",
                "items": string,
                "description": "Return exactly one question for needs_input. Otherwise return an empty array."
            }
        })),
        Role::Reviewer => {
            let finding = object(
                json!({"severity":{"type":"string","enum":["high","medium","advisory"]},"title":string,"path":string,"line_start":{"type":"integer"},"line_end":{"type":"integer"},"evidence":string,"impact":string,"requested_change":string}),
            );
            object(
                json!({"schema_version":{"type":"integer","enum":[1]},"head_sha":string,"base_sha":string,"verdict":{"type":"string","enum":["approved","changes_requested","blocked","needs_input"]},"summary":{"type":"string","description":"For needs_input, return exactly one question in summary and no findings."},"findings":{"type":"array","items":finding},"limitations":list}),
            )
        }
    }
}
