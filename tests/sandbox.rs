use looma::sandbox::Sandbox;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
    task::JoinHandle,
    time::sleep,
};

struct Exchange {
    method: &'static str,
    path: &'static str,
    header: Option<&'static str>,
    request: Option<Value>,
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
        status: "200 OK",
        location: None,
        response: serde_json::to_vec(&value).unwrap(),
    }
}

async fn unix_mock(exchanges: Vec<Exchange>) -> (TempDir, Sandbox, JoinHandle<()>) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("sandboxd.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let worker = tokio::spawn(async move {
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
            if let Some(expected) = exchange.request {
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                while request.len() < header_end + length {
                    let mut chunk = [0; 1024];
                    let read = connection.read(&mut chunk).await.unwrap();
                    assert_ne!(read, 0);
                    request.extend_from_slice(&chunk[..read]);
                }
                let actual: Value =
                    serde_json::from_slice(&request[header_end..header_end + length]).unwrap();
                assert_eq!(actual, expected);
            }

            let location = exchange
                .location
                .map_or(String::new(), |s| format!("Location: {s}\r\n"));
            let head = format!(
                "HTTP/1.1 {}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{location}\r\n",
                exchange.status,
                exchange.response.len(),
            );
            connection.write_all(head.as_bytes()).await.unwrap();
            connection.write_all(&exchange.response).await.unwrap();
        }
    });
    (directory, Sandbox::new(&path).unwrap(), worker)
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
            .find_or_create("issue-a", "sbx/codex", "openai")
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
        "kits": [{"ref":"sbx/codex"}],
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
        let result = client
            .find_or_create("issue-a", "sbx/codex", "openai")
            .await;
        assert_eq!(result.is_ok(), valid);
        mock.await.unwrap();
    }
}

#[tokio::test]
async fn stable_process_tag_recovers_existing_process_and_cursor_output() {
    let list = "/v0/sandboxes/id-a/processes?limit=100&filter=tag%3Dattempt-a";
    let proc = json!({"id":"proc-a", "tag":"attempt-a", "status":"running"});
    let (_directory, client, mock) = unix_mock(vec![
        response("GET", list, json!({"processes": []})),
        Exchange {
            status: "201 Created",
            header: Some("idempotency-key: attempt-a"),
            request: Some(json!({
                "cmd":["codex","exec"], "working_dir":"/home/agent/workspace",
                "tag":"attempt-a", "label":"Looma Codex", "env":{"CODEX_HOME":"/home/agent/codex"}
            })),
            ..response("POST", "/v0/sandboxes/id-a/processes", proc.clone())
        },
        response("GET", list, json!({"processes": [proc]})),
        response("GET", "/v0/sandboxes/id-a/processes/proc-a/output?resume_from=0&max_bytes=262144", json!({
            "chunks":[{"data":"aGVsbG8K","stream":"stdout"},{"data":"aGludA==","stream":"stderr"}],
            "next_resume_from":"2", "exited":{"exit_code":0}
        })),
    ]).await;
    let command = ["codex".into(), "exec".into()];
    let env = BTreeMap::from([("CODEX_HOME".into(), "/home/agent/codex".into())]);
    for _ in 0..2 {
        let process = client
            .start_process(
                "id-a",
                "attempt-a",
                &command,
                Some("/home/agent/workspace"),
                &env,
            )
            .await
            .unwrap();
        assert_eq!(process.id, "proc-a");
    }
    let output = client.output("id-a", "proc-a", 0).await.unwrap();
    assert_eq!(output.stdout, b"hello\n");
    assert_eq!(output.stderr, b"hint");
    assert_eq!(output.next, 2);
    assert_eq!(output.exit_code, Some(0));
    mock.await.unwrap();
}

#[tokio::test]
async fn rejects_oversize_download_and_malformed_output() {
    let (_directory, client, mock) = unix_mock(vec![
        Exchange {
            response: vec![0; 10],
            ..response(
                "GET",
                "/v0/sandboxes/id-a/files/content?path=%2Fworkspace%2Fbundle",
                json!({}),
            )
        },
        response(
            "GET",
            "/v0/sandboxes/id-a/processes/proc-a/output?resume_from=0&max_bytes=262144",
            json!({
                "chunks":[{"data":"*","stream":"stdout"}], "next_resume_from":"1"
            }),
        ),
    ])
    .await;
    assert!(
        client
            .download("id-a", "/workspace/bundle", 9)
            .await
            .is_err()
    );
    assert!(client.output("id-a", "proc-a", 0).await.is_err());
    mock.await.unwrap();
}

