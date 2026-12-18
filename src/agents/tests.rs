use super::*;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const SESSION: &str = "0199a213-81c0-7800-8aa1-bbab2a035a53";
const CODEX: &str = r#"
{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}
{"type":"turn.started"}
{"type":"item.completed","item":{"type":"agent_message","text":"{\"candidate\":true}"}}
{"type":"turn.completed","usage":{"input_tokens":21,"output_tokens":9}}
"#;

fn fixture(root: &TempDir, provider: Provider, role: Role, script: &str) -> Request {
    let workspace = root.path().join("issue");
    std::fs::create_dir_all(workspace.join(".git")).unwrap();
    let binary = root.path().join("fake");
    std::fs::write(
        &binary,
        format!("#!/bin/sh\nset -eu\ncat >/dev/null\n{script}\n"),
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    Request {
        attempt_id: "example".into(),
        agent: Agent {
            provider,
            binary,
            model: None,
            api_key_env: Some("PATH".into()),
            codex_auth_dir: None,
        },
        workspace,
        role,
        prompt: "Test".into(),
        resume: None,
        cancel: CancellationToken::new(),
        timeout: Duration::from_secs(5),
        idle: Duration::from_secs(3),
    }
}

#[tokio::test]
async fn codex_uses_host_permissions_and_preserves_developer_session() {
    let root = tempfile::tempdir().unwrap();
    let mut req = fixture(
        &root,
        Provider::Codex,
        Role::Developer,
        &format!(
            r#"
test "$1" = exec
test -n "$CODEX_API_KEY"
test -z "${{LINEAR_API_KEY:-}}${{GITHUB_TOKEN:-}}"
test -r /etc/passwd
test "$PWD" = '{}/issue'
test -n "$HOME"
case "$*" in
    *--dangerously-bypass-approvals-and-sandbox*--output-schema*) ;;
    *) exit 1;;
esac
while [ "$1" != --output-schema ]; do shift; done
test -f "$2"
touch .git/permission-test edit
case "$*" in
    *"resume --all {SESSION} -"*) test -f "$CODEX_HOME/memory";;
    *) touch "$CODEX_HOME/memory";;
esac
cat <<'END'
{CODEX}
END
"#,
            root.path().display()
        ),
    );
    let run = Cli.execute(req).await.unwrap();
    assert_eq!(run.output["candidate"], true);
    assert_eq!(run.session.as_deref(), Some(SESSION));
    let script = std::fs::read_to_string(root.path().join("fake")).unwrap();
    req = fixture(&root, Provider::Codex, Role::Developer, &script);
    assert!(req.workspace.join("edit").exists());
    assert!(req.workspace.join(".git/permission-test").exists());
    req.resume = run.session;
    Cli.execute(req).await.unwrap();
}

fn direct(r: &Request) -> Command {
    let mut cmd = Command::new(&r.agent.binary);
    cmd.env_clear()
        .current_dir(&r.workspace)
        .process_group(0)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

#[tokio::test]
async fn claude_review_starts_fresh_with_read_only_tools() {
    let root = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let request = fixture(
            &root,
            Provider::Claude,
            Role::Reviewer,
            r#"
test "$1" = "-p"
test -n "$ANTHROPIC_API_KEY"
test -z "${CODEX_API_KEY:-}"
test ! -e "$CLAUDE_CONFIG_DIR/history"
touch "$CLAUDE_CONFIG_DIR/history"
case "$*" in
    *Bash*|*Edit*|*resume*) exit 1;;
    *--bare*--json-schema*--no-session-persistence*) ;;
    *) exit 1;;
esac
echo '{"type":"result","is_error":false,"subtype":"success","session_id":"0199a213-81c0-7800-8aa1-bbab2a035a53","structured_output":{"ok":true}}'
"#,
        );
        let run = Cli.execute(request).await.unwrap();
        assert!(run.session.is_none());
        assert_eq!(run.output["ok"], true);
    }
    let mut request = fixture(&root, Provider::Claude, Role::Reviewer, "exit 1");
    request.resume = Some(SESSION.into());
    assert!(matches!(Cli.execute(request).await, Err(Fault::Block(_))));
}

