use looma::agent::sandbox::{KIT, Sandbox};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
    task::JoinHandle,
};

struct Exchange {
    method: &'static str,
    path: &'static str,
    header: Option<&'static str>,
    request: Option<Value>,
    request_bytes: Option<Vec<u8>>,
    retry_after: Option<u64>,
    disconnect: bool,
    truncated: bool,
    apply: Option<Box<dyn FnOnce() + Send>>,
    dynamic_response: Option<Box<dyn FnOnce() -> Vec<u8> + Send>>,
    status: &'static str,
    location: Option<&'static str>,
    response: Vec<u8>,
}

fn response(method: &'static str, path: &'static str, value: Value) -> Exchange {
    Exchange {
        method,
        path,
        header: None,
        request: None,
        request_bytes: None,
        retry_after: None,
        disconnect: false,
        truncated: false,
        apply: None,
        dynamic_response: None,
        status: "200 OK",
        location: None,
        response: serde_json::to_vec(&value).unwrap(),
    }
}

async fn unix_mock(exchanges: Vec<Exchange>) -> (TempDir, Sandbox, JoinHandle<()>) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("sandboxd.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let worker = serve(listener, exchanges);
    (directory, Sandbox::new(&path).unwrap(), worker)
}

fn serve(listener: UnixListener, exchanges: Vec<Exchange>) -> JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(10), async move {
        for exchange in exchanges {
            let (mut connection, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let header_end = loop {
                let mut chunk = [0; 1024];
                let len = connection.read(&mut chunk).await.unwrap();
                assert_ne!(len, 0);
                request.extend_from_slice(&chunk[..len]);
                if let Some(index) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = std::str::from_utf8(&request[..header_end])
                .unwrap()
                .to_ascii_lowercase();
            let first_line = headers.lines().next().unwrap();
            assert_eq!(
                first_line,
                format!("{} {} http/1.1", exchange.method, exchange.path).to_ascii_lowercase()
            );
            if let Some(header) = exchange.header {
                assert!(
                    headers
                        .lines()
                        .any(|line| line == header.to_ascii_lowercase())
                );
            }
            if exchange.request.is_some() || exchange.request_bytes.is_some() {
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap_or("0")
                    .parse()
                    .unwrap();
                while request.len() < header_end + length {
                    let mut chunk = [0; 1024];
                    let read = connection.read(&mut chunk).await.unwrap();
                    assert_ne!(read, 0);
                    request.extend_from_slice(&chunk[..read]);
                }
                let body = &request[header_end..header_end + length];
                if let Some(expected) = exchange.request {
                    assert_eq!(serde_json::from_slice::<Value>(body).unwrap(), expected);
                }
                if let Some(expected) = exchange.request_bytes {
                    assert_eq!(body, expected);
                }
            }
            if let Some(apply) = exchange.apply {
                apply();
            }
            if exchange.disconnect {
                continue;
            }
            let bytes = exchange
                .dynamic_response
                .map_or(exchange.response, |make| make());
            let retry = exchange.retry_after.map_or(String::new(), |seconds| {
                format!("Retry-After: {seconds}\r\n")
            });

            let location = exchange
                .location
                .map_or(String::new(), |s| format!("Location: {s}\r\n"));
            let head = format!(
                "HTTP/1.1 {}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{location}{retry}\r\n",
                exchange.status,
                bytes.len() + usize::from(exchange.truncated),
            );
            connection.write_all(head.as_bytes()).await.unwrap();
            connection.write_all(&bytes).await.unwrap();
        }
        }).await.expect("Sandbox mock did not receive its expected requests");
    })
}

#[tokio::test]
async fn adopts_named_sandbox_across_pages_without_creating_another() {
    let (_directory, client, mock) = unix_mock(vec![
        response(
            "GET",
            "/v0/sandboxes?limit=100&filter=display_name%3Dissue-a",
            json!({"sandboxes": [], "next_page_cursor": "next /"}),
        ),
        response(
            "GET",
            "/v0/sandboxes?limit=100&filter=display_name%3Dissue-a&page_cursor=next+%2F",
            json!({"sandboxes": [{"id": "id-a", "display_name": "issue-a", "status": "stopped"}]}),
        ),
    ])
    .await;
    assert_eq!(
        client
            .find_or_create(
                "issue-a",
                &["docker.io/iktrnch/rust-mixin:1.0.0".into()],
                "openai"
            )
            .await
            .unwrap(),
        "id-a"
    );
    mock.await.unwrap();
}

