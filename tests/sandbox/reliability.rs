use super::*;
use looma::engine::types::Fault;
use std::sync::{Arc, Mutex};
use tokio::time::timeout;

const INVENTORY: &str = "/v0/sandboxes?limit=100";
const NAMED: &str = "/v0/sandboxes?limit=100&filter=display_name%3Dissue-a";
const INSPECT: &str = "/v0/sandboxes/id-a";
const DELETE: &str = "/v0/sandboxes/id-a?force=true";
const FILES: &str = "/v0/sandboxes/id-a/files/content?path=%2Fworkspace%2Fbundle";
const OP: &str = "/v0/operations/operation-a";
const FEATURES: &str = "/v0/features";

fn sandbox(status: &str) -> Value {
    json!({"id":"id-a","display_name":"issue-a","status":status})
}

fn status(method: &'static str, path: &'static str, code: &'static str) -> Exchange {
    Exchange {
        status: code,
        ..response(method, path, json!({}))
    }
}

fn asynchronous(
    method: &'static str,
    path: &'static str,
    location: Option<&'static str>,
) -> Exchange {
    Exchange {
        status: "202 Accepted",
        location,
        ..response(method, path, json!({}))
    }
}

#[tokio::test]
async fn daemon_feature_and_credential_validation_recover_on_the_same_client() {
    let features = json!({"actions":{"sandbox.create":{"served":true},"file.get_content":{"served":true},
        "file.replace_content":{"served":true}}});
    let mut missing = features.clone();
    missing["actions"]["file.replace_content"]["served"] = json!(false);
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("sandboxd.sock");
    let client = Sandbox::new(&socket).unwrap();
    assert!(matches!(client.check().await, Err(Fault::Retry(..))));
    let credential = "/v0/secrets/openai";
    let valid = json!({"id":"openai","service_type":"openai","sandbox_id":null,"type":"token"});
    let mut exchanges = vec![
        response("GET", FEATURES, missing),
        response("GET", FEATURES, features),
        status("GET", credential, "404 Not Found"),
    ];
    for (field, value) in [
        ("id", json!("different")),
        ("service_type", json!("other")),
        ("sandbox_id", json!("id-a")),
        ("type", json!("unsupported")),
        ("type", json!("oauth_refresh")),
    ] {
        let mut metadata = valid.clone();
        metadata[field] = value;
        exchanges.push(response("GET", credential, metadata));
    }
    exchanges.push(response("GET", credential, valid));
    let mock = serve(UnixListener::bind(socket).unwrap(), exchanges);
    assert!(matches!(client.check().await, Err(Fault::Block(_))));
    client.check().await.unwrap();
    for _ in 0..5 {
        assert!(matches!(
            client.check_credential("openai").await,
            Err(Fault::Block(_))
        ));
    }
    client.check_credential("openai").await.unwrap();
    client.check_credential("openai").await.unwrap();
    mock.await.unwrap();
}

#[tokio::test]
async fn inventory_restarts_pagination_after_failure_and_rejects_repeated_cursor() {
    const PAGE_TWO: &str = "/v0/sandboxes?limit=100&page_cursor=next";
    let first = json!({"items":[sandbox("running")],"next_page_cursor":"next"});
    let second = json!({"items":[{"id":"id-b","display_name":"issue-b","status":"stopped"}]});
    let (_dir, client, mock) = unix_mock(vec![
        response("GET", INVENTORY, json!({"items":[]})),
        response("GET", INVENTORY, first.clone()),
        status("GET", PAGE_TWO, "503 Service Unavailable"),
        response("GET", INVENTORY, first.clone()),
        response("GET", PAGE_TWO, second),
        response("GET", INVENTORY, first.clone()),
        response("GET", PAGE_TWO, first),
    ])
    .await;
    assert!(client.list().await.unwrap().is_empty());
    assert!(matches!(client.list().await, Err(Fault::Retry(..))));
    assert_eq!(
        client
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect::<Vec<_>>(),
        ["id-a", "id-b"]
    );
    assert!(matches!(client.list().await,Err(Fault::Block(reason)) if reason.contains("cursor")));
    mock.await.unwrap();
}

