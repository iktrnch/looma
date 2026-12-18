use super::{block, io_fault};
use crate::domain::{Fault, Provider, Request, Result, Role, Run};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::Notify,
};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Stream {
    pub session: Option<String>,
    pub result: Option<Value>,
    pub complete: bool,
    pub started: bool,
}

pub(super) fn invalid() -> Fault {
    block("incomplete or invalid structured agent stream")
}

impl Stream {
    pub fn session(&mut self, r: &Request, id: &Value) -> Result<()> {
        let id = id
            .as_str()
            .filter(|s| Uuid::try_parse(s).is_ok())
            .ok_or_else(invalid)?;
        if self.session.as_deref().is_some_and(|s| s != id) {
            return Err(invalid());
        }
        if r.resume.as_deref().is_some_and(|s| s != id) {
            return Err(Fault::Resume);
        }
        self.session = Some(id.into());
        tracing::debug!("session received");
        Ok(())
    }

    pub fn finish(self, r: &Request) -> Result<Run> {
        if !self.complete || (r.resume.is_some() && self.session.is_none()) {
            return Err(invalid());
        }
        let output = self.result.filter(Value::is_object).ok_or_else(invalid)?;
        Ok(Run {
            session: if r.role == Role::Developer {
                self.session
            } else {
                None
            },
            output,
        })
    }

    fn line(&mut self, r: &Request, bytes: &[u8]) -> Result<()> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let event: Value = super::strict::parse(bytes).map_err(|_| invalid())?;
        let kind = event["type"].as_str().ok_or_else(invalid)?;
        tracing::debug!("activity");
        match r.agent.provider {
            Provider::Codex => super::codex::event(self, r, kind, &event)?,
            Provider::Claude => super::claude::event(self, r, kind, &event)?,
        }
        if self.complete {
            let usage = &event["usage"];
            tracing::info!(
                input_tokens = usage["input_tokens"].as_u64(),
                output_tokens = usage["output_tokens"].as_u64(),
                usage_unknown = !usage.is_object(),
                "usage"
            );
        }
        Ok(())
    }
}

pub(super) fn until(epoch: &Value) -> Option<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    epoch.as_u64().map(|s| s.saturating_sub(now))
}

pub(super) fn failure(r: &Request, text: &str, after: Option<u64>) -> Fault {
    let msg = text.to_ascii_lowercase();
    let has = |keys: &[&str]| keys.iter().any(|key| msg.contains(key));
    if has(&[
        "rate_limit",
        "rate limit",
        "too many requests",
        "usage limit",
        "status 429",
        "http 429",
        "429 too many",
    ]) {
        Fault::RateLimited(after)
    } else if r.resume.is_some()
        && has(&[
            "no conversation",
            "session not found",
            "no session",
            "failed to resume",
            "no rollout",
            "cannot resume",
        ])
    {
        Fault::Resume
    } else if has(&[
        "overloaded",
        "unavailable",
        "disconnect",
        "timeout",
        "timed out",
        "connection",
        "server_error",
        "bad gateway",
        "502 bad",
        "503 service",
        "504 gateway",
        "reconnecting",
    ]) {
        Fault::Retry("agent transport unavailable".into(), after)
    } else {
        block("agent failed; check permissions, CLI and credentials")
    }
}

// Read in fixed chunks, including when the peer never sends a newline.
pub(super) async fn decode(
    r: &Request,
    mut pipe: impl AsyncRead + Unpin,
    activity: &Notify,
) -> Result<Stream> {
    let mut stream = Stream::default();
    let mut line = Vec::new();
    let mut buf = [0u8; 16384];
    let mut total = 0;
    loop {
        let n = pipe.read(&mut buf).await.map_err(io_fault)?;
        if n == 0 {
            stream.line(r, &line)?;
            return Ok(stream);
        }
        activity.notify_one();
        total += n;
        if total > 32 * 1024 * 1024 {
            return Err(block("agent output exceeds limit"));
        }
        for part in buf[..n].split_inclusive(|b| *b == b'\n') {
            line.extend_from_slice(part);
            if line.len() > 4 * 1024 * 1024 {
                return Err(block("agent event exceeds limit"));
            }
            if line.last() == Some(&b'\n') {
                stream.line(r, &line)?;
                line.clear();
            }
        }
    }
}
