use super::*;
use crate::domain::Agent;
use crate::domain::Role;
use serde_json::json;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const SESSION: &str = "39b55810-59d0-4757-b437-bf84f492f6ad";
const OTHER: &str = "fe32be45-f6a7-4ce4-aef1-4a23ffccb286";

fn request(role: Role, resume: Option<&str>) -> (Request, watch::Receiver<Option<String>>) {
    let (session_updates, seen) = watch::channel(None);
    let request = Request {
        attempt_id: Uuid::new_v4().to_string(),
        agent: Agent {
            model: Some("gpt-test".into()),
        },
        role,
        workspace: "/home/agent/workspace".into(),
        prompt: "$(echo untrusted)".into(),
        resume: resume.map(str::to_owned),
        sandbox_id: "fixture".into(),
        review_round: 1,
        session_updates,
        timeout: Duration::from_secs(5),
        idle: Duration::from_secs(2),
        cancel: CancellationToken::new(),
    };
    (request, seen)
}

fn thread(id: &str) -> String {
    format!("{}\n", json!({"type":"thread.started", "thread_id":id}))
}

fn turn(result: &str) -> String {
    format!(
        "{}\n{}\n{}\n",
        json!({"type":"turn.started"}),
        json!({"type":"item.completed", "item":{"type":"agent_message","text":result}}),
        json!({"type":"turn.completed", "usage":{"input_tokens":8,"output_tokens":10}}),
    )
}

#[test]
fn each_role_sets_permissions_and_only_explicit_sessions_are_resumed() {
    for (role, resume) in [
        (Role::Developer, Some(SESSION)),
        (Role::Reviewer, None),
        (Role::Reviewer, Some(OTHER)),
    ] {
        let (r, _) = request(role, resume);
        let args = codex::launch(&r, "/tmp/input", "/tmp/schema");
        let home = if role == Role::Developer {
            "developer"
        } else {
            "review-1"
        };
        assert!(args.windows(2).any(|w| w == ["/tmp/input", home]));
        assert_eq!(
            args.iter().any(|arg| arg == "--yolo"),
            role == Role::Developer
        );
        assert_eq!(
            args.windows(2).any(|w| w == ["--sandbox", "read-only"]),
            role == Role::Reviewer
        );
        assert!(!args.iter().any(|arg| arg == "--ignore-user-config"));
        assert!(!args.iter().any(|arg| arg == "--trust" || arg == "--last"));
        assert!(args.iter().all(|arg| !arg.contains(&r.prompt)));
        assert_eq!(args.iter().any(|arg| arg == "resume"), resume.is_some());
        if let Some(id) = resume {
            assert!(args.ends_with(&["resume".to_owned(), id.to_owned()]));
        }
    }
}

#[test]
fn streamed_session_is_available_before_terminal_output() {
    let (request, seen) = request(Role::Developer, None);
    let mut stream = stream::Stream::default();
    for chunk in thread(SESSION).as_bytes().chunks(3) {
        stream.feed(&request, chunk).unwrap();
    }
    assert_eq!(seen.borrow().as_deref(), Some(SESSION));
    for chunk in turn(r#"{"status":"needs_input"}"#).as_bytes().chunks(7) {
        stream.feed(&request, chunk).unwrap();
    }
    let run = stream.finish(&request, 0, b"").unwrap();
    assert_eq!(run.session.as_deref(), Some(SESSION));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&run.output).unwrap()["status"],
        "needs_input"
    );
}

