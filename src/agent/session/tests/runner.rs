use super::*;
use crate::agent::{Agent, AgentSettings, Steering};
use axum::{Router, extract::Path, routing::get};
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path as FsPath, PathBuf},
    process::Stdio,
};
use tokio::net::UnixListener;

// Only the isolated test subprocess can resolve the fixture as sbx.
async fn offline(test: &str) -> Option<PathBuf> {
    const ROOT: &str = "LOOMA_AGENT_TEST_DIR";
    const PEER: &str = concat!(
        "#!/usr/bin/python3\n",
        include_str!("../../../../tests/fixtures/codex_app_server.py")
    );
    if let Some(value) = std::env::var_os(ROOT) {
        let dir = PathBuf::from(value);
        assert_eq!(std::env::current_dir().unwrap(), dir);
        assert_eq!(std::env::var_os("PATH").as_deref(), Some(dir.as_os_str()));
        assert_eq!(std::fs::read_to_string(dir.join("sbx")).unwrap(), PEER);
        return Some(dir);
    }
    let dir = tempfile::tempdir().unwrap();
    let sbx = dir.path().join("sbx");
    std::fs::write(&sbx, PEER).unwrap();
    std::fs::set_permissions(&sbx, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (_, module) = module_path!().split_once("::").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env_clear()
        .env(ROOT, dir.path())
        .env("PATH", dir.path())
        .current_dir(dir.path())
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    let result = timeout(Duration::from_secs(20), command.output())
        .await
        .expect("isolated Runner test exceeded its watchdog")
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    None
}

async fn controller(dir: &FsPath) -> Codex {
    let socket = dir.join("sbx.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let app = Router::new().route(
        "/v0/sandboxes/{id}",
        get(|Path(id): Path<String>| async move {
            assert!(id == "worker" || id == "second");
            json!({"id":id,"display_name":format!("name-{id}"),"status":"running"}).to_string()
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Codex::new(Sandbox::new(&socket).unwrap())
}

fn request(dir: &FsPath, role: Role, prompt: &str) -> (Request, mpsc::Receiver<RunEvent>) {
    let (events, received) = mpsc::channel(16);
    (
        Request {
            issue: "TEST-1".into(),
            steering: None,
            attempt_id: "attempt-1".into(),
            agent: AgentSettings::default(),
            role,
            workspace: dir.join("workspace"),
            sandbox_id: "worker".into(),
            events,
            prompt: prompt.into(),
            instructions: "fixture instructions",
            output_schema: json!({"type":"object"}),
            tools: vec![],
            resume: None,
            recover: false,
            timeout: Duration::from_secs(8),
            idle: Duration::from_secs(5),
            cancel: CancellationToken::new(),
        },
        received,
    )
}

fn trace(dir: &FsPath, kind: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.join("trace.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["kind"] == kind)
        .collect()
}

async fn run(
    runner: &dyn Runner,
    req: Request,
    mut events: mpsc::Receiver<RunEvent>,
) -> (Result<Run>, Vec<String>) {
    let execute = runner.execute(req);
    tokio::pin!(execute);
    let mut reported = Vec::new();
    loop {
        tokio::select! {
            result = &mut execute => {
                while let Ok(event) = events.try_recv() {
                    match event {
                        RunEvent::FilesChanged => reported.push("edit".into()),
                        RunEvent::Steered(id) => reported.push(id),
                        _ => panic!("turn ended with unresolved engine event"),
                    }
                }
                return (result,reported);
            }
            Some(event) = events.recv() => match event {
                RunEvent::Thread(_,ack) => ack.send(()).unwrap(),
                RunEvent::Tool(_) => panic!("unexpected forwarded tool"),
                RunEvent::FilesChanged => reported.push("edit".into()),
                RunEvent::Steered(id) => reported.push(id),
            },
        }
    }
}

#[tokio::test]
async fn thread_persistence_ack_gates_first_turn_and_roles_reuse_distinct_threads() {
    let Some(dir) =
        offline("thread_persistence_ack_gates_first_turn_and_roles_reuse_distinct_threads").await
    else {
        return;
    };
    let runner = controller(&dir).await;
    let (req, mut events) = request(&dir, Role::Developer, "must not start");
    {
        let attempt = runner.execute(req);
        tokio::pin!(attempt);
        let event = tokio::select! {
            _ = &mut attempt => panic!("finished before persistence acknowledgement"),
            event = events.recv() => event.unwrap(),
        };
        let RunEvent::Thread(id, ack) = event else {
            panic!("expected persisted thread checkpoint");
        };
        assert_eq!(id, "developer");
        assert!(trace(&dir, "turn/start").is_empty());
        drop(ack);
        assert!(matches!(attempt.await, Err(Fault::Cancelled)));
    }
    assert!(trace(&dir, "turn/start").is_empty());

    for (role, id) in [(Role::Developer, "developer"), (Role::Reviewer, "reviewer")] {
        let mut resume = None;
        for prompt in ["first", "second"] {
            let (mut req, events) = request(&dir, role, prompt);
            req.resume = resume;
            let (result, reported) = run(&runner, req, events).await;
            let result = result.unwrap();
            assert_eq!(result.session.as_deref(), Some(id));
            assert_eq!(result.output, format!("{id}: {prompt}"));
            assert!(reported.is_empty());
            resume = result.session;
        }
    }
    assert_eq!(trace(&dir, "spawn").len(), 2);
    assert_eq!(trace(&dir, "thread/start").len(), 3);
    assert_eq!(trace(&dir, "turn/start").len(), 4);
    assert!(trace(&dir, "thread/resume").is_empty());
    runner.close("unknown").await;
    runner.close("worker").await;
    runner.close("worker").await;
    assert_eq!(trace(&dir, "eof").len(), 2);
    let (mut req, events) = request(&dir, Role::Reviewer, "reopened");
    req.resume = Some("reviewer".into());
    assert_eq!(
        run(&runner, req, events).await.0.unwrap().output,
        "reviewer: reopened"
    );
    assert_eq!(trace(&dir, "thread/resume").len(), 1);
    assert_eq!(trace(&dir, "spawn").len(), 3);
    runner.close("worker").await;
}

#[tokio::test]
async fn recovered_attempts_do_not_repeat_work_and_missing_history_can_recover() {
    let Some(dir) =
        offline("recovered_attempts_do_not_repeat_work_and_missing_history_can_recover").await
    else {
        return;
    };
    let runner = controller(&dir).await;
    for (thread, output) in [
        ("history-empty", Some("history-empty: Build")),
        ("history-unrelated", Some("history-unrelated: Build")),
        ("history-completed", Some("from history")),
        ("history-active", Some("observed active")),
        ("history-failed", None),
        ("history-interrupted", None),
        ("history-inactive", None),
    ] {
        let before = trace(&dir, "turn/start").len();
        let (mut req, events) = request(&dir, Role::Developer, "Build");
        req.resume = Some(thread.into());
        req.recover = true;
        let (result, _) = run(&runner, req, events).await;
        if let Some(expected) = output {
            let run = result.unwrap();
            assert_eq!(run.output, expected);
            assert_eq!(run.session.as_deref(), Some(thread));
        } else {
            assert!(matches!(result, Err(Fault::TurnRetry(..))), "{thread}");
        }
        assert_eq!(
            trace(&dir, "turn/start").len() - before,
            usize::from(matches!(thread, "history-empty" | "history-unrelated")),
            "{thread}"
        );
    }
    let (mut req, events) = request(&dir, Role::Developer, "Build");
    req.resume = Some("missing".into());
    req.recover = true;
    assert!(matches!(
        run(&runner, req, events).await.0,
        Err(Fault::ThreadMissing)
    ));
    for thread in ["resume-retry", "history-retry"] {
        for attempt in 0..2 {
            let (mut req, events) = request(&dir, Role::Developer, "Build");
            req.resume = Some(thread.into());
            req.recover = thread == "history-retry";
            let result = run(&runner, req, events).await.0;
            if attempt == 0 {
                assert!(matches!(result, Err(Fault::Retry(..))), "{thread}");
            } else {
                assert!(result.is_ok(), "{thread} did not recover");
            }
        }
    }
    assert_eq!(trace(&dir, "thread/start").len(), 0);
    assert_eq!(trace(&dir, "thread/resume").len(), 12);
    assert_eq!(trace(&dir, "thread/read").len(), 9);
    assert_eq!(trace(&dir, "turn/start").len(), 3);
    runner.close("worker").await;
}

#[tokio::test]
async fn lost_turn_start_reuses_the_saved_attempt_after_connection_and_controller_restart() {
    let Some(dir) =
        offline("lost_turn_start_reuses_the_saved_attempt_after_connection_and_controller_restart")
            .await
    else {
        return;
    };
    let runner = controller(&dir).await;
    let (req, events) = request(&dir, Role::Developer, "lost");
    assert!(matches!(
        run(&runner, req, events).await.0,
        Err(Fault::Retry(..))
    ));
    let restarted = Codex::new(runner.sandbox.clone());
    for attempt in ["attempt-1", "attempt-2"] {
        if attempt == "attempt-2" {
            let (mut req, events) = request(&dir, Role::Developer, "lost");
            req.resume = Some("developer".into());
            req.attempt_id = attempt.into();
            assert!(matches!(
                run(&restarted, req, events).await.0,
                Err(Fault::Retry(..))
            ));
        }
        let (mut req, events) = request(&dir, Role::Developer, "lost");
        req.resume = Some("developer".into());
        req.attempt_id = attempt.into();
        req.recover = true;
        let result = run(&restarted, req, events).await.0.unwrap();
        assert_eq!(result.output, "from history");
        assert_eq!(result.session.as_deref(), Some("developer"));
    }
    for (method, count) in [
        ("spawn", 3),
        ("thread/start", 1),
        ("thread/resume", 2),
        ("thread/read", 2),
        ("turn/start", 2),
    ] {
        assert_eq!(trace(&dir, method).len(), count, "{method}");
    }
    restarted.close("worker").await;
}

#[tokio::test]
async fn completion_uses_final_stream_terminal_or_history_and_keeps_turns_separate() {
    let Some(dir) =
        offline("completion_uses_final_stream_terminal_or_history_and_keeps_turns_separate").await
    else {
        return;
    };
    let runner = controller(&dir).await;
    let mut resume = None;
    for (prompt, output) in [
        ("traffic", "final_answer"),
        ("ordinary", "developer: ordinary"),
        ("history-answer", "read back"),
        ("failed-edits", "developer: failed-edits"),
        ("early", "early answer"),
    ] {
        let (mut req, events) = request(&dir, Role::Developer, prompt);
        req.resume = resume;
        let (result, reported) = run(&runner, req, events).await;
        let result = result.unwrap();
        assert_eq!(result.output, output, "{prompt}");
        assert_eq!(
            reported,
            if prompt == "traffic" {
                vec!["edit"]
            } else {
                vec![]
            }
        );
        resume = result.session;
    }
    for prompt in ["no-answer", "reject", "failed", "interrupted"] {
        let (mut req, events) = request(&dir, Role::Developer, prompt);
        req.resume = resume.clone();
        let result = run(&runner, req, events).await.0;
        assert!(
            matches!(
                (prompt, result),
                ("no-answer", Err(Fault::Block(_)))
                    | ("reject", Err(Fault::Retry(..)))
                    | ("failed" | "interrupted", Err(Fault::TurnRetry(..)))
            ),
            "{prompt}"
        );
    }
    assert_eq!(trace(&dir, "thread/start").len(), 1);
    assert_eq!(trace(&dir, "turn/start").len(), 9);
}

#[tokio::test]
async fn terminal_event_before_rpc_response_preserves_outcome_without_started_notification() {
    let Some(dir) = offline(
        "terminal_event_before_rpc_response_preserves_outcome_without_started_notification",
    )
    .await
    else {
        return;
    };
    let runner = controller(&dir).await;
    let (mut req, events) = request(&dir, Role::Developer, "early-without-start");
    req.idle = Duration::from_secs(1);
    let result = run(&runner, req, events).await.0;
    assert_eq!(trace(&dir, "turn/start").len(), 1);
    let result = result.map(|run| run.output);
    assert!(
        matches!(&result,Ok(answer) if answer == "early answer"),
        "lost terminal result: {result:?}"
    );
}

#[tokio::test]
async fn only_confirmed_steering_acknowledges_feedback_and_tool_delivery_failure_ends_turn() {
    let Some(dir) = offline(
        "only_confirmed_steering_acknowledges_feedback_and_tool_delivery_failure_ends_turn",
    )
    .await
    else {
        return;
    };
    let runner = controller(&dir).await;
    let mut resume = None;
    for outcome in ["accepted", "reject", "mismatch", "timeout"] {
        let (mut req, events) = request(&dir, Role::Developer, &format!("steer-{outcome}"));
        req.resume = resume;
        let (send, receive) = mpsc::channel(1);
        send.try_send(Steering {
            id: "input-17".into(),
            input: "Human feedback".into(),
        })
        .unwrap();
        req.steering = Some(receive);
        let (result, events) = run(&runner, req, events).await;
        let result = result.unwrap();
        assert_eq!(
            events,
            if outcome == "accepted" {
                vec!["input-17"]
            } else {
                vec![]
            }
        );
        assert_eq!(result.output, format!("developer: steer-{outcome}"));
        resume = result.session;
    }
    assert_eq!(trace(&dir, "turn/steer").len(), 4);
    let (mut req, events) = request(&dir, Role::Developer, "tool-closed");
    req.resume = resume;
    drop(events);
    assert!(matches!(runner.execute(req).await, Err(Fault::Cancelled)));
    assert_eq!(trace(&dir, "unanswered-tool").len(), 1);
}

#[tokio::test]
async fn deadlines_distinguish_silence_activity_and_absolute_budget() {
    let Some(dir) = offline("deadlines_distinguish_silence_activity_and_absolute_budget").await
    else {
        return;
    };
    let runner = controller(&dir).await;
    let (req, events) = request(&dir, Role::Developer, "cancelled before start");
    req.cancel.cancel();
    assert!(matches!(
        run(&runner, req, events).await.0,
        Err(Fault::Cancelled)
    ));
    assert!(trace(&dir, "spawn").is_empty());
    for (prompt, expected) in [
        ("activity", None),
        ("silent", Some("idle")),
        ("deadline", Some("turn deadline")),
    ] {
        let (mut req, events) = request(&dir, Role::Developer, prompt);
        req.idle = Duration::from_millis(600);
        req.timeout = Duration::from_millis(if prompt == "deadline" { 1100 } else { 3000 });
        let result = run(&runner, req, events).await.0;
        match expected {
            Some(expected) => assert!(
                matches!(result,Err(Fault::TurnRetry(message,_)) if message.contains(expected)),
                "{prompt}"
            ),
            None => assert_eq!(result.unwrap().output, "developer: activity"),
        }
        if prompt == "activity" {
            runner.close("worker").await;
        }
    }
    let (req, events) = request(&dir, Role::Developer, "after deadline");
    assert_eq!(
        run(&runner, req, events).await.0.unwrap().output,
        "developer: after deadline"
    );
    runner.close("worker").await;
}

#[tokio::test]
async fn pushed_quota_snapshots_are_updated_by_id_and_survive_session_reconnection() {
    let Some(dir) =
        offline("pushed_quota_snapshots_are_updated_by_id_and_survive_session_reconnection").await
    else {
        return;
    };
    let runner = controller(&dir).await;
    assert!(runner.rate_limits().is_empty());
    let (req, events) = request(&dir, Role::Developer, "quota");
    let saved = run(&runner, req, events).await.0.unwrap().session;
    let read = || {
        runner
            .rate_limits()
            .into_iter()
            .map(|limit| (limit.limit_id.unwrap(), limit.primary.unwrap().used_percent))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let expected = [("long".into(), 34), ("short".into(), 78)].into();
    assert_eq!(read(), expected);
    runner.close("worker").await;
    let (mut req, events) = request(&dir, Role::Developer, "after reconnect");
    req.resume = saved;
    run(&runner, req, events).await.0.unwrap();
    assert_eq!(read(), expected);
    assert_eq!(trace(&dir, "spawn").len(), 2);
    runner.close("worker").await;
}

#[test]
fn role_settings_inherit_only_unspecified_values() {
    let config = Agent {
        model: Some("global".into()),
        reasoning_effort: Some("medium".into()),
        developer: AgentSettings {
            model: Some("dev".into()),
            reasoning_effort: None,
        },
        reviewer: AgentSettings {
            model: None,
            reasoning_effort: Some("high".into()),
        },
    };
    for (role, model, effort) in [
        (Role::Developer, "dev", "medium"),
        (Role::Reviewer, "global", "high"),
    ] {
        let settings = config.settings(role);
        assert_eq!(settings.model.as_deref(), Some(model));
        assert_eq!(settings.reasoning_effort.as_deref(), Some(effort));
    }
    let defaults = Agent::default().settings(Role::Developer);
    assert!(defaults.model.is_none());
    assert!(defaults.reasoning_effort.is_none());
}

async fn held(
    runner: &Arc<Codex>,
    dir: &FsPath,
) -> (
    tokio::task::JoinHandle<Result<Run>>,
    DynamicToolCall,
    CancellationToken,
) {
    let (request, mut events) = request(dir, Role::Developer, "hold");
    let cancel = request.cancel.clone();
    let runner = runner.clone();
    let job = tokio::spawn(async move { runner.execute(request).await });
    let event = events.recv().await.unwrap();
    let RunEvent::Thread(_, ack) = event else {
        panic!("expected initial thread");
    };
    ack.send(()).unwrap();
    let RunEvent::Tool(tool) = events.recv().await.unwrap() else {
        panic!("expected active tool");
    };
    (job, tool, cancel)
}

async fn release(tool: DynamicToolCall) {
    tool.respond(DynamicToolCallResponse::Structured {
        structured_content: json!({"ok":true}),
        success: true,
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn active_cancellation_releases_the_session_and_other_sandboxes_progress_independently() {
    let Some(dir) = offline(
        "active_cancellation_releases_the_session_and_other_sandboxes_progress_independently",
    )
    .await
    else {
        return;
    };
    let runner = Arc::new(controller(&dir).await);
    let (first, _tool, cancel) = held(&runner, &dir).await;
    let (mut other, events) = request(&dir, Role::Developer, "other worker");
    other.sandbox_id = "second".into();
    assert_eq!(
        run(runner.as_ref(), other, events).await.0.unwrap().output,
        "developer: other worker"
    );
    assert!(!first.is_finished());
    cancel.cancel();
    assert!(matches!(
        timeout(Duration::from_secs(3), first)
            .await
            .unwrap()
            .unwrap(),
        Err(Fault::Cancelled)
    ));
    let interrupted = trace(&dir, "turn/interrupt");
    assert_eq!(interrupted.len(), 1);
    assert_eq!(
        interrupted[0]["params"],
        json!({"threadId":"developer","turnId":"turn-1"})
    );
    assert_eq!(trace(&dir, "unanswered-tool").len(), 1);
    let (mut req, events) = request(&dir, Role::Developer, "recovered worker");
    req.resume = Some("developer".into());
    assert_eq!(
        run(runner.as_ref(), req, events).await.0.unwrap().output,
        "developer: recovered worker"
    );
    let spawned = trace(&dir, "spawn");
    assert_eq!(
        spawned
            .iter()
            .filter(|event| event["sandbox"] == "name-worker")
            .count(),
        2
    );
    assert_eq!(
        spawned
            .iter()
            .filter(|event| event["sandbox"] == "name-second")
            .count(),
        1
    );
    runner.close("worker").await;
    runner.close("second").await;
}

#[tokio::test]
async fn queued_execution_honors_cancellation_and_deadline_before_acquiring_the_sandbox() {
    let Some(dir) =
        offline("queued_execution_honors_cancellation_and_deadline_before_acquiring_the_sandbox")
            .await
    else {
        return;
    };
    let runner = Arc::new(controller(&dir).await);
    let (first, tool, _cancel) = held(&runner, &dir).await;
    let (mut cancelled, events) = request(&dir, Role::Developer, "must not run after cancellation");
    cancelled.resume = Some("developer".into());
    let cancel = cancelled.cancel.clone();
    let cancelled_run = run(runner.as_ref(), cancelled, events);
    tokio::pin!(cancelled_run);
    tokio::select! {
        biased;
        _ = &mut cancelled_run => panic!("second execution finished while first held the sandbox"),
        () = std::future::ready(()) => {},
    }
    cancel.cancel();
    let observed_cancel = timeout(Duration::from_millis(800), &mut cancelled_run).await;
    let (mut expired, events) = request(&dir, Role::Developer, "must not run after deadline");
    expired.resume = Some("developer".into());
    expired.timeout = Duration::from_millis(300);
    let expired_run = run(runner.as_ref(), expired, events);
    tokio::pin!(expired_run);
    let observed_timeout = timeout(Duration::from_millis(800), &mut expired_run).await;
    assert_eq!(trace(&dir, "turn/start").len(), 1);
    assert_eq!(trace(&dir, "spawn").len(), 1);
    release(tool).await;
    first.await.unwrap().unwrap();
    let late_cancel = if observed_cancel.is_err() {
        Some(cancelled_run.await.0.map(|run| run.output))
    } else {
        None
    };
    let late_timeout = if observed_timeout.is_err() {
        Some(expired_run.await.0.map(|run| run.output))
    } else {
        None
    };
    runner.close("worker").await;
    assert!(
        matches!(observed_cancel, Ok((Err(Fault::Cancelled), _)))
            && matches!(observed_timeout, Ok((Err(Fault::TurnRetry(..)), _)))
            && trace(&dir, "turn/start").len() == 1,
        "queued cancellation/timeout missed their waiting budgets (late cancellation={late_cancel:?}, late deadline={late_timeout:?}, started turns={})",
        trace(&dir, "turn/start").len()
    );
}

#[tokio::test]
async fn closing_a_busy_session_does_not_allow_an_overlapping_session_for_the_same_sandbox() {
    let Some(dir) = offline(
        "closing_a_busy_session_does_not_allow_an_overlapping_session_for_the_same_sandbox",
    )
    .await
    else {
        return;
    };
    let runner = Arc::new(controller(&dir).await);
    let (first, tool, _cancel) = held(&runner, &dir).await;
    let close = runner.close("worker");
    tokio::pin!(close);
    tokio::select! {
        biased;
        _ = &mut close => panic!("close returned while the first turn was active"),
        () = std::future::ready(()) => {},
    }
    let (req, mut events) = request(&dir, Role::Developer, "after close");
    let next = runner.execute(req);
    tokio::pin!(next);
    let early = tokio::select! {
        result = &mut next => panic!("replacement run resolved before active turn: {:?}",result.err()),
        early = timeout(Duration::from_secs(1),events.recv()) => early.ok().flatten(),
    };
    let overlapping = early.is_some();
    release(tool).await;
    first.await.unwrap().unwrap();
    close.await;
    if let Some(RunEvent::Thread(_, ack)) = early {
        ack.send(()).unwrap();
    }
    let result = loop {
        tokio::select! {
            result = &mut next => break result.unwrap(),
            Some(event)=events.recv() => match event {
                RunEvent::Thread(_,ack) => ack.send(()).unwrap(),
                _ => panic!("unexpected queued event"),
            }
        }
    };
    assert_eq!(result.output, "developer: after close");
    runner.close("worker").await;
    assert_eq!(trace(&dir, "spawn").len(), 2);
    assert!(
        !overlapping,
        "a second same-sandbox process created a thread while the first had an active turn"
    );
}

#[tokio::test]
async fn concurrent_runs_on_one_sandbox_reuse_one_connection_and_serialize_turns() {
    let Some(dir) =
        offline("concurrent_runs_on_one_sandbox_reuse_one_connection_and_serialize_turns").await
    else {
        return;
    };
    let runner = Arc::new(controller(&dir).await);
    let (first, tool, _cancel) = held(&runner, &dir).await;
    let (mut req, events) = request(&dir, Role::Developer, "next");
    req.resume = Some("developer".into());
    let next = run(runner.as_ref(), req, events);
    tokio::pin!(next);
    assert!(
        timeout(Duration::from_secs(1), &mut next).await.is_err(),
        "competing execution finished while the first turn held the sandbox"
    );
    assert!(!first.is_finished(), "first turn released before the check");
    assert_eq!(trace(&dir, "spawn").len(), 1, "a second App Server started");
    assert_eq!(trace(&dir, "turn/start").len(), 1, "turns overlapped");
    release(tool).await;
    first.await.unwrap().unwrap();
    assert_eq!(next.await.0.unwrap().output, "developer: next");
    assert_eq!(trace(&dir, "turn/start").len(), 2);
    assert_eq!(trace(&dir, "spawn").len(), 1);
    runner.close("worker").await;
}

#[tokio::test]
async fn public_spawn_uses_the_default_cli_socket_configuration() {
    let Some(dir) = offline("public_spawn_uses_the_default_cli_socket_configuration").await else {
        return;
    };
    let (server, mut messages) = CodexAppServer::spawn("default-worker").await.unwrap();
    assert!(server.shutdown().await.unwrap().success());
    assert!(matches!(
        messages.recv().await,
        Err(CodexError::Disconnected(_))
    ));
    let spawned = trace(&dir, "spawn");
    assert_eq!(spawned.len(), 1);
    assert_eq!(spawned[0]["sandbox"], "default-worker");
}
