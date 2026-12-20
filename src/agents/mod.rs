//! Run Codex inside a persistent issue sandbox and consume its JSONL events.

use crate::{
    domain::{Agent, Fault, Request, Result, Run, Runner},
    output,
    sandbox::{Process, Sandbox},
};
use async_trait::async_trait;
use std::{collections::BTreeMap, time::Duration};
use tokio::time::{Instant, sleep, sleep_until, timeout_at};
use uuid::Uuid;

mod codex;
mod stream;
mod strict;
#[cfg(test)]
mod tests;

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
        let schema = match r.role {
            crate::domain::Role::Developer => "/tmp/looma-developer.schema.json",
            crate::domain::Role::Reviewer => "/tmp/looma-reviewer.schema.json",
        };
        let cmd = codex::launch(r, &prompt, schema);
        self.sandbox
            .upload(
                &r.sandbox_id,
                schema,
                output::schema(r.role).to_string().into_bytes(),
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
            if out.next < cursor || (received != 0 && out.next == cursor) {
                return Err(block("Codex output cursor did not advance"));
            }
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

    async fn cancel_known(&self, r: &Request, process: &Process) -> Result<()> {
        self.sandbox.cancel(&r.sandbox_id, &process.id).await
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
    async fn doctor(&self, agent: &Agent) -> Result<()> {
        if agent.model.as_ref().is_some_and(|name| {
            name.is_empty()
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./:".contains(&b))
        }) {
            return Err(block("invalid Codex model name"));
        }
        Ok(())
    }

    async fn cancel_attempt(&self, sandbox_id: &str, attempt_id: &str) -> Result<()> {
        if let Some(process) = self.sandbox.find_process(sandbox_id, attempt_id).await? {
            self.sandbox.cancel(sandbox_id, &process.id).await?;
        }
        Ok(())
    }

    #[tracing::instrument(skip_all, fields(attempt_id=%r.attempt_id, role=?r.role))]
    async fn execute(&self, r: Request) -> Result<Run> {
        self.doctor(&r.agent).await?;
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
        let deadline = Instant::now() + r.timeout;
        let start = tokio::select! {
            biased;
            _ = r.cancel.cancelled() => Err(Fault::Cancelled),
            _ = sleep_until(deadline) => Err(retry("Codex launch deadline")),
            process = self.start(&r, attempt, cwd) => process,
        };
        let process = match start {
            Ok(process) => process,
            Err(error) => {
                // The daemon might have received the start request before the
                // client stopped waiting. Reconcile by the persisted tag.
                self.cancel_attempt(&r.sandbox_id, &r.attempt_id).await?;
                return Err(error);
            }
        };
        let result = tokio::select! {
            biased;
            _ = r.cancel.cancelled() => Err(Fault::Cancelled),
            _ = sleep_until(deadline) => Err(retry("Codex run deadline")),
            result = self.collect(&r, &process) => result,
        };
        if result.is_err() {
            self.cancel_known(&r, &process).await?;
        }
        match result {
            Err(Fault::Retry(reason, after)) => Err(Fault::TurnRetry(reason, after)),
            other => other,
        }
    }
}
