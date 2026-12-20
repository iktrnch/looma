use super::{block, codex, strict};
use crate::domain::{Fault, Request, Result, Run};
use serde_json::Value;
use uuid::Uuid;

const MAX_EVENT: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Stream {
    line: Vec<u8>,
    session: Option<String>,
    pub result: Option<Value>,
    pub complete: bool,
    pub started: bool,
    pub failure: Option<Fault>,
}

pub(super) fn invalid() -> Fault {
    block("incomplete or invalid Codex event stream")
}

impl Stream {
    pub fn session(&mut self, r: &Request, id: &Value) -> Result<()> {
        let id = id
            .as_str()
            .filter(|s| Uuid::parse_str(s).is_ok())
            .ok_or_else(invalid)?;
        if self.session.as_deref().is_some_and(|s| s != id) || self.started {
            return Err(invalid());
        }
        if r.resume.as_deref().is_some_and(|s| s != id) {
            return Err(Fault::Resume);
        }
        self.session = Some(id.into());
        r.session_updates.send_replace(self.session.clone());
        Ok(())
    }

    pub fn finish(mut self, r: &Request, exit: i32, stderr: &[u8]) -> Result<Run> {
        if exit != 0 {
            // A launch error before any JSONL is reported on stderr.
            return Err(self.failure.take().unwrap_or_else(|| {
                codex::exit_failure(r, &String::from_utf8_lossy(stderr), exit)
            }));
        }
        let line = std::mem::take(&mut self.line);
        self.event_line(r, &line)?;
        if !self.complete {
            return Err(self.failure.take().unwrap_or_else(invalid));
        }
        let output = self.result.filter(Value::is_object).ok_or_else(invalid)?;
        let session = self.session.ok_or_else(invalid)?;
        Ok(Run {
            session: Some(session),
            output,
        })
    }

    pub fn feed(&mut self, r: &Request, input: &[u8]) -> Result<()> {
        for bytes in input.split_inclusive(|b| *b == b'\n') {
            if self.line.len() + bytes.len() > MAX_EVENT {
                return Err(block("Codex event exceeds the transport limit"));
            }
            self.line.extend_from_slice(bytes);
            if self.line.last() == Some(&b'\n') {
                let mut line = std::mem::take(&mut self.line);
                self.event_line(r, &line)?;
                line.clear();
                self.line = line;
            }
        }
        Ok(())
    }

    fn event_line(&mut self, r: &Request, bytes: &[u8]) -> Result<()> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let event = strict::parse(bytes).map_err(|_| invalid())?;
        let kind = event["type"].as_str().ok_or_else(invalid)?;
        codex::event(self, r, kind, &event)?;
        if self.complete {
            let usage = &event["usage"];
            tracing::info!(
                input_tokens = usage["input_tokens"].as_u64(),
                output_tokens = usage["output_tokens"].as_u64(),
                usage_unknown = !usage.is_object(),
                "Codex usage"
            );
        }
        Ok(())
    }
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
        Fault::Retry("Codex transport unavailable".into(), after)
    } else {
        block("Codex failed; check its sandbox permissions and runtime authentication")
    }
}
