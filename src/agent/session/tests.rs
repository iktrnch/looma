mod runner;

use super::*;
use std::time::Duration;
use tokio::{process::Command, time::timeout};
use tokio_util::sync::CancellationToken;

async fn server(scenario: &str, quota: Quota) -> Session {
    let mut command = Command::new("/usr/bin/python3");
    command.env_clear().args([
        "-u",
        "-c",
        include_str!("../../../tests/fixtures/codex_app_server.py"),
        scenario,
    ]);
    let (server, messages) = CodexAppServer::spawn_command(command).await.unwrap();
    Session::new(server, messages, quota)
}

async fn run(session: &mut Session, role: Role, resume: Option<String>, progress: bool) -> Run {
    let (events, mut incoming) = mpsc::channel(8);
    let mut request = Request {
        issue: "TEST-1".into(),
        steering: None,
        attempt_id: "attempt-1".into(),
        agent: super::super::AgentSettings {
            model: None,
            reasoning_effort: Some(
                if role == Role::Developer {
                    "medium"
                } else {
                    "high"
                }
                .into(),
            ),
        },
        role,
        workspace: "/workspace".into(),
        sandbox_id: "worker".into(),
        events,
        prompt: "Build index".into(),
        instructions: "Test fixture",
        output_schema: crate::engine::types::schema(role),
        tools: vec![crate::engine::types::progress_tool()],
        recover: resume.is_some(),
        resume,
        timeout: Duration::from_secs(5),
        idle: Duration::from_secs(5),
        cancel: CancellationToken::new(),
    };
    if progress {
        let (send, receive) = mpsc::channel(1);
        send.try_send(super::super::Steering {
            id: "input-1".into(),
            input: "Use a stable sort.".into(),
        })
        .unwrap();
        request.steering = Some(receive);
    }
    let mut steered = false;
    let mut called = false;
    let mut edits = 0;
    let run = session.execute(&mut request);
    tokio::pin!(run);
    loop {
        tokio::select! {
            result = &mut run => {
                while let Ok(event) = incoming.try_recv() {
                    match event {
                        RunEvent::FilesChanged => edits += 1,
                        RunEvent::Steered(id) => { assert_eq!(id, "input-1"); steered = true; }
                        _ => panic!("unexpected event"),
                    }
                }
                assert_eq!(called, progress);
                assert_eq!(steered, progress);
                assert_eq!(edits, usize::from(progress));
                return result.unwrap();
            }
            Some(event) = incoming.recv() => match event {
                RunEvent::FilesChanged => edits += 1,
                RunEvent::Steered(id) => { assert_eq!(id, "input-1"); steered = true; }
                RunEvent::Thread(thread, ack) => {
                    assert_eq!(thread, if role == Role::Developer { "developer" } else { "reviewer" });
                    ack.send(()).unwrap();
                }
                RunEvent::Tool(call) => {
                    assert_eq!(call.params.arguments["message"], "Index built");
                    called = true;
                    call.respond(DynamicToolCallResponse::Content {
                        content_items: vec![DynamicToolOutput::InputText {text: "Posted".into()}],
                        success: true,
                    }).await.unwrap();
                }
            }
        }
    }
}

#[tokio::test]
async fn recovers_a_completed_turn_and_reviews_in_a_separate_thread() {
    timeout(Duration::from_secs(5), async {
        let quota: Quota = Arc::default();
        let mut first = server("workflow-first", quota.clone()).await;
        let developer = run(&mut first, Role::Developer, None, true).await;
        assert_eq!(developer.output, r#"{"summary":"saved"}"#);
        assert_eq!(
            quota.lock().unwrap()[&None]
                .primary
                .as_ref()
                .unwrap()
                .resets_at,
            Some(2147483647)
        );
        first.close().await;

        let mut restarted = server("workflow-restart", quota).await;
        let resumed = run(
            &mut restarted,
            Role::Developer,
            developer.session.clone(),
            false,
        )
        .await;
        assert_eq!(resumed.session, developer.session);
        assert_eq!(resumed.output, developer.output);
        let reviewer = run(&mut restarted, Role::Reviewer, None, false).await;
        assert_eq!(reviewer.session.as_deref(), Some("reviewer"));
        assert_eq!(reviewer.output, "independent");
        restarted.close().await;
    })
    .await
    .unwrap();
}