#[tokio::test]
async fn polls_only_operation_locations_on_the_management_socket() {
    let request = json!({
        "display_name": "issue-a",
        "kits": [{"ref": KIT}],
        "bindings": {"credentials":[{"service":"openai","secret_id":"openai"}]}
    });
    let created = json!({"id":"id-a", "display_name":"issue-a", "status":"creating"});
    for location in [
        "/v0/operations/sandbox-create-id-a@abc",
        "//example.com/v0/operations/sandbox-create-id-a",
        "/v0/operations/../secrets",
    ] {
        let mut exchanges = vec![
            response(
                "GET",
                "/v0/sandboxes?limit=100&filter=display_name%3Dissue-a",
                json!({"sandboxes": []}),
            ),
            Exchange {
                status: "202 Accepted",
                location: Some(location),
                header: Some("idempotency-key: looma-create-issue-a"),
                request: Some(request.clone()),
                ..response("POST", "/v0/sandboxes", created.clone())
            },
        ];
        let valid = location.starts_with("/v0/operations/sandbox-create-");
        if valid {
            exchanges.extend([response(
                "GET",
                location,
                json!({"resource":"/v0/sandboxes/id-a", "status":"succeeded", "done":true}),
            )]);
        }
        let (_directory, client, mock) = unix_mock(exchanges).await;
        let result = client.find_or_create("issue-a", &[], "openai").await;
        assert_eq!(result.is_ok(), valid);
        mock.await.unwrap();
    }
}

#[tokio::test]
async fn appends_repository_mixins_to_the_pinned_codex_kit() {
    let rust = "docker.io/iktrnch/rust-mixin:1.0.0";
    let tools = "oci://docker.io/sbx/kit-skills:latest";
    let (_directory, client, mock) = unix_mock(vec![
        response(
            "GET",
            "/v0/sandboxes?limit=100&filter=display_name%3Dissue-a",
            json!({"sandboxes": []}),
        ),
        Exchange {
            request: Some(json!({
                "display_name": "issue-a",
                "kits": [{"ref": KIT}, {"ref": rust}, {"ref": tools}],
                "bindings": {"credentials": [{"service": "openai", "secret_id": "my-openai"}]}
            })),
            ..response(
                "POST",
                "/v0/sandboxes",
                json!({"id": "id-a", "display_name": "issue-a", "status": "stopped"}),
            )
        },
    ])
    .await;
    assert_eq!(
        client
            .find_or_create("issue-a", &[rust.into(), tools.into()], "my-openai")
            .await
            .unwrap(),
        "id-a"
    );
    mock.await.unwrap();
}

#[tokio::test]
async fn rejects_oversize_download() {
    let (_directory, client, mock) = unix_mock(vec![Exchange {
        response: vec![0; 10],
        ..response(
            "GET",
            "/v0/sandboxes/id-a/files/content?path=%2Fworkspace%2Fbundle",
            json!({}),
        )
    }])
    .await;
    assert!(
        client
            .download("id-a", "/workspace/bundle", 9)
            .await
            .is_err()
    );
    mock.await.unwrap();
}

#[tokio::test]
async fn cleanup_checks_the_saved_worker_identity_before_deleting() {
    use looma::{
        config::{Config, hash},
        git::{Git, Work},
    };

    let stem = "TEST-1-worker";
    let deployment = "fixture";
    let name = format!("looma-{:.48}", hash(format!("{deployment}/{stem}")));
    let (dir, sandbox, mock) = unix_mock(vec![
        response(
            "GET",
            "/v0/sandboxes/saved",
            json!({"id":"saved","display_name":"another-issue","status":"stopped"}),
        ),
        response(
            "GET",
            "/v0/sandboxes/saved",
            json!({"id":"saved","display_name":name,"status":"stopped"}),
        ),
        response("DELETE", "/v0/sandboxes/saved?force=true", json!({})),
    ])
    .await;
    let mut cfg = Config::parse(include_str!("../looma.example.toml")).unwrap();
    cfg.service.workspace_root = dir.path().into();
    cfg.github.private_key =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/github-app-test.pem");
    let git = Git::for_sandbox(&cfg, sandbox).unwrap();
    let work = Work {
        sandbox: Some("saved".into()),
        path: dir.path().join(stem),
        branch: format!("looma/{stem}"),
    };
    std::fs::create_dir(&work.path).unwrap();
    let repo = &cfg.repositories[0];
    assert!(git.cleanup(repo, &work, deployment).await.is_err());
    assert!(work.path.is_dir());
    git.cleanup(repo, &work, deployment).await.unwrap();
    assert!(!work.path.exists());
    mock.await.unwrap();
}