#[tokio::test]
async fn inspect_and_named_distinguish_absence_from_a_mismatched_identity() {
    let mut wrong_id = sandbox("running");
    wrong_id["id"] = json!("id-b");
    let mut wrong_name = sandbox("running");
    wrong_name["display_name"] = json!("other");
    let (_dir, client, mock) = unix_mock(vec![
        response("GET", INSPECT, sandbox("running")),
        status("GET", INSPECT, "404 Not Found"),
        response("GET", INSPECT, wrong_id),
        response("GET", NAMED, json!({"items":[]})),
        response("GET", NAMED, json!({"items":[sandbox("running")]})),
        response(
            "GET",
            NAMED,
            json!({"items":[sandbox("running"),wrong_name.clone()]}),
        ),
        response("GET", NAMED, json!({"items":[wrong_name]})),
    ])
    .await;
    assert_eq!(
        client.inspect("id-a").await.unwrap().unwrap().status,
        "running"
    );
    assert!(client.inspect("id-a").await.unwrap().is_none());
    assert!(matches!(client.inspect("id-a").await, Err(Fault::Block(_))));
    assert!(client.named("issue-a").await.unwrap().is_none());
    assert_eq!(client.named("issue-a").await.unwrap().unwrap().id, "id-a");
    for _ in 0..2 {
        assert!(matches!(
            client.named("issue-a").await,
            Err(Fault::Block(_))
        ));
    }
    mock.await.unwrap();
}

#[tokio::test]
async fn uncertain_lifecycle_writes_are_reconciled_with_daemon_state() {
    let remote = Arc::new(Mutex::new(None::<&str>));
    let mutate = |method, path, header, state| {
        let remote = remote.clone();
        Exchange {
            header,
            disconnect: true,
            apply: Some(Box::new(move || {
                *remote.lock().unwrap() = state;
            })),
            ..response(method, path, json!({}))
        }
    };
    let inventory = || {
        let remote = remote.clone();
        Exchange {
            dynamic_response: Some(Box::new(move || {
                serde_json::to_vec(&json!({"items":remote.lock().unwrap().iter().map(|state|sandbox(state)).collect::<Vec<_>>()})).unwrap()
            })),
            ..response("GET", NAMED, json!({}))
        }
    };
    let inspect = || {
        let remote = remote.clone();
        Exchange {
            dynamic_response: Some(Box::new(move || {
                serde_json::to_vec(&sandbox(remote.lock().unwrap().unwrap())).unwrap()
            })),
            ..response("GET", INSPECT, json!({}))
        }
    };
    let (_dir, client, mock) = unix_mock(vec![
        inventory(),
        Exchange {
            header: Some("idempotency-key: looma-create-issue-a"),
            ..status("POST", "/v0/sandboxes", "503 Service Unavailable")
        },
        inventory(),
        mutate(
            "POST",
            "/v0/sandboxes",
            Some("idempotency-key: looma-create-issue-a"),
            Some("stopped"),
        ),
        inventory(),
        inspect(),
        mutate("POST", "/v0/sandboxes/id-a/start", None, Some("running")),
        inspect(),
        inspect(),
        mutate("POST", "/v0/sandboxes/id-a/stop", None, Some("stopped")),
        inspect(),
        Exchange {
            header: Some("idempotency-key: id-a"),
            ..status("DELETE", DELETE, "503 Service Unavailable")
        },
        mutate("DELETE", DELETE, Some("idempotency-key: id-a"), None),
        Exchange {
            header: Some("idempotency-key: id-a"),
            ..status("DELETE", DELETE, "404 Not Found")
        },
        status("GET", INSPECT, "404 Not Found"),
    ])
    .await;
    for expected in [None, Some("stopped")] {
        assert!(matches!(
            client.find_or_create("issue-a", &[], "openai").await,
            Err(Fault::Retry(..))
        ));
        assert_eq!(*remote.lock().unwrap(), expected);
    }
    assert_eq!(
        client
            .find_or_create("issue-a", &[], "openai")
            .await
            .unwrap(),
        "id-a"
    );
    assert!(matches!(client.start("id-a").await, Err(Fault::Retry(..))));
    assert_eq!(*remote.lock().unwrap(), Some("running"));
    client.start("id-a").await.unwrap();
    assert!(matches!(client.stop("id-a").await, Err(Fault::Retry(..))));
    assert_eq!(*remote.lock().unwrap(), Some("stopped"));
    client.stop("id-a").await.unwrap();
    for expected in [Some("stopped"), None] {
        assert!(matches!(client.delete("id-a").await, Err(Fault::Retry(..))));
        assert_eq!(*remote.lock().unwrap(), expected);
    }
    client.delete("id-a").await.unwrap();
    assert!(client.inspect("id-a").await.unwrap().is_none());
    mock.await.unwrap();
}

