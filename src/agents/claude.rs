use super::{
    block,
    stream::{Stream, failure, invalid, until},
};
use crate::{
    domain::{Fault, Request, Result, Role},
    output,
};
use serde_json::Value;
use tokio::process::Command;

pub(super) const FLAGS: &[&str] = &[
    "--bare",
    "--setting-sources",
    "--tools",
    "--allowedTools",
    "--model",
    "--verbose",
    "--print",
    "--output-format",
    "--json-schema",
    "--resume",
    "--no-session-persistence",
    "--permission-mode",
    "dontAsk",
];

pub(super) fn configure(cmd: &mut Command, r: &Request, key: String) {
    let tools = match r.role {
        Role::Developer => "Read,Glob,Grep,Write,Edit,Bash",
        Role::Reviewer => "Read,Glob,Grep",
    };
    cmd.env("ANTHROPIC_API_KEY", key)
        .env("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1")
        .args([
            "-p",
            "--bare",
            "--setting-sources",
            "",
            "--permission-mode",
            "dontAsk",
            "--tools",
            tools,
            "--allowedTools",
            tools,
            "--verbose",
            "--output-format",
            "stream-json",
            "--json-schema",
        ])
        .arg(output::schema(r.role).to_string());
    if let Some(model) = &r.agent.model {
        cmd.arg("--model").arg(model);
    }
    if r.role == Role::Reviewer {
        cmd.arg("--no-session-persistence");
    }
    if let Some(id) = &r.resume {
        cmd.arg("--resume").arg(id);
    }
}

pub(super) fn event(stream: &mut Stream, r: &Request, kind: &str, e: &Value) -> Result<()> {
    if stream.complete {
        return Err(invalid());
    }
    match kind {
        "system" if e["subtype"] == "init" => stream.session(r, &e["session_id"])?,
        "rate_limit_event" if e["rate_limit_info"]["status"] == "rejected" => {
            return Err(Fault::RateLimited(until(&e["rate_limit_info"]["resetsAt"])));
        }
        "system"
            if e["subtype"] == "api_retry"
                && (e["error_status"] == 429 || e["error"] == "rate_limit") =>
        {
            return Err(Fault::RateLimited(
                until(&e["usage_limit"]["resets_at"])
                    .or_else(|| e["retry_delay_ms"].as_u64().map(|ms| ms.div_ceil(1000))),
            ));
        }
        "result" => {
            if e["is_error"] != false || e["subtype"] != "success" {
                let reason = format!("{} {} {}", e["result"], e["errors"], e["error"]);
                return Err(failure(r, &reason, e["retry_after"].as_u64()));
            }
            if e["permission_denials"]
                .as_array()
                .is_some_and(|d| !d.is_empty())
            {
                return Err(block("Claude requested a disallowed tool or privilege"));
            }
            if e.get("session_id").is_some() {
                stream.session(r, &e["session_id"])?;
            }
            stream.result = e.get("structured_output").cloned();
            stream.complete = true;
        }
        _ => {}
    }
    Ok(())
}