#[tokio::test]
async fn cleanup_checks_the_saved_worker_identity_before_deleting() {
    use looma::{
        config::{Config, hash},
        domain::Work,
        workspace::Git,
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
    let cfg = Config::parse(include_str!("../looma.example.toml")).unwrap();
    let git = Git::for_sandbox(
        dir.path().into(),
        "Looma".into(),
        "looma@example.org".into(),
        Duration::from_secs(5),
        sandbox,
        String::new(),
        String::new(),
    );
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
        let process = client
            .start_process(
                &id,
                "cancel-test",
                &command(["sh", "-c", "printf ready; exec sleep 180"]),
                Some("/home/agent/workspace"),
                &BTreeMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            client
                .find_process(&id, "cancel-test")
                .await
                .unwrap()
                .unwrap()
                .id,
            process.id
        );
        let mut cursor = 0;
        let mut stdout = Vec::new();
        for _ in 0..30 {
            let output = client.output(&id, &process.id, cursor).await.unwrap();
            cursor = output.next;
            stdout.extend(output.stdout);
            if stdout == b"ready" {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(stdout, b"ready");
        client.cancel(&id, &process.id).await.unwrap();
        assert_eq!(
            client
                .process(&id, &process.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "exited"
        );

        client.stop(&id).await.unwrap();
        assert_eq!(
            client.inspect(&id).await.unwrap().unwrap().status,
            "stopped"
        );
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
}

#[tokio::test]
#[ignore = "requires local Docker Sandboxes, a configured OpenAI credential and live model calls"]
async fn real_codex_session_resumes_after_stop() {
    use looma::{
        agents::Codex,
        domain::{Agent, Request, Role, Runner},
    };

    let client = Sandbox::new(&live_socket()).unwrap();
    let credential = std::env::var("LOOMA_SANDBOX_TEST_OPENAI_ID")
        .expect("set LOOMA_SANDBOX_TEST_OPENAI_ID to the daemon's stored OpenAI secret ID");
    client.check().await.unwrap();
    client.check_credential(&credential).await.unwrap();
    let name = format!("looma-codex-test-{}", uuid::Uuid::new_v4());
    let id = client
        .find_or_create(&name, "docker.io/sbx/codex:0.155.1", &credential)
        .await
        .unwrap();

    let test_client = client.clone();
    let test_id = id.clone();
    let result = tokio::spawn(async move {
        let client = test_client;
        let id = test_id;
        let workspace = "/home/agent/workspace";
        client.start(&id).await.unwrap();
        let init = client
            .exec(&id, &command(["git", "init", "-q", workspace]), None)
            .await
            .unwrap();
        assert_eq!(init.exit_code, 0);

        let marker = format!("looma-{}", uuid::Uuid::new_v4());
        let runner = Codex::new(client.clone());
        let request = |role, round, prompt, resume| Request {
            attempt_id: uuid::Uuid::new_v4().to_string(),
            agent: Agent::default(),
            role,
            workspace: workspace.into(),
            sandbox_id: id.clone(),
            review_round: round,
            session_updates: tokio::sync::watch::channel(None).0,
            prompt,
            resume,
            timeout: Duration::from_secs(180),
            idle: Duration::from_secs(90),
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let first = runner
            .execute(request(
                Role::Developer,
                0,
                format!(
                    "This is a session continuity smoke test. Work solely from this prompt, without calling tools. Remember the marker {marker} for the next turn. Return status candidate and put the marker verbatim as the summary. For tests use 'no tools needed'. Other fields should be empty arrays."
                ),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&first.output).unwrap()["summary"], marker);
        let session = first.session.expect("developer session ID");
        client.stop(&id).await.unwrap();
        client.start(&id).await.unwrap();

        let resumed = runner
            .execute(request(
                Role::Developer,
                0,
                "Return status candidate. Put the marker from the previous turn verbatim as the summary. Do not read files or call tools. For tests use 'no tools needed'. Other fields should be empty arrays.".into(),
                Some(session.clone()),
            ))
            .await
            .unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&resumed.output).unwrap()["summary"], marker);
        assert_eq!(resumed.session.as_deref(), Some(session.as_str()));

        let review = runner
            .execute(request(
                Role::Reviewer,
                1,
                format!(
                    "This smoke test has no code review work. Use schema_version 1, an approved verdict, head_sha {}, base_sha {}, no limitations and no findings. Without using tools, give the prior-turn marker as your summary only if a prior turn gave you a marker. Otherwise give the summary 'fresh reviewer'.",
                    "a".repeat(40), "b".repeat(40)
                ),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&review.output).unwrap()["summary"], "fresh reviewer");
    })
    .await;
    let cleanup = client.delete(&id).await;
    result.unwrap();
    cleanup.unwrap();
}
