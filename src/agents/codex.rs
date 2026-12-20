use super::stream::{Stream, failure, invalid};
use crate::domain::{Fault, Request, Result, Role};
use serde_json::Value;

// All input reaches the wrapper as arguments or a file in the worker. The
// prompt is consumed on stdin and unlinked before any model tools can run.
const READ_PROMPT: &str = r#"set -eu
umask 077
prompt=$1
role_home=$2
shift 2
kit_home=${CODEX_HOME:-"$HOME/.codex"}
export CODEX_HOME="$kit_home/looma/$role_home"
mkdir -p -- "$CODEX_HOME"
if [ -f "$kit_home/config.toml" ]; then
    cp -- "$kit_home/config.toml" "$CODEX_HOME/config.toml"
fi
# Reuse the authentication marker injected by the Docker kit within this VM.
# Its model proxy owns the actual credential; Looma never reads the marker.
if [ -f "$kit_home/auth.json" ] && [ ! -e "$CODEX_HOME/auth.json" ]; then
    ln -s -- "$kit_home/auth.json" "$CODEX_HOME/auth.json"
fi
exec 3<"$prompt"
rm -f -- "$prompt"
exec codex "$@" - <&3 3<&-
"#;

pub(super) fn launch(r: &Request, prompt: &str, schema: &str) -> Vec<String> {
    let role_home = match r.role {
        Role::Developer => "developer".to_owned(),
        Role::Reviewer => format!("review-{}", r.review_round),
    };
    let mut args: Vec<_> = [
        "sh",
        "-c",
        READ_PROMPT,
        "looma-codex",
        prompt,
        &role_home,
        "exec",
        "--json",
        "--output-schema",
        schema,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    match r.role {
        Role::Developer => args.push("--yolo".into()),
        Role::Reviewer => args.extend(
            ["-c", "approval_policy=\"never\"", "--sandbox", "read-only"]
                .into_iter()
                .map(str::to_owned),
        ),
    }
    if r.role == Role::Reviewer {
        args.push("--skip-git-repo-check".into());
    }
    if let Some(model) = &r.agent.model {
        args.extend(["--model".into(), model.clone()]);
    }
    if let Some(id) = &r.resume {
        args.extend(["resume".into(), id.clone()]);
    }
    args
}

pub(super) fn exit_failure(r: &Request, stderr: &str, code: i32) -> Fault {
    if code == 2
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
        return Fault::Block("Codex rejected Looma's launch arguments (exit code 2)".into());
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
            // A reconnect can emit an error event before a successful turn.
            // Keep the classification until seeing the final process status.
            if kind == "turn.failed" || !matches!(error, Fault::Retry(..)) {
                stream.failure = Some(error);
            }
        }
        _ => {}
    }
    Ok(())
}
