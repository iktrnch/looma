use crate::domain::{Request, Role};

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
            [
                "-c",
                "approval_policy=\"never\"",
                "--sandbox",
                "read-only",
                "--skip-git-repo-check",
            ]
            .into_iter()
            .map(str::to_owned),
        ),
    }
    if let Some(model) = &r.agent.model {
        args.extend(["--model".into(), model.clone()]);
    }
    if let Some(id) = &r.resume {
        args.extend(["resume".into(), id.clone()]);
    }
    args
}
