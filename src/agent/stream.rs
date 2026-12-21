use super::{Request, Run, block};
use crate::engine::types::{Fault, Result};
use serde_json::Value;
use uuid::Uuid;

const MAX_EVENT: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Stream {
    line: Vec<u8>,
    session: Option<String>,
    result: Option<String>,
    complete: bool,
    started: bool,
    failure: Option<Fault>,
}

fn invalid() -> Fault {
    block("incomplete or invalid Codex event stream")
}

impl Stream {
    fn session(&mut self, r: &Request, id: &Value) -> Result<()> {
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
            return Err(self
                .failure
                .take()
                .unwrap_or_else(|| failure(r, &String::from_utf8_lossy(stderr), None)));
        }
        let line = std::mem::take(&mut self.line);
        self.event_line(r, &line)?;
        if !self.complete {
            return Err(self.failure.take().unwrap_or_else(invalid));
        }
        let output = self.result.ok_or_else(invalid)?;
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
            if bytes.ends_with(b"\n") {
                let line = std::mem::take(&mut self.line);
                self.event_line(r, &line)?;
            }
        }
        Ok(())
    }

    fn event_line(&mut self, r: &Request, bytes: &[u8]) -> Result<()> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let event = serde_json::from_slice::<Value>(bytes).map_err(|_| invalid())?;
        let kind = event["type"].as_str().ok_or_else(invalid)?;
        if self.complete {
            return Err(invalid());
        }
        match kind {
            "thread.started" => self.session(r, &event["thread_id"])?,
            "turn.started" if !self.started => self.started = true,
            "turn.started" => return Err(invalid()),
            "item.completed" if event["item"]["type"] == "agent_message" => {
                let text = event["item"]["text"].as_str().ok_or_else(invalid)?;
                self.result = Some(text.to_owned());
            }
            "turn.completed" if self.started => self.complete = true,
            "error" | "turn.failed" => {
                let error = failure(
                    r,
                    &event.to_string(),
                    event["retry_after"]
                        .as_u64()
                        .or_else(|| event["error"]["retry_after"].as_u64()),
                );
                // A reconnect can emit an error event before a successful turn.
                // Keep the classification until seeing the final process status.
                if kind == "turn.failed" || !matches!(error, Fault::Retry(..)) {
                    self.failure = Some(error);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn failure(r: &Request, text: &str, after: Option<u64>) -> Fault {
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