#[tokio::test]
async fn rejects_bad_streams_failed_turns_or_nonzero_exit() {
    let root = tempfile::tempdir().unwrap();
    for (provider, script) in [
        (Provider::Codex, "exit 0"),
        (Provider::Codex, "echo not-json"),
        (
            Provider::Claude,
            r#"echo '{"type":"result","is_error":false,"subtype":"success","structured_output":{"verdict":"blocked","verdict":"approved"}}'"#,
        ),
        (
            Provider::Codex,
            r#"echo '{"type":"turn.started"}'
echo '{"type":"turn.completed"}'"#,
        ),
        (
            Provider::Claude,
            r#"echo '{"type":"result","is_error":true,"subtype":"success","result":"authentication failed","structured_output":{"verdict":"approved"}}'"#,
        ),
        (
            Provider::Claude,
            r#"echo '{"type":"result","is_error":false,"subtype":"success","result":"looks good"}'"#,
        ),
        (
            Provider::Codex,
            &format!("cat <<'END'\n{CODEX}\nEND\nexit 2"),
        ),
    ] {
        let request = fixture(&root, provider, Role::Reviewer, script);
        assert!(matches!(
            supervise(&request, direct(&request)).await,
            Err(Fault::Block(_))
        ));
    }
}

#[tokio::test]
async fn provider_limits_and_resume_failure_are_distinct() {
    let root = tempfile::tempdir().unwrap();
    for (provider, script) in [
        (
            Provider::Codex,
            r#"echo '{"type":"turn.failed","error":{"message":"rate limit exceeded","retry_after":15}}'"#,
        ),
        (
            Provider::Claude,
            r#"echo '{"type":"system","subtype":"api_retry","error_status":429,"retry_delay_ms":14500}'"#,
        ),
    ] {
        let request = fixture(&root, provider, Role::Developer, script);
        assert!(matches!(
            supervise(&request, direct(&request)).await,
            Err(Fault::RateLimited(Some(15)))
        ));
    }
    let mut request = fixture(
        &root,
        Provider::Claude,
        Role::Developer,
        "echo 'No conversation found' >&2; exit 1",
    );
    request.resume = Some(SESSION.into());
    assert!(matches!(
        supervise(&request, direct(&request)).await,
        Err(Fault::Resume)
    ));
}

#[tokio::test]
async fn deadlines_and_cancellation_kill_descendants() {
    let root = tempfile::tempdir().unwrap();
    for mode in ["hard", "idle", "cancel"] {
        let mut r = fixture(
            &root,
            Provider::Codex,
            Role::Developer,
            "(sleep 0.5; touch leaked) & wait",
        );
        let cutoff = Duration::from_millis(100);
        match mode {
            "hard" => r.timeout = cutoff,
            "idle" => r.idle = cutoff,
            _ => {
                let token = r.cancel.clone();
                tokio::spawn(async move {
                    sleep(cutoff).await;
                    token.cancel();
                });
            }
        }
        let result = timeout(Duration::from_secs(1), supervise(&r, direct(&r)))
            .await
            .unwrap();
        if mode == "cancel" {
            assert!(matches!(result, Err(Fault::Cancelled)));
        } else {
            assert!(matches!(result, Err(Fault::Retry(..))));
        }
    }
    sleep(Duration::from_millis(550)).await;
    assert!(!root.path().join("issue/leaked").exists());
}

#[tokio::test]
async fn doctor_rejects_missing_program() {
    let root = tempfile::tempdir().unwrap();
    let mut request = fixture(&root, Provider::Claude, Role::Reviewer, "");
    request.agent.binary = root.path().join("missing");
    assert!(matches!(
        Cli.doctor(&request.agent).await,
        Err(Fault::Block(_))
    ));
}

#[tokio::test]
async fn idle_timeout_survives_early_stdout_close() {
    let root = tempfile::tempdir().unwrap();
    let mut r = fixture(
        &root,
        Provider::Codex,
        Role::Developer,
        "exec 1>&-; sleep 2",
    );
    r.idle = Duration::from_millis(100);
    let result = timeout(Duration::from_millis(800), supervise(&r, direct(&r)))
        .await
        .unwrap();
    assert!(matches!(result, Err(Fault::Retry(..))));
}

#[tokio::test]
async fn failed_claude_auth_cannot_be_classified_by_digits_in_session_id() {
    let root = tempfile::tempdir().unwrap();
    let r = fixture(
        &root,
        Provider::Claude,
        Role::Reviewer,
        r#"echo '{"type":"result","is_error":true,"subtype":"success","result":"authentication failed","session_id":"0199a429-81c0-7800-8aa1-bbab2a035a53"}'"#,
    );
    assert!(matches!(
        supervise(&r, direct(&r)).await,
        Err(Fault::Block(_))
    ));
}