#[tokio::test]
async fn start_and_stop_wait_for_transitions_and_handle_missing_and_unsupported_states() {
    let (_dir, client, mock) = unix_mock(vec![
        status("GET", INSPECT, "404 Not Found"),
        status("GET", INSPECT, "404 Not Found"),
        response("GET", INSPECT, sandbox("unknown")),
        response("GET", INSPECT, sandbox("creating")),
        response("GET", INSPECT, sandbox("stopped")),
        status(
            "POST",
            "/v0/sandboxes/id-a/start",
            "503 Service Unavailable",
        ),
        response("GET", INSPECT, sandbox("stopped")),
        asynchronous("POST", "/v0/sandboxes/id-a/start", Some(OP)),
        response(
            "GET",
            OP,
            json!({"resource":INSPECT,"status":"succeeded","done":true}),
        ),
        response("GET", INSPECT, sandbox("starting")),
        response("GET", INSPECT, sandbox("running")),
        status("POST", "/v0/sandboxes/id-a/stop", "204 No Content"),
        response("GET", INSPECT, sandbox("stopping")),
        response("GET", INSPECT, sandbox("stopped")),
    ])
    .await;
    assert!(matches!(client.start("id-a").await, Err(Fault::Block(_))));
    client.stop("id-a").await.unwrap();
    assert!(matches!(client.start("id-a").await, Err(Fault::Block(_))));
    assert!(matches!(client.start("id-a").await, Err(Fault::Retry(..))));
    client.start("id-a").await.unwrap();
    client.stop("id-a").await.unwrap();
    client.stop("id-a").await.unwrap();
    mock.await.unwrap();
}

#[tokio::test]
async fn operation_polling_checks_identity_and_propagates_terminal_failure_before_retrying() {
    let operation = |resource, state, done| {
        response(
            "GET",
            OP,
            json!({"resource":resource,"status":state,"done":done}),
        )
    };
    let (_dir, client, mock) = unix_mock(vec![
        asynchronous("DELETE", DELETE, None),
        asynchronous(
            "DELETE",
            DELETE,
            Some("http://example.invalid/v0/operations/foreign"),
        ),
        asynchronous("DELETE", DELETE, Some(OP)),
        operation("/v0/sandboxes/other", "succeeded", true),
        asynchronous("DELETE", DELETE, Some(OP)),
        operation(INSPECT, "failed", true),
        asynchronous("DELETE", DELETE, Some(OP)),
        operation(INSPECT, "pending", false),
        operation(INSPECT, "succeeded", true),
    ])
    .await;
    for _ in 0..3 {
        assert!(matches!(client.delete("id-a").await, Err(Fault::Block(_))));
    }
    assert!(matches!(client.delete("id-a").await, Err(Fault::Retry(..))));
    client.delete("id-a").await.unwrap();
    mock.await.unwrap();
}

#[tokio::test]
async fn an_unfinished_operation_remains_pending_until_the_caller_cancels() {
    let (_dir, client, mock) = unix_mock(vec![
        asynchronous("DELETE", DELETE, Some(OP)),
        response(
            "GET",
            OP,
            json!({"resource":INSPECT,"status":"pending","done":false}),
        ),
        response(
            "GET",
            OP,
            json!({"resource":INSPECT,"status":"pending","done":false}),
        ),
    ])
    .await;
    let pending = client.delete("id-a");
    tokio::pin!(pending);
    timeout(Duration::from_secs(3), async {
        tokio::select! {
            result=&mut pending => panic!("unfinished operation resolved: {result:?}"),
            result=mock => result.unwrap(),
        }
    })
    .await
    .unwrap();
    tokio::select! {
        biased;
        result = &mut pending => panic!("unfinished operation resolved: {result:?}"),
        () = std::future::ready(()) => {},
    }
}

