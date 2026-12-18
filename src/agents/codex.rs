use super::stream::{Stream, failure, invalid};
use crate::domain::{Fault, Request, Result, Role};
use serde_json::Value;
use std::path::Path;
use tokio::process::Command;

pub(super) const FLAGS: &[&str] = &[
    "--dangerously-bypass-approvals-and-sandbox",
    "--ephemeral",
    "--json",
    "--output-schema",
    "--cd",
    "--skip-git-repo-check",
    "--ignore-user-config",
    "--ignore-rules",
    "--model",
];

pub(super) const CHATGPT_CONFIG: &[&str] = &[
    "-c",
    "cli_auth_credentials_store=\"file\"",
    "-c",
    "forced_login_method=\"chatgpt\"",
];

pub(super) fn configure(cmd: &mut Command, r: &Request, schema: &Path, key: Option<String>) {
    cmd.args([
        "exec",
        "--json",
        "--ignore-user-config",
        "--ignore-rules",
        "--dangerously-bypass-approvals-and-sandbox",
        "-c",
        "shell_environment_policy.ignore_default_excludes=false",
        "--output-schema",
    ])
    .arg(schema);
    if let Some(key) = key {
        cmd.env("CODEX_API_KEY", key);
    } else {
        cmd.args(CHATGPT_CONFIG)
            .args(["-c", "model_provider=\"openai\""]);
    }
    if r.role == Role::Reviewer {
        cmd.args(["--ephemeral", "--skip-git-repo-check"]);
    }
    if let Some(model) = &r.agent.model {
        cmd.arg("--model").arg(model);
    }
    if let Some(id) = &r.resume {
        // Sessions created under the old launcher can still refer to /work.
        cmd.arg("--cd")
            .arg(&r.workspace)
            .args(["resume", "--all"])
            .arg(id);
    }
    cmd.arg("-");
}

pub(super) fn exit_failure(r: &Request, stderr: &str, code: Option<i32>) -> Fault {
    if code == Some(2)
        && stderr.lines().any(|line| {
            [
                "error: a value is required",
                "error: unexpected argument",
                "error: invalid value",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        })
    {
        return Fault::Block("Codex rejected Twillom's launch arguments (exit code 2)".into());
    }
    failure(r, stderr, None)
}

pub(super) fn event(stream: &mut Stream, r: &Request, kind: &str, e: &Value) -> Result<()> {
    if stream.complete {
        return Err(invalid());
    }
    match kind {
        "thread.started" => stream.session(r, &e["thread_id"])?,
        "turn.started" if !stream.started => stream.started = true,
        "turn.started" => return Err(invalid()),
        "item.completed" if e["item"]["type"] == "agent_message" => {
            let text = e["item"]["text"].as_str().ok_or_else(invalid)?;
            stream.result = super::strict::parse(text.as_bytes()).ok();
        }
        "turn.completed" if stream.started => stream.complete = true,
        "error" | "turn.failed" => {
            let error = failure(
                r,
                &e.to_string(),
                e["retry_after"]
                    .as_u64()
                    .or_else(|| e["error"]["retry_after"].as_u64()),
            );
            // The CLI also emits recoverable reconnect notices as error events.
            if kind == "turn.failed" || !matches!(error, Fault::Retry(..)) {
                return Err(error);
            }
        }
        _ => {}
    }
    Ok(())
}