#[test]
fn alternate_roles_use_correct_session_and_permission_arguments() {
    let root = tempfile::tempdir().unwrap();
    let schema = root.path().join("schema.json");
    fs::write(&schema, "{}").unwrap();
    for (provider, role) in [
        (Provider::Codex, Role::Reviewer),
        (Provider::Claude, Role::Developer),
    ] {
        let mut req = fixture(&root, provider, role, "");
        req.agent.model = Some("test-model".into());
        if role == Role::Developer {
            fs::create_dir(root.path().join("issue.claude-home")).unwrap();
            req.resume = Some(SESSION.into());
        }
        let cmd = launch(&req, root.path(), None).unwrap();
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        let envs: Vec<_> = cmd
            .as_std()
            .get_envs()
            .map(|(name, _)| name.to_str().unwrap())
            .collect();
        assert!(!args.contains(&req.prompt.as_str()));
        assert!(!envs.contains(&"LINEAR_API_KEY") && !envs.contains(&"GITHUB_TOKEN"));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--model", "test-model"])
        );
        match provider {
            Provider::Codex => {
                assert!(
                    args.windows(2)
                        .any(|pair| pair == ["--output-schema", schema.to_str().unwrap()])
                );
                assert!(args.contains(&"--dangerously-bypass-approvals-and-sandbox"));
                assert!(!args.contains(&"--sandbox"));
                assert!(args.contains(&"--ephemeral") && !args.contains(&"resume"));
                assert_eq!(args.last(), Some(&"-"));
            }
            Provider::Claude => {
                assert!(args.windows(2).any(|pair| pair == ["--resume", SESSION]));
                assert!(
                    args.windows(2)
                        .any(|pair| pair == ["--output-format", "stream-json"])
                );
                assert!(args.contains(&"--bare") && !args.contains(&"--no-session-persistence"));
            }
        }
    }
}

fn subscription_cache(access: &str) -> String {
    serde_json::json!({
        "auth_mode":"chatgpt",
        "OPENAI_API_KEY":null,
        "tokens":{
            "id_token":"fixture-id-token",
            "access_token":access,
            "refresh_token":"fixture-refresh-token",
            "account_id":"fixture-account"
        }
    })
    .to_string()
}

fn subscription_dir(root: &Path) -> std::path::PathBuf {
    let auth = root.join("account");
    private_directory(&auth).unwrap();
    let path = auth.join("auth.json");
    fs::write(&path, subscription_cache("fixture-access-token")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    auth
}

#[tokio::test]
async fn codex_subscription_refreshes_login_and_keeps_review_context_separate() {
    let root = tempfile::tempdir().unwrap();
    let auth = subscription_dir(root.path());
    let mut developer = fixture(
        &root,
        Provider::Codex,
        Role::Developer,
        &format!(
            r#"
test -z "${{CODEX_API_KEY:-}}${{OPENAI_API_KEY:-}}"
test "$CODEX_HOME" != "{}"
case "$*" in *'forced_login_method="chatgpt"'*) ;; *) exit 1 ;; esac
test -f "$CODEX_HOME/auth.json"
grep -q fixture-access-token "$CODEX_HOME/auth.json"
printf developer-log >"$CODEX_HOME/sessions/developer"
printf '%s' '{}' >"$CODEX_HOME/auth.json"
cat <<'END'
{CODEX}
END
"#,
            auth.display(),
            subscription_cache("fixture-new-token")
        ),
    );
    developer.agent.api_key_env = None;
    developer.agent.codex_auth_dir = Some(auth.clone());
    let run = Cli.execute(developer).await.unwrap();
    assert_eq!(run.session.as_deref(), Some(SESSION));
    assert!(
        fs::read_to_string(auth.join("auth.json"))
            .unwrap()
            .contains("fixture-new-token")
    );
    assert!(
        !root
            .path()
            .join("issue.codex-home/.codex/auth.json")
            .exists()
    );
    assert!(
        root.path()
            .join("issue.codex-home/.codex/sessions/developer")
            .is_file()
    );

    let mut review = fixture(
        &root,
        Provider::Codex,
        Role::Reviewer,
        &format!(
            r#"
test ! -e "$CODEX_HOME/sessions/developer"
grep -q fixture-new-token "$CODEX_HOME/auth.json"
cat <<'END'
{}
END
"#,
            CODEX.replace(
                r#"{\"candidate\":true}"#,
                r#"{\"summary\":\"fixture-new-token\"}"#
            )
        ),
    );
    review.agent.api_key_env = None;
    review.agent.codex_auth_dir = Some(auth.clone());
    let run = Cli.execute(review).await.unwrap();
    assert_eq!(run.output["summary"], "[REDACTED]");
    assert!(run.session.is_none());

    let mut resumed = fixture(
        &root,
        Provider::Codex,
        Role::Developer,
        &format!(
            r#"
case "$*" in
    *"resume --all {SESSION} -"*) ;;
    *) exit 1;;