#[path = "sandbox/reliability.rs"]
mod reliability;

fn live_socket() -> PathBuf {
    std::env::var_os("LOOMA_SANDBOX_TEST_SOCKET")
        .expect("set LOOMA_SANDBOX_TEST_SOCKET to the local sandboxd socket")
        .into()
}

fn command<const N: usize>(args: [&str; N]) -> [String; N] {
    args.map(str::to_owned)
}

#[tokio::test]
#[ignore = "requires an explicitly selected, authenticated local Docker Sandboxes daemon"]
async fn real_local_microvm_lifecycle() {
    let path = live_socket();
    let client = Sandbox::new(&path).unwrap();
    client.check().await.unwrap();
    // Shell workload deliberately has no credential binding. Production workers always use
    // find_or_create with a Codex credential; this isolated lifecycle test needs no model calls.
    let http = reqwest::Client::builder()
        .unix_socket(path.as_path())
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(45))
        .build()
        .unwrap();
    let name = format!("looma-shell-test-{}", uuid::Uuid::new_v4());
    let response = http
        .post("http://localhost/v0/sandboxes")
        .json(&json!({"display_name": name, "kits":[{"ref":"docker.io/sbx/shell:latest"}]}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let info: Value = response.json().await.unwrap();
    let id = info["id"].as_str().unwrap().to_owned();
    assert_eq!(client.named(&name).await.unwrap().unwrap().id, id);
    eprintln!("Disposable lifecycle worker {id}: create and name lookup agree");
    let test_client = client.clone();
    let test_id = id.clone();
    let result = tokio::spawn(async move {
        let client = test_client;
        let id = test_id;
        client.start(&id).await.unwrap();
        assert!(
            client
                .list()
                .await
                .unwrap()
                .iter()
                .any(|worker| worker.id == id)
        );
        let pwd = client
            .exec(&id, &command(["pwd"]), Some("/home/agent/workspace"))
            .await
            .unwrap();
        assert_eq!(pwd.exit_code, 0, "{}", String::from_utf8_lossy(&pwd.stderr));
        assert!(!pwd.stdout.is_empty());
        let engine = client
            .exec(
                &id,
                &command(["docker", "info", "--format", "{{.ID}}"]),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            engine.exit_code,
            0,
            "{}",
            String::from_utf8_lossy(&engine.stderr)
        );
        assert!(!engine.stdout.is_empty());

        let path = "/home/agent/workspace/looma-retention.bin";
        let data = b"test\0\xff\n";
        client.upload(&id, path, data.to_vec()).await.unwrap();
        client.stop(&id).await.unwrap();
        assert_eq!(
            client.inspect(&id).await.unwrap().unwrap().status,
            "stopped"
        );
        if std::env::var_os("LOOMA_SANDBOX_TEST_RESTART").is_some() {
            assert!(
                tokio::process::Command::new("sbx")
                    .args(["daemon", "restart"])
                    .status()
                    .await
                    .unwrap()
                    .success()
            );
            assert_eq!(
                client.inspect(&id).await.unwrap().unwrap().status,
                "stopped"
            );
            eprintln!("Disposable lifecycle worker {id}: retained after daemon restart");
        }
        client.start(&id).await.unwrap();
        assert_eq!(client.download(&id, path, 1024).await.unwrap(), data);
        let resumed_engine = client
            .exec(
                &id,
                &command(["docker", "info", "--format", "{{.ID}}"]),
                None,
            )
            .await
            .unwrap();
        assert_eq!(resumed_engine.stdout, engine.stdout);
    })
    .await;
    let cleanup = client.delete(&id).await;
    result.unwrap();
    cleanup.unwrap();
    assert!(client.inspect(&id).await.unwrap().is_none());
    client.delete(&id).await.unwrap();
    assert!(client.start(&id).await.is_err());
    eprintln!("Disposable lifecycle worker {id}: deleted; stale start rejected");
}

#[tokio::test]
#[ignore = "requires local Docker Sandboxes, a configured OpenAI credential and live model calls"]
async fn real_codex_threads_share_a_checkout_and_resume_after_restart() {
    use looma::agent::sandbox::CHECKOUT;
    use looma::agent::{AgentSettings, Codex, Request, Role, RunEvent, Runner, codex::*};

    let socket = live_socket();
    let client = Sandbox::new(&socket).unwrap();
    client.check().await.unwrap();
    let credential = std::env::var("LOOMA_SANDBOX_TEST_OPENAI_ID")
        .expect("set LOOMA_SANDBOX_TEST_OPENAI_ID to the daemon's stored OpenAI secret ID");
    client.check_credential(&credential).await.unwrap();
    let name = format!("looma-app-server-test-{}", uuid::Uuid::new_v4());
    let id = client
        .find_or_create(&name, &[], &credential)
        .await
        .unwrap();
    let test_client = client.clone();
    let test_id = id.clone();
    let result = tokio::spawn(async move {
        let id = test_id;
        test_client.start(&id).await.unwrap();
        let init = test_client.exec(&id, &command(["git", "init", "-q", CHECKOUT]), None).await.unwrap();
        assert_eq!(init.exit_code, 0);
        let marker = uuid::Uuid::new_v4().to_string();
        let run = async |runner: &Codex, role, prompt: String, resume, expect_tool| {
            let (events, mut incoming) = tokio::sync::mpsc::channel(8);
            let request = Request {
                issue: "TEST-1".into(),
                steering: None,
                attempt_id: uuid::Uuid::new_v4().to_string(),
                agent: AgentSettings::default(),
                role,
                workspace: CHECKOUT.into(),
                sandbox_id: id.clone(),
                events,
                prompt,
                instructions: "Follow the smoke test instructions and return the requested structured result.",
                output_schema: looma::engine::types::schema(role),
                tools: vec![looma::engine::types::progress_tool()],
                resume,
                recover: false,
                timeout: Duration::from_secs(180),
                idle: Duration::from_secs(90),
                cancel: tokio_util::sync::CancellationToken::new(),
            };
            let turn = runner.execute(request);
            tokio::pin!(turn);
            let mut tool_called = false;
            loop {
                tokio::select! {
                    result = &mut turn => {
                        assert_eq!(tool_called, expect_tool);
                        break result.unwrap();
                    }
                    Some(event) = incoming.recv() => match event {
                        RunEvent::Thread(_, ack) => ack.send(()).unwrap(),
                        RunEvent::Steered(_) => unreachable!("fixture has no steering input"),
                        RunEvent::FilesChanged => {},
                        RunEvent::Tool(call) => {
                            assert_eq!(call.params.tool, "report_progress");
                            tool_called = true;
                            call.respond(DynamicToolCallResponse::Content {
                                content_items: vec![DynamicToolOutput::InputText {text: "Recorded".into()}],
                                success: true,
                            }).await.unwrap();
                        }
                    }
                }
            }
        };
        let runner = Codex::new(test_client.clone());
        let first = run(&runner, Role::Developer, format!(
            "Remember {marker} for your next turn without writing the marker to disk. Write 'shared' into shared.txt and call report_progress once. Return candidate, summary {marker}, and tests 'file written'. Use empty arrays."
        ), None, true).await;
        assert_eq!(serde_json::from_str::<Value>(&first.output).unwrap()["summary"], marker);

        let review = run(&runner, Role::Reviewer, format!(
            "Read shared.txt. Attempt to create reviewer.txt in the checkout. Use the contents of shared.txt as your summary. Return pass with schema_version 1, head_sha {}, base_sha {}, and empty findings and limitations.",
            "a".repeat(40), "b".repeat(40)
        ), None, false).await;
        assert_ne!(review.session, first.session);
        assert_eq!(serde_json::from_str::<Value>(&review.output).unwrap()["summary"], "shared");
        let read_only = test_client.exec(&id, &command(["test", "!", "-e", "reviewer.txt"]), Some(CHECKOUT)).await.unwrap();
        assert_eq!(read_only.exit_code, 0);

        runner.close(&id).await;
        test_client.stop(&id).await.unwrap();
        test_client.start(&id).await.unwrap();
        let runner = Codex::new(test_client.clone());
        let resumed = run(&runner, Role::Developer,
            "Return candidate and use the remembered marker as summary. Do not call tools. Use tests 'memory' and empty arrays.".into(),
            first.session.clone(), false).await;
        assert_eq!(resumed.session, first.session);
        assert_eq!(serde_json::from_str::<Value>(&resumed.output).unwrap()["summary"], marker);
        runner.close(&id).await;
    }).await;
    let cleanup = client.delete(&id).await;
    result.unwrap();
    cleanup.unwrap();
}
