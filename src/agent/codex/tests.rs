use std::time::Duration;

use tokio::{process::Command, time::timeout};

use super::*;

fn fake(scenario: &str) -> Command {
    let mut command = Command::new("python3");
    command.args([
        "-u",
        "-c",
        include_str!("../../../tests/fixtures/codex_app_server.py"),
        scenario,
    ]);
    command
}

#[tokio::test]
async fn initializes_before_accepting_requests_and_shuts_down_on_eof() {
    timeout(Duration::from_secs(5), async {
        let (codex, _messages) = CodexAppServer::spawn_command(fake("handshake"))
            .await
            .unwrap();
        assert_eq!(codex.server_info().platform_os, "linux");
        let reply = codex
            .read_thread(ThreadReadParams {
                thread_id: "thread-1".into(),
                include_turns: false,
            })
            .await
            .unwrap();
        assert_eq!(reply.thread.id, "thread-1");
        assert!(codex.shutdown().await.unwrap().success());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn correlates_reordered_thread_responses_and_sends_typed_turn_commands() {
    timeout(Duration::from_secs(5), async {
        let (codex, _messages) = CodexAppServer::spawn_command(fake("threads"))
            .await
            .unwrap();
        let (developer, reviewer) = tokio::try_join!(
            codex.start_thread(ThreadStartParams {
                model: Some("dev-model".into()),
                cwd: Some("/workspace".into()),
                sandbox: Some(SandboxMode::WorkspaceWrite),
                approval_policy: Some(ApprovalPolicy::Never),
                config: Some(ThreadConfig {
                    model_reasoning_effort: "medium".into()
                }),
                ..Default::default()
            }),
            codex.start_thread(ThreadStartParams {
                model: Some("review-model".into()),
                cwd: Some("/workspace".into()),
                permissions: Some(":read-only".into()),
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(developer.thread.id, "dev-model");
        assert_eq!(reviewer.thread.id, "review-model");
        let resumed = codex
            .resume_thread(ThreadResumeParams {
                thread_id: developer.thread.id,
                exclude_turns: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(resumed.thread.id, "dev-model");
        assert_eq!(resumed.reasoning_effort.as_deref(), Some("medium"));

        let started = codex
            .start_turn(TurnStartParams {
                thread_id: reviewer.thread.id.clone(),
                input: vec![UserInput::text("Review\nthis")],
                effort: Some("high".into()),
                output_schema: Some(serde_json::json!({"type": "object"})),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(started.turn.status, TurnStatus::InProgress);

        let steered = codex
            .steer_turn(TurnSteerParams {
                thread_id: reviewer.thread.id.clone(),
                expected_turn_id: started.turn.id.clone(),
                input: vec![UserInput::text("Check the tests too")],
            })
            .await
            .unwrap();
        assert_eq!(steered.turn_id, started.turn.id);
        codex
            .interrupt_turn(TurnInterruptParams {
                thread_id: reviewer.thread.id,
                turn_id: started.turn.id,
            })
            .await
            .unwrap();
        assert!(codex.shutdown().await.unwrap().success());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn delivers_stream_events_and_tool_calls_while_a_turn_request_is_pending() {
    use serde_json::json;

    timeout(Duration::from_secs(5), async {
        let (codex, mut messages) = CodexAppServer::spawn_command(fake("stream")).await.unwrap();
        let thread = codex.start_thread(ThreadStartParams {
            dynamic_tools: Some(vec![DynamicToolSpec::Namespace {
                name: "issues".into(),
                description: "Track work".into(),
                tools: vec![DynamicToolNamespaceTool::Function(DynamicToolFunction {
                    name: "lookup".into(),
                    description: "Lookup an issue".into(),
                    input_schema: json!({"type": "object"}),
                    output_schema: Some(json!({"type": "object"})),
                    defer_loading: None,
                })],
            }]),
            ..Default::default()
        }).await.unwrap();
        assert!(matches!(
            messages.recv().await.unwrap(),
            CodexMessage::Event(CodexEvent::ThreadStarted(event)) if event.thread.id == "work"
        ));

        let (response, ()) = tokio::join!(
            codex.start_turn(TurnStartParams {
                thread_id: thread.thread.id,
                input: vec![UserInput::text("Work on ABC-1")],
                ..Default::default()
            }),
            async {
                assert!(matches!(
                    messages.recv().await.unwrap(),
                    CodexMessage::Event(CodexEvent::TurnStarted(event)) if event.turn.id == "turn-1"
                ));
                let CodexMessage::ServerRequest(ServerRequest::DynamicToolCall(call)) =
                    messages.recv().await.unwrap()
                else {
                    panic!("expected tool call");
                };
                assert!(matches!(call.id(), RequestId::Number(_)));
                assert_eq!(call.params.namespace.as_deref(), Some("issues"));
                assert_eq!(call.params.arguments, json!({"issue": "ABC-1"}));
                call.respond(DynamicToolCallResponse::Structured {
                    structured_content: json!({"title": "Test"}),
                    success: true,
                }).await.unwrap();
                assert!(matches!(
                    messages.recv().await.unwrap(),
                    CodexMessage::Event(CodexEvent::ServerRequestResolved(event))
                        if event.thread_id == "work"
                ));
                let CodexMessage::ServerRequest(ServerRequest::DynamicToolCall(call)) =
                    messages.recv().await.unwrap()
                else {
                    panic!("expected second tool call");
                };
                assert_eq!(call.id(), &RequestId::String("call-2-request".into()));
                call.respond(DynamicToolCallResponse::Content {
                    content_items: vec![DynamicToolOutput::InputText { text: "Second".into() }],
                    success: true,
                }).await.unwrap();
            },
        );
        assert_eq!(response.unwrap().turn.status, TurnStatus::InProgress);
        assert!(matches!(
            messages.recv().await.unwrap(),
            CodexMessage::Event(CodexEvent::AgentMessageDelta(event)) if event.delta == "Done"
        ));
        assert!(matches!(
            messages.recv().await.unwrap(),
            CodexMessage::Event(CodexEvent::ItemCompleted(event))
                if matches!(&event.item.kind, ThreadItemKind::AgentMessage { text, phase: Some(MessagePhase::FinalAnswer) } if text == "Done")
        ));
        assert!(matches!(
            messages.recv().await.unwrap(),
            CodexMessage::Event(CodexEvent::TokenUsageUpdated(event)) if event.token_usage.total.total_tokens == 5
        ));
        let CodexMessage::Event(CodexEvent::RateLimitsUpdated(event)) = messages.recv().await.unwrap()
        else {
            panic!("expected rate limits");
        };
        assert_eq!(event.rate_limits.primary.unwrap().used_percent, 8);
        assert!(matches!(
            messages.recv().await.unwrap(),
            CodexMessage::Event(CodexEvent::Error(event)) if event.will_retry
        ));
        let CodexMessage::Event(CodexEvent::TurnCompleted(event)) = messages.recv().await.unwrap()
        else {
            panic!("expected turn completion");
        };
        assert_eq!(event.turn.status, TurnStatus::Completed);
        assert_eq!(event.turn.items[1].id, "item-2");
        assert!(matches!(event.turn.items[1].kind, ThreadItemKind::Other));
        assert!(codex.shutdown().await.unwrap().success());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reports_rpc_and_payload_errors_and_disconnects_on_a_malformed_frame() {
    timeout(Duration::from_secs(5), async {
        let (codex, mut messages) = CodexAppServer::spawn_command(fake("errors")).await.unwrap();
        let params = |id: &str| ThreadReadParams {
            thread_id: id.into(),
            include_turns: false,
        };
        let Err(CodexError::Rpc(error)) = codex.read_thread(params("missing")).await else {
            panic!("expected RPC error");
        };
        assert_eq!(error.code, -32602);
        assert_eq!(error.message, "Unknown thread");
        assert_eq!(
            error.data,
            Some(serde_json::json!({"requested": "missing"}))
        );
        assert!(matches!(
            codex.read_thread(params("bad-result")).await,
            Err(CodexError::Json(_))
        ));
        assert_eq!(
            codex.read_thread(params("known")).await.unwrap().thread.id,
            "known"
        );
        assert!(matches!(
            codex.read_thread(params("bad-frame")).await,
            Err(CodexError::Disconnected(reason)) if reason.contains("invalid JSON-RPC frame")
        ));
        assert!(matches!(
            messages.recv().await,
            Err(CodexError::Disconnected(_))
        ));
        assert!(codex.shutdown().await.unwrap().success());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn process_exit_releases_all_waiters_and_rejects_new_requests() {
    timeout(Duration::from_secs(5), async {
        let (codex, mut messages) = CodexAppServer::spawn_command(fake("exit")).await.unwrap();
        let read = |id: &str| {
            codex.read_thread(ThreadReadParams {
                thread_id: id.into(),
                include_turns: false,
            })
        };
        let (first, second) = tokio::join!(read("thread-1"), read("thread-2"));
        assert!(matches!(first, Err(CodexError::Disconnected(_))));
        assert!(matches!(second, Err(CodexError::Disconnected(_))));
        assert!(matches!(
            read("thread-3").await,
            Err(CodexError::Disconnected(_))
        ));
        assert!(matches!(
            messages.recv().await,
            Err(CodexError::Disconnected(_))
        ));
        assert_eq!(codex.shutdown().await.unwrap().code(), Some(7));
    })
    .await
    .unwrap();
}
