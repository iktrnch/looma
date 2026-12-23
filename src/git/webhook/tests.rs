use super::*;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

const URL: &str = "https://api.github.com/repos/example/project";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn author(login: &str, kind: &str) -> Value {
    let mut user = json!({"id":5,"node_id":"U5","login":login,"type":kind,"site_admin":false,"gravatar_id":""});
    for field in [
        "avatar_url",
        "url",
        "html_url",
        "followers_url",
        "following_url",
        "gists_url",
        "starred_url",
        "subscriptions_url",
        "organizations_url",
        "repos_url",
        "events_url",
        "received_events_url",
    ] {
        user[field] = json!(URL);
    }
    user
}

#[derive(Clone, Copy)]
enum Signature {
    Valid,
    Missing,
    Invalid,
    Tampered,
}

#[tokio::test]
async fn http_delivery_validates_and_routes_managed_events_and_recovers_from_backpressure() {
    use tokio::sync::mpsc;
    const REPO: &str = "example/project";
    let mut config =
        crate::config::Config::parse(include_str!("../../../looma.example.toml")).unwrap();
    config.repositories.truncate(1);
    config.repositories[0].github_repo = REPO.into();
    config.repositories[0].installation_id = 42;
    let (send, mut receive) = mpsc::channel(1);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/webhooks/github", listener.local_addr().unwrap());
    let app = github_webhook_router("secret".into(), config.repositories, send);
    let _server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let send = |kind: &str, payload: &Value, mode: Signature| {
        let mut body = payload.to_string();
        let mut mac = Hmac::<Sha256>::new_from_slice(b"secret").unwrap();
        mac.update(body.as_bytes());
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        if matches!(mode, Signature::Tampered) {
            body.push('\n');
        }
        let mut request = client.post(&url).header("x-github-event", kind).body(body);
        match mode {
            Signature::Missing => {}
            Signature::Invalid => request = request.header("x-hub-signature-256", "sha256=bad"),
            _ => request = request.header("x-hub-signature-256", signature),
        }
        async move {
            let response = request.send().await.unwrap();
            let status = response.status();
            assert!(response.bytes().await.unwrap().is_empty());
            status
        }
    };
    let mut event = json!({
        "repository":{"id":1,"name":"project","url":URL,"full_name":REPO},
        "installation":{"id":42,"node_id":"I42"},
        "sender":author("looma[bot]", "Bot"),
        "action":"completed",
        "check_run":{"head_sha":HEAD},
        "check_suite":{"head_sha":HEAD},
        "pull_request":{"id":7,"number":7,"url":URL,"head":{"ref":"looma/x","sha":HEAD},"base":{"ref":"main","sha":HEAD}},
        "number":7
    });
    for signature in [Signature::Missing, Signature::Invalid, Signature::Tampered] {
        assert_eq!(
            send("check_run", &event, signature).await,
            StatusCode::NOT_FOUND
        );
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
    for kind in ["pull_request", "check_run", "issue_comment"] {
        assert_eq!(
            send(kind, &json!({}), Signature::Valid).await,
            StatusCode::BAD_REQUEST
        );
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
    let mut status = event.clone();
    status.as_object_mut().unwrap().extend(json!({
        "sha":HEAD,"state":"success","id":1,"context":"CI","name":REPO,
        "branches":[],"commit":{},"created_at":"2026-12-22T12:00:00Z","updated_at":"2026-12-22T12:00:00Z"
    }).as_object().unwrap().clone());
    for (kind, payload) in [
        ("check_run", &event),
        ("check_suite", &event),
        ("status", &status),
    ] {
        assert_eq!(send(kind, payload, Signature::Valid).await, StatusCode::OK);
        let notification = receive.try_recv().unwrap();
        assert_eq!(notification.repository, REPO);
        assert!(matches!(notification.event,Event::Checks(sha) if sha == HEAD));
    }
    for (action, merged) in [("synchronize", false), ("closed", false), ("closed", true)] {
        event["action"] = json!(action);
        event["pull_request"]["merged"] = json!(merged);
        if action == "closed" {
            event["pull_request"]["state"] = json!("closed");
        }
        assert_eq!(
            send("pull_request", &event, Signature::Valid).await,
            StatusCode::OK
        );
        let notification = receive.try_recv().unwrap();
        assert_eq!(notification.repository, REPO);
        assert!(matches!(notification.event, Event::Pull(7)));
    }

    event["action"] = json!("created");
    event["sender"] = author("alice", "User");
    event["comment"] = json!({
        "id":19,"node_id":"C19","url":URL,"html_url":URL,
        "_links":{}, "path":"src/lib.rs","line":14,"diff_hunk":"@@ -13 +14 @@",
        "commit_id":HEAD,"original_commit_id":HEAD,"in_reply_to_id":18,"pull_request_review_id":8,
        "user":event["sender"],"body":"Why this change?",
        "created_at":"2026-12-22T12:00:00Z","updated_at":"2026-12-22T12:00:00Z"
    });
    let mut comment = event.clone();
    comment["issue"] = json!({
        "id":7,"node_id":"I7","url":URL,"repository_url":URL,"labels_url":URL,
        "comments_url":URL,"events_url":URL,"html_url":URL,"number":7,"state":"open","title":"Index",
        "user":comment["sender"],"labels":[],"assignees":[],"locked":false,"comments":1,
        "pull_request":{"url":URL,"html_url":URL,"diff_url":URL,"patch_url":URL},
        "created_at":"2026-12-22T12:00:00Z","updated_at":"2026-12-22T12:00:00Z"
    });
    let mut review = event.clone();
    review["action"] = json!("submitted");
    review["review"] = json!({
        "id":8,"node_id":"R8","html_url":URL,"body":"Replace the index.","user":review["sender"],
        "state":"CHANGES_REQUESTED","commit_id":HEAD
    });

    for (kind, payload, id, thread, body, location) in [
        (
            "pull_request_review_comment",
            &event,
            "inline-19",
            json!({"Inline":{"id":19,"parent":18,"review":8}}),
            "Why this change?",
            (Some("src/lib.rs"), Some(14), Some("@@ -13 +14 @@")),
        ),
        (
            "issue_comment",
            &comment,
            "comment-19",
            json!({"Comment":19}),
            "Why this change?",
            (None, None, None),
        ),
        (
            "pull_request_review",
            &review,
            "review-8",
            json!({"Review":8}),
            "Replace the index.",
            (None, None, None),
        ),
    ] {
        for _ in 0..2 {
            assert_eq!(send(kind, payload, Signature::Valid).await, StatusCode::OK);
            let notification = receive.try_recv().unwrap();
            assert_eq!(notification.repository, REPO);
            let Event::Discussion(7, message) = notification.event else {
                panic!("unexpected notification: {notification:?}")
            };
            assert_eq!(
                (
                    message.id.as_str(),
                    message.author.as_str(),
                    message.body.as_str()
                ),
                (id, "alice", body)
            );
            assert_eq!(serde_json::to_value(&message.thread).unwrap(), thread);
            assert_eq!(
                (
                    message.path.as_deref(),
                    message.line,
                    message.diff_hunk.as_deref()
                ),
                location
            );
            assert!(!message.authorized);
            assert!(message.parent.is_none());
        }
    }

    let mut outdated = event.clone();
    outdated["comment"]["line"] = Value::Null;
    outdated["comment"]["original_line"] = json!(12);
    assert_eq!(
        send("pull_request_review_comment", &outdated, Signature::Valid).await,
        StatusCode::OK
    );
    assert!(
        matches!(receive.try_recv().unwrap().event, Event::Discussion(7, m) if m.id == "inline-19" && m.line == Some(12))
    );

    let mut bot = event.clone();
    bot["sender"] = author("looma[bot]", "Bot");
    bot["comment"]["user"] = bot["sender"].clone();
    let mut ordinary_issue = comment.clone();
    ordinary_issue["issue"]["pull_request"] = Value::Null;
    for (case, kind, payload) in [
        ("bot", "pull_request_review_comment", bot),
        ("ordinary issue", "issue_comment", ordinary_issue),
        ("unsupported", "push", event.clone()),
    ] {
        assert_eq!(
            send(kind, &payload, Signature::Valid).await,
            StatusCode::OK,
            "{case}"
        );
        assert!(
            matches!(receive.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "{case}"
        );
    }
    for (field, value) in [
        ("/action", json!("edited")),
        ("/action", json!("deleted")),
        ("/comment/body", json!(" \n ")),
        ("/sender/id", json!(42)),
        ("/installation/id", json!(43)),
        ("/repository/full_name", json!("unknown/project")),
    ] {
        let mut ignored = comment.clone();
        *ignored.pointer_mut(field).unwrap() = value;
        assert_eq!(
            send("issue_comment", &ignored, Signature::Valid).await,
            StatusCode::OK,
            "{field}"
        );
        assert!(
            matches!(receive.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "{field}"
        );
    }

    assert_eq!(
        send("status", &status, Signature::Valid).await,
        StatusCode::OK
    );
    assert_eq!(
        send("issue_comment", &comment, Signature::Valid).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(matches!(receive.try_recv().unwrap().event,Event::Checks(sha) if sha == HEAD));
    assert!(matches!(
        receive.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(
        send("issue_comment", &comment, Signature::Valid).await,
        StatusCode::OK
    );
    assert!(
        matches!(receive.try_recv().unwrap().event,Event::Discussion(7,m) if m.id == "comment-19")
    );
    drop(receive);
    assert_eq!(
        send("status", &status, Signature::Valid).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}
