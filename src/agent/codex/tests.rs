use std::time::Duration;

use tokio::{process::Command, time::timeout};

use super::*;

fn fake(scenario: &str) -> Command {
    let mut command = Command::new("/usr/bin/python3");
    command.env_clear().args([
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

fn read(id: &str) -> ThreadReadParams {
    ThreadReadParams {
        thread_id: id.into(),
        include_turns: true,
    }
}

async fn fixture(scenario: &str) -> (CodexAppServer, CodexMessages) {
    timeout(
        Duration::from_secs(5),
        CodexAppServer::spawn_command(fake(scenario)),
    )
    .await
    .unwrap()
    .unwrap()
}

async fn reaped(dir: &tempfile::TempDir) {
    let data = std::fs::read_to_string(dir.path().join("trace.jsonl")).unwrap();
    let trace: serde_json::Value = serde_json::from_str(data.lines().next().unwrap()).unwrap();
    let pid = trace["pid"].as_u64().unwrap();
    timeout(Duration::from_secs(7), async {
        while Path::new(&format!("/proc/{pid}")).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("App Server process was not reaped");
}

#[tokio::test]
async fn handshake_failures_release_the_peer_and_allow_a_new_connection() {
    for scenario in ["init-rejected", "init-invalid", "init-exit"] {
        let dir = tempfile::tempdir().unwrap();
        let mut command = fake(scenario);
        command.env("LOOMA_AGENT_TEST_DIR", dir.path());
        let failure = timeout(
            Duration::from_secs(5),
            CodexAppServer::spawn_command(command),
        )
        .await
        .unwrap();
        assert!(
            matches!(
                (scenario, failure),
                ("init-rejected", Err(CodexError::Rpc(_)))
                    | ("init-invalid", Err(CodexError::Json(_)))
                    | ("init-exit", Err(CodexError::Disconnected(_)))
            ),
            "{scenario}"
        );
        reaped(&dir).await;
    }
    let (server, _messages) = fixture("handshake").await;
    let result = server
        .read_thread(ThreadReadParams {
            thread_id: "thread-1".into(),
            include_turns: false,
        })
        .await
        .unwrap();
    assert_eq!(result.thread.id, "thread-1");
    assert!(server.shutdown().await.unwrap().success());
}

#[tokio::test]
async fn initialization_timeout_closes_stdio_and_reaps_the_peer() {
    let dir = tempfile::tempdir().unwrap();
    let mut command = fake("init-timeout");
    command.env("LOOMA_AGENT_TEST_DIR", dir.path());
    let failure = timeout(
        INITIALIZE_TIMEOUT + Duration::from_secs(3),
        CodexAppServer::spawn_command(command),
    )
    .await
    .expect("initialize did not respect its deadline");
    assert!(matches!(failure, Err(CodexError::InitializeTimeout)));
    reaped(&dir).await;
}

#[tokio::test]
async fn cancelled_request_and_unrelated_late_responses_cannot_resolve_the_next_rpc() {
    timeout(Duration::from_secs(5),async {
        let (server, mut messages) = fixture("late-response").await;
        {
            let pending = server.read_thread(read("cancel-this"));
            tokio::pin!(pending);
            tokio::select! {
                result = &mut pending => panic!("abandoned RPC resolved: {result:?}"),
                event = messages.recv() => assert!(matches!(event.unwrap(),CodexMessage::Event(CodexEvent::ThreadClosed(event)) if event.thread_id=="abandoned")),
            }
        }
        assert_eq!(server.read_thread(read("still-live")).await.unwrap().thread.id,"still-live");
        assert!(server.shutdown().await.unwrap().success());
    }).await.unwrap();
}

#[tokio::test]
async fn disconnect_drains_buffered_events_in_order_and_fails_tool_responses() {
    timeout(Duration::from_secs(5),async {
        let (server, mut messages) = fixture("buffered-disconnect").await;
        assert!(matches!(server.read_thread(read("pending")).await,Err(CodexError::Disconnected(_))));
        assert!(matches!(messages.recv().await.unwrap(),CodexMessage::Event(CodexEvent::ThreadClosed(e)) if e.thread_id=="0"));
        let CodexMessage::ServerRequest(ServerRequest::DynamicToolCall(tool)) = messages.recv().await.unwrap() else { panic!("tool skipped"); };
        assert!(matches!(messages.recv().await.unwrap(),CodexMessage::Event(CodexEvent::ThreadClosed(e)) if e.thread_id=="last"));
        assert!(matches!(messages.recv().await,Err(CodexError::Disconnected(_))));
        assert!(matches!(tool.respond(DynamicToolCallResponse::Error{error_message:"offline".into()}).await,Err(CodexError::Disconnected(_))));
        assert!(server.shutdown().await.unwrap().success());
    }).await.unwrap();
}

#[tokio::test]
async fn queue_saturation_and_malformed_known_events_release_pending_requests() {
    timeout(Duration::from_secs(5),async {
        for (case, reason) in [("full","queue is full"),("malformed-notification","invalid Codex notification")] {
            let (server,mut messages) = fixture(case).await;
            let outcome = server.read_thread(read("pending")).await;
            assert!(matches!(outcome, Err(CodexError::Disconnected(ref message)) if message.contains(reason)), "{outcome:?}");
            while messages.recv().await.is_ok() {}
            assert!(matches!(server.read_thread(read("after")).await, Err(CodexError::Disconnected(_))));
            server.shutdown().await.unwrap();
        }
    }).await.unwrap();
}

#[tokio::test]
async fn dropping_the_message_receiver_releases_a_silent_pending_rpc() {
    let (server, mut messages) = fixture("abandoned-receiver").await;
    let (pending, subsequent) = {
        let in_flight = server.read_thread(read("in-flight"));
        tokio::pin!(in_flight);
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = &mut in_flight => panic!("first RPC completed: {result:?}"),
                event = messages.recv() => assert!(matches!(
                    event.unwrap(),
                    CodexMessage::Event(CodexEvent::ThreadClosed(e)) if e.thread_id == "ready"
                )),
            }
        })
        .await
        .unwrap();
        drop(messages);
        tokio::join!(
            timeout(Duration::from_secs(1), &mut in_flight),
            timeout(
                Duration::from_secs(1),
                server.read_thread(read("subsequent"))
            ),
        )
    };
    server.shutdown().await.unwrap();
    assert!(
        matches!(pending, Ok(Err(CodexError::Disconnected(_))))
            && matches!(subsequent, Ok(Err(CodexError::Disconnected(_)))),
        "receiver drop should disconnect both RPCs, got pending {pending:?}, subsequent {subsequent:?}"
    );
}

#[tokio::test]
async fn invalid_tool_parameters_are_rejected_and_an_error_reply_keeps_the_request_id() {
    timeout(Duration::from_secs(5), async {
        let (server, mut messages) = fixture("invalid-tool").await;
        let (outcome, ()) = tokio::join!(server.read_thread(read("pending")), async {
            let CodexMessage::ServerRequest(ServerRequest::DynamicToolCall(tool)) =
                messages.recv().await.unwrap()
            else {
                panic!("expected valid tool");
            };
            assert_eq!(tool.id(), &RequestId::String("call".into()));
            tool.respond(DynamicToolCallResponse::Error {
                error_message: "Tool failed".into(),
            })
            .await
            .unwrap();
        });
        assert_eq!(outcome.unwrap().thread.id, "thread");
        assert!(server.shutdown().await.unwrap().success());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shutdown_closes_an_abandoned_request_and_kills_an_unresponsive_peer() {
    let (server, mut messages) = fixture("shutdown-pending").await;
    timeout(Duration::from_secs(5), async {
        let pending = server.read_thread(read("pending"));
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("pending RPC unexpectedly resolved: {result:?}"),
            event = messages.recv() => { event.unwrap(); }
        }
    })
    .await
    .unwrap();
    assert!(
        timeout(Duration::from_secs(7), server.shutdown())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(matches!(
        messages.recv().await,
        Err(CodexError::Disconnected(_))
    ));

    let (server, _messages) = fixture("shutdown-unresponsive").await;
    let status = timeout(Duration::from_secs(7), server.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(!status.success());
}

#[tokio::test]
async fn dropping_connection_closes_the_stream_and_reaps_the_process() {
    let dir = tempfile::tempdir().unwrap();
    let mut command = fake("drop");
    command.env("LOOMA_AGENT_TEST_DIR", dir.path());
    let (server, mut messages) = timeout(
        Duration::from_secs(5),
        CodexAppServer::spawn_command(command),
    )
    .await
    .unwrap()
    .unwrap();
    drop(server);
    let result = timeout(Duration::from_secs(7), messages.recv())
        .await
        .unwrap();
    assert!(matches!(result, Err(CodexError::Disconnected(_))));
    reaped(&dir).await;
}

#[tokio::test]
async fn typed_turn_controls_surface_rejection_uncertainty_and_disconnect() {
    timeout(Duration::from_secs(5), async {
        let (server, _messages) = fixture("thread-start-exit").await;
        assert!(matches!(
            server.start_thread(ThreadStartParams::default()).await,
            Err(CodexError::Disconnected(_))
        ));
        assert_eq!(server.shutdown().await.unwrap().code(), Some(7));

        let (server, _messages) = fixture("typed-faults").await;
        assert!(matches!(
            server.start_thread(ThreadStartParams::default()).await,
            Err(CodexError::Rpc(_))
        ));
        assert_eq!(
            server
                .start_thread(ThreadStartParams::default())
                .await
                .unwrap()
                .thread
                .id,
            "thread"
        );
        for expected in ["stale", "completed", "uncertain"] {
            let steering = server.steer_turn(TurnSteerParams {
                thread_id: "thread".into(),
                expected_turn_id: expected.into(),
                input: vec![UserInput::text("human input")],
            });
            if expected == "uncertain" {
                assert!(timeout(Duration::from_millis(250), steering).await.is_err());
            } else {
                assert!(
                    matches!(steering.await,Err(CodexError::Rpc(error)) if error.message==expected)
                );
            }
        }
        for id in ["completed", "active"] {
            let result = server
                .interrupt_turn(TurnInterruptParams {
                    thread_id: "thread".into(),
                    turn_id: id.into(),
                })
                .await;
            assert!(matches!(
                (id, result),
                ("completed", Err(CodexError::Rpc(_)))
                    | ("active", Err(CodexError::Disconnected(_)))
            ));
        }
        assert!(server.shutdown().await.unwrap().success());
    })
    .await
    .unwrap();
}