#[test]
fn replay_requires_the_exact_session_when_resuming() {
    let (request, seen) = request(Role::Reviewer, Some(SESSION));
    let mut stream = stream::Stream::default();
    assert!(matches!(
        stream.feed(&request, thread(OTHER).as_bytes()),
        Err(Fault::Resume)
    ));
    assert!(seen.borrow().is_none());
    let mut stream = stream::Stream::default();
    stream.feed(&request, thread(SESSION).as_bytes()).unwrap();
    stream
        .feed(&request, turn(r#"{"verdict":"needs_input"}"#).as_bytes())
        .unwrap();
    assert_eq!(
        stream.finish(&request, 0, b"").unwrap().session.as_deref(),
        Some(SESSION)
    );
}

#[test]
fn failed_or_ambiguous_stream_cannot_produce_a_candidate() {
    let (request, _) = request(Role::Developer, None);
    for payload in [
        turn(r#"{"status":"failed","status":"candidate"}"#),
        "{\"type\":\"turn.started\"}\n".to_owned(),
    ] {
        let mut stream = stream::Stream::default();
        stream.feed(&request, thread(SESSION).as_bytes()).unwrap();
        stream.feed(&request, payload.as_bytes()).unwrap();
        assert!(
            stream
                .finish(&request, 0, b"")
                .and_then(|run| output::development(&run.output))
                .is_err()
        );
    }
    let mut stream = stream::Stream::default();
    stream.feed(&request, thread(SESSION).as_bytes()).unwrap();
    stream
        .feed(&request, turn(r#"{"status":"candidate"}"#).as_bytes())
        .unwrap();
    assert!(matches!(
        stream.finish(&request, 1, b"server responded status 429"),
        Err(Fault::RateLimited(_))
    ));
}

#[test]
fn output_contract_checks_both_types_of_clarification() {
    let mut developer = json!({
        "status": "needs_input",
        "summary": "Implementation paused.",
        "tests": "",
        "limitations": [],
        "human_questions": [],
        "addressed": [],
        "disputed": [],
    });
    assert!(output::development(&developer.clone().to_string()).is_err());
    developer["human_questions"] = json!(["Where do archived exports go?"]);
    assert!(output::development(&developer.to_string()).is_ok());

    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let mut review = json!({
        "schema_version": 1,
        "head_sha": head,
        "base_sha": base,
        "verdict": "needs_input",
        "summary": "Which retention policy is intended?",
        "findings": [],
        "limitations": [],
    });
    assert_eq!(
        output::review(&review.clone().to_string(), &head, &base)
            .unwrap()
            .verdict,
        output::Verdict::NeedsInput
    );
    review["summary"] = json!(" ");
    assert!(output::review(&review.to_string(), &head, &base).is_err());
}

async fn serve(listener: tokio::net::UnixListener, steps: Vec<(&str, &str, serde_json::Value)>) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    for (method, path, response) in steps {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let request: Vec<_> = line.split_whitespace().collect();
        assert_eq!(request[0], method);
        assert_eq!(request[1].split('?').next().unwrap(), path);
        let mut body_len = 0;
        loop {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            if line.trim().is_empty() {
                break;
            }
            if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                body_len = len.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; body_len];
        reader.read_exact(&mut body).await.unwrap();
        if path.ends_with("/signal") {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                json!({"signal":"term"})
            );
        }
        let data = response.to_string();
        reader
            .get_mut()
            .write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
                data.len(),
            ).as_bytes())
            .await
            .unwrap();
    }
}

fn chunk(stream: &str, data: &str) -> serde_json::Value {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    json!({"stream":stream, "data":STANDARD.encode(data)})
}

#[tokio::test]
async fn reattaches_and_drains_output_after_the_process_exits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sbx.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let codex = Codex::new(Sandbox::new(&path).unwrap());
    let (r, _) = request(Role::Developer, None);
    let proc = json!({"id":"p","tag":r.attempt_id,"status":"exited","exit_code":0});
    let daemon = tokio::spawn(async move {
        serve(listener, vec![
            ("GET", "/v0/sandboxes/fixture/processes", json!({"processes":[proc]})),
            ("GET", "/v0/sandboxes/fixture/processes/p/output", json!({
                "chunks":[chunk("stdout", &thread(SESSION))], "next_resume_from":"1", "exited":{"exit_code":0}
            })),
            ("GET", "/v0/sandboxes/fixture/processes/p/output", json!({
                "chunks":[chunk("stdout", &turn(r#"{"status":"candidate"}"#))], "next_resume_from":"2", "exited":{"exit_code":0}
            })),
            ("GET", "/v0/sandboxes/fixture/processes/p/output", json!({
                "chunks":[], "next_resume_from":"2", "exited":{"exit_code":0}
            })),
        ]).await;
    });
    let run = codex.execute(r).await.unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&run.output).unwrap()["status"],
        "candidate"
    );
    assert_eq!(run.session.as_deref(), Some(SESSION));
    daemon.await.unwrap();
}

#[tokio::test]
async fn idle_deadline_cancels_remote_process_and_preserves_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sbx.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let codex = Codex::new(Sandbox::new(&path).unwrap());
    let (mut r, seen) = request(Role::Developer, None);
    r.idle = Duration::from_millis(100);
    let proc = json!({"id":"p","tag":r.attempt_id,"status":"running"});
    let daemon = tokio::spawn(async move {
        serve(
            listener,
            vec![
                (
                    "GET",
                    "/v0/sandboxes/fixture/processes",
                    json!({"processes":[proc]}),
                ),
                (
                    "GET",
                    "/v0/sandboxes/fixture/processes/p/output",
                    json!({
                        "chunks":[chunk("stdout", &thread(SESSION))], "next_resume_from":"1"
                    }),
                ),
                (
                    "GET",
                    "/v0/sandboxes/fixture/processes/p/output",
                    json!({
                        "chunks":[], "next_resume_from":"1"
                    }),
                ),
                ("GET", "/v0/sandboxes/fixture/processes/p", proc.clone()),
                (
                    "POST",
                    "/v0/sandboxes/fixture/processes/p/signal",
                    json!({}),
                ),
                (
                    "GET",
                    "/v0/sandboxes/fixture/processes/p",
                    json!({"id":"p","status":"exited","exit_code":143}),
                ),
            ],
        )
        .await;
    });
    assert!(matches!(codex.execute(r).await, Err(Fault::TurnRetry(..))));
    assert_eq!(seen.borrow().as_deref(), Some(SESSION));
    daemon.await.unwrap();
}