esac
test -f "$CODEX_HOME/sessions/developer"
grep -q fixture-new-token "$CODEX_HOME/auth.json"
cat <<'END'
{CODEX}
END
"#
        ),
    );
    resumed.agent.api_key_env = None;
    resumed.agent.codex_auth_dir = Some(auth);
    resumed.resume = Some(SESSION.into());
    assert_eq!(
        Cli.execute(resumed).await.unwrap().session.as_deref(),
        Some(SESSION)
    );
}

#[test]
fn codex_subscription_refuses_api_key_and_unsafe_cache_file() {
    let root = tempfile::tempdir().unwrap();
    let dir = subscription_dir(root.path());
    let cache = dir.join("auth.json");
    fs::write(
        &cache,
        r#"{"auth_mode":"api_key","OPENAI_API_KEY":"fixture"}"#,
    )
    .unwrap();
    assert!(matches!(
        codex_auth::StagedAuth::new(&dir),
        Err(Fault::Block(_))
    ));
    let target = root.path().join("private");
    fs::rename(&cache, &target).unwrap();
    std::os::unix::fs::symlink(&target, &cache).unwrap();
    assert!(matches!(
        codex_auth::StagedAuth::new(&dir),
        Err(Fault::Block(_))
    ));
}

#[tokio::test]
async fn codex_doctor_checks_chatgpt_login_without_a_model_key() {
    let root = tempfile::tempdir().unwrap();
    let auth = subscription_dir(root.path());
    let mut request = fixture(
        &root,
        Provider::Codex,
        Role::Reviewer,
        r#"
case "$*" in
    "login status"*) test -z "${CODEX_API_KEY:-}"
                     grep -q fixture-access-token "$CODEX_HOME/auth.json"
                     printf '%s\n' 'Logged in using ChatGPT' ;;
    --version) printf '%s\n' 'codex fixture' ;;
    *--help) printf '%s\n' 'SESSION_ID --all --cd --dangerously-bypass-approvals-and-sandbox --ephemeral --json --output-schema --skip-git-repo-check --ignore-user-config --ignore-rules --model' ;;
    *) exit 1 ;;
esac
"#,
    );
    request.agent.api_key_env = None;
    request.agent.codex_auth_dir = Some(auth.clone());
    Cli.doctor(&request.agent).await.unwrap();
    fs::remove_file(auth.join("auth.json")).unwrap();
    assert!(
        matches!(Cli.doctor(&request.agent).await, Err(Fault::Block(reason)) if reason.contains("Codex needs a private ChatGPT login"))
    );
}

#[test]
fn codex_subscription_runs_both_roles_with_host_permissions() {
    let root = tempfile::tempdir().unwrap();
    for role in [Role::Developer, Role::Reviewer] {
        let request = fixture(&root, Provider::Codex, role, "");
        let mut cmd = Command::new("/agent");
        let schema = root.path().join("schema.json");
        codex::configure(&mut cmd, &request, &schema, None);
        let arguments: Vec<_> = cmd.as_std().get_args().collect();
        assert!(arguments.contains(&"--dangerously-bypass-approvals-and-sandbox".as_ref()));
        assert!(!arguments.contains(&"--sandbox".as_ref()));
        assert_eq!(
            arguments.contains(&"--ephemeral".as_ref()),
            role == Role::Reviewer
        );
    }
}

#[tokio::test]
async fn codex_argument_errors_report_the_failure_without_echoing_stderr() {
    let root = tempfile::tempdir().unwrap();
    let request = fixture(
        &root,
        Provider::Codex,
        Role::Developer,
        r#"
echo "error: invalid value 'sensitive-example' for '--model'" >&2
exit 2
"#,
    );
    let result = supervise(&request, direct(&request)).await;
    assert!(
        matches!(result, Err(Fault::Block(ref message)) if message.contains("rejected Twillom's launch arguments") && !message.contains("sensitive-example")),
        "{result:?}"
    );
}

#[tokio::test]
async fn successful_agent_cannot_leave_background_jobs_in_its_process_group() {
    let root = tempfile::tempdir().unwrap();
    let request = fixture(
        &root,
        Provider::Codex,
        Role::Developer,
        &format!(
            r#"
(sleep 0.25; touch background-leaked) </dev/null >/dev/null 2>&1 &
cat <<'END'
{CODEX}
END
"#
        ),
    );
    Cli.execute(request).await.unwrap();
    sleep(Duration::from_millis(400)).await;
    assert!(!root.path().join("issue/background-leaked").exists());
}