#[tokio::test]
async fn creation_rejects_the_wrong_display_name_without_adopting_it() {
    let mut identity = sandbox("stopped");
    identity["display_name"] = json!("another-issue");
    let (_dir, client, mock) = unix_mock(vec![
        response("GET", NAMED, json!({"items":[]})),
        response("POST", "/v0/sandboxes", identity),
    ])
    .await;
    assert!(matches!(
        client.find_or_create("issue-a", &[], "openai").await,
        Err(Fault::Block(_))
    ));
    mock.await.unwrap();
}

#[tokio::test]
async fn exec_preserves_binary_output_and_nonzero_status_and_blocks_incomplete_results() {
    let expected = json!({"cmd":["fixture","arg"],"working_dir":"/workspace"});
    let execute = |exit, incomplete| Exchange {
        request: Some(expected.clone()),
        ..response(
            "POST",
            "/v0/sandboxes/id-a/exec",
            json!({
                "exit_code":exit,"stdout":"AP8K","stderr":"ZXJy","incomplete":incomplete
            }),
        )
    };
    let (_dir, client, mock) = unix_mock(vec![
        Exchange {
            disconnect: true,
            ..execute(0, false)
        },
        execute(0, false),
        execute(9, false),
        execute(0, true),
    ])
    .await;
    let args = command(["fixture", "arg"]);
    assert!(matches!(
        client.exec("id-a", &args, Some("/workspace")).await,
        Err(Fault::Retry(..))
    ));
    for exit in [0, 9] {
        let result = client
            .exec("id-a", &args, Some("/workspace"))
            .await
            .unwrap();
        assert_eq!(
            (
                result.exit_code,
                result.stdout.as_slice(),
                result.stderr.as_slice()
            ),
            (exit, &b"\x00\xff\n"[..], &b"err"[..])
        );
    }
    assert!(matches!(
        client.exec("id-a", &args, Some("/workspace")).await,
        Err(Fault::Block(_))
    ));
    mock.await.unwrap();
}

#[tokio::test]
async fn binary_and_empty_uploads_validate_size_and_recover_after_failure() {
    let path = "/workspace/bundle";
    let binary = vec![0, 255, 10];
    let upload = |body: Vec<u8>, size| Exchange {
        header: Some("content-type: application/octet-stream"),
        request_bytes: Some(body),
        ..response("PUT", FILES, json!({"size_bytes":size}))
    };
    let (_dir, client, mock) = unix_mock(vec![
        Exchange {
            status: "503 Service Unavailable",
            ..upload(binary.clone(), 0)
        },
        upload(binary.clone(), 2),
        upload(binary.clone(), 3),
        upload(vec![], 0),
    ])
    .await;
    assert!(matches!(
        client.upload("id-a", path, binary.clone()).await,
        Err(Fault::Retry(..))
    ));
    assert!(matches!(
        client.upload("id-a", path, binary.clone()).await,
        Err(Fault::Block(_))
    ));
    client.upload("id-a", path, binary).await.unwrap();
    client.upload("id-a", path, vec![]).await.unwrap();
    mock.await.unwrap();
}

#[tokio::test]
async fn interrupted_download_can_be_retried_at_the_exact_size_limit() {
    let download = || Exchange {
        response: vec![0, 255, 10],
        ..response("GET", FILES, json!({}))
    };
    let (_dir, client, mock) = unix_mock(vec![
        Exchange {
            truncated: true,
            ..download()
        },
        download(),
        download(),
    ])
    .await;
    assert!(matches!(
        client.download("id-a", "/workspace/bundle", 3).await,
        Err(Fault::Retry(..))
    ));
    assert_eq!(
        client
            .download("id-a", "/workspace/bundle", 3)
            .await
            .unwrap(),
        [0, 255, 10]
    );
    assert_eq!(
        client
            .download("id-a", "/workspace/bundle", 4)
            .await
            .unwrap(),
        [0, 255, 10]
    );
    mock.await.unwrap();
}

#[tokio::test]
async fn shared_http_error_disposition_and_retry_after_survive_an_outage() {
    let (_dir, client, mock) = unix_mock(vec![
        Exchange {
            retry_after: Some(17),
            ..status("GET", INSPECT, "429 Too Many Requests")
        },
        Exchange {
            retry_after: Some(17),
            ..status("GET", INSPECT, "409 Conflict")
        },
        Exchange {
            retry_after: Some(17),
            ..status("GET", INSPECT, "412 Precondition Failed")
        },
        Exchange {
            retry_after: Some(17),
            ..status("GET", INSPECT, "408 Request Timeout")
        },
        Exchange {
            retry_after: Some(17),
            ..status("GET", INSPECT, "500 Internal Server Error")
        },
        status("GET", INSPECT, "403 Forbidden"),
        Exchange {
            response: b"{".to_vec(),
            ..response("GET", INSPECT, json!({}))
        },
        response("GET", INSPECT, sandbox("running")),
    ])
    .await;
    assert!(matches!(
        client.inspect("id-a").await,
        Err(Fault::RateLimited(Some(17)))
    ));
    for _ in 0..4 {
        assert!(matches!(
            client.inspect("id-a").await,
            Err(Fault::Retry(_, Some(17)))
        ));
    }
    for _ in 0..2 {
        assert!(matches!(client.inspect("id-a").await, Err(Fault::Block(_))));
    }
    assert_eq!(client.inspect("id-a").await.unwrap().unwrap().id, "id-a");
    mock.await.unwrap();
}

#[tokio::test]
async fn creation_and_adoption_reject_an_unusable_daemon_id_before_it_can_be_saved() {
    let invalid_id = "";
    let mut invalid = sandbox("stopped");
    invalid["id"] = json!(invalid_id);
    let (_dir, client, mock) = unix_mock(vec![
        response("GET", NAMED, json!({"items":[]})),
        response("POST", "/v0/sandboxes", invalid.clone()),
        response("GET", NAMED, json!({"items":[invalid]})),
    ])
    .await;
    assert!(matches!(
        client.inspect(invalid_id).await,
        Err(Fault::Block(_))
    ));
    let created = client.find_or_create("issue-a", &[], "openai").await;
    let adopted = client.find_or_create("issue-a", &[], "openai").await;
    mock.await.unwrap();
    assert!(
        matches!(created, Err(Fault::Block(_))) && matches!(adopted, Err(Fault::Block(_))),
        "unaddressable sandbox should be blocked, got creation {created:?}, adoption {adopted:?}"
    );
}

#[tokio::test]
async fn resolve_global_openai_or_use_explicit_override() {
    let valid = json!({"id":"sec_a","display_name":"openai","service_type":"openai","type":"oauth_refresh"});
    let list = "/v0/secrets?limit=100";
    let get = "/v0/secrets/sec_a";
    let (_dir, client, mock) = unix_mock(vec![
        response("GET", list, json!({"secrets":[]})),
        response(
            "GET",
            list,
            json!({"items":[valid,{"id":"sec_b","service_type":"openai","type":"token"}]}),
        ),
        response(
            "GET",
            list,
            json!({"secrets":[{"sandbox_id":"other","service_type":"openai","type":"token"}],"next_page_cursor":"next"}),
        ),
        response(
            "GET",
            "/v0/secrets?limit=100&page_cursor=next",
            json!({"secrets":[valid]}),
        ),
        response("GET", get, valid.clone()),
        response("GET", get, valid),
    ]).await;
    for hint in ["sbx secret set", "sandbox.credential"] {
        assert!(
            client
                .resolve_credential("openai")
                .await
                .unwrap_err()
                .to_string()
                .contains(hint)
        );
    }
    for input in ["openai", "sec_a"] {
        assert_eq!(client.resolve_credential(input).await.unwrap(), "sec_a");
    }
    mock.await.unwrap();
}
