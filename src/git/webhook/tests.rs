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

#[tokio::test]
async fn verifies_raw_body_and_routes_only_managed_github_events() {
    let mut config =
        crate::config::Config::parse(include_str!("../../../looma.example.toml")).unwrap();
    let repo = &mut config.repositories[0];
    repo.github_repo = "example/project".into();
    repo.installation_id = 42;
    let (send, mut receive) = tokio::sync::mpsc::channel(8);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/webhooks/github", listener.local_addr().unwrap());
    let app = github_webhook_router("secret".into(), config.repositories, send);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::new();
    let send = |kind: &'static str, payload: Value, tamper: bool| {
        let mut body = payload.to_string();
        let mut mac = Hmac::<Sha256>::new_from_slice(b"secret").unwrap();
        mac.update(body.as_bytes());
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        if tamper {
            body.push('\n');
        }
        client
            .post(&url)
            .header("x-github-event", kind)
            .header("x-hub-signature-256", signature)
            .body(body)
            .send()
    };
    let mut event = json!({
        "repository":{"id":1,"name":"project","url":URL,"full_name":"example/project"},
        "installation":{"id":42,"node_id":"I42"},
        "sender":author("looma[bot]", "Bot"),
        "action":"completed",
        "check_run":{"head_sha":HEAD},
        "check_suite":{"head_sha":HEAD},
        "pull_request":{"id":7,"number":7,"url":URL,"head":{"ref":"looma/x","sha":HEAD},"base":{"ref":"main","sha":HEAD}},
        "number":7
    });
    assert_eq!(
        send("check_run", event.clone(), true)
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert!(receive.try_recv().is_err());
    for event_type in ["check_run", "check_suite"] {
        assert_eq!(
            send(event_type, event.clone(), false)
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert!(matches!(receive.try_recv().unwrap().event, Event::Checks(sha) if sha == HEAD));
    }
    let mut status = event.clone();
    status.as_object_mut().unwrap().extend(
        json!({
            "sha":HEAD,"state":"success","id":1,"context":"CI","name":"example/project",
            "branches":[],"commit":{},"created_at":"2026-12-22T12:00:00Z","updated_at":"2026-12-22T12:00:00Z"
        }).as_object().unwrap().clone()
    );
    assert_eq!(
        send("status", status, false).await.unwrap().status(),
        StatusCode::OK
    );
    assert!(matches!(receive.try_recv().unwrap().event, Event::Checks(sha) if sha == HEAD));
    event["action"] = json!("synchronize");
    assert_eq!(
        send("pull_request", event.clone(), false)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(matches!(receive.try_recv().unwrap().event, Event::Pull(7)));

    event["action"] = json!("created");
    event["comment"] = json!({
        "id":19,"node_id":"C19","url":URL,"html_url":URL,
        "_links":{}, "path":"src/lib.rs","line":14,"diff_hunk":"@@ -13 +14 @@",
        "commit_id":HEAD,"original_commit_id":HEAD,"in_reply_to_id":18,"pull_request_review_id":8,
        "user":event["sender"],"body":"Why this change?",
        "created_at":"2026-12-22T12:00:00Z","updated_at":"2026-12-22T12:00:00Z"
    });
    assert_eq!(
        send("pull_request_review_comment", event.clone(), false)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(receive.try_recv().is_err());

    event["sender"] = author("alice", "User");
    event["comment"]["user"] = event["sender"].clone();
    assert_eq!(
        send("pull_request_review_comment", event.clone(), false)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let Event::Discussion(7, message) = receive.try_recv().unwrap().event else {
        panic!("expected inline human feedback")
    };
    assert_eq!(message.path.as_deref(), Some("src/lib.rs"));
    assert_eq!(message.line, Some(14));
    assert!(matches!(
        message.thread,
        Thread::Inline {
            parent: Some(18),
            review: Some(8),
            ..
        }
    ));
    let mut comment = event.clone();
    comment["issue"] = json!({
        "id":7,"node_id":"I7","url":URL,"repository_url":URL,"labels_url":URL,
        "comments_url":URL,"events_url":URL,"html_url":URL,"number":7,"state":"open","title":"Index",
        "user":comment["sender"],"labels":[],"assignees":[],"locked":false,"comments":1,
        "pull_request":{"url":URL,"html_url":URL,"diff_url":URL,"patch_url":URL},
        "created_at":"2026-12-22T12:00:00Z","updated_at":"2026-12-22T12:00:00Z"
    });
    assert_eq!(
        send("issue_comment", comment, false)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(
        matches!(receive.try_recv().unwrap().event, Event::Discussion(7, message) if matches!(message.thread, Thread::Comment(19)))
    );
    let mut review = event.clone();
    review["action"] = json!("submitted");
    review["review"] = json!({
        "id":8,"node_id":"R8","html_url":URL,"body":"Replace the index.","user":review["sender"],
        "state":"CHANGES_REQUESTED","commit_id":HEAD
    });
    assert_eq!(
        send("pull_request_review", review, false)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(
        matches!(receive.try_recv().unwrap().event, Event::Discussion(7, message) if matches!(message.thread, Thread::Review(8)))
    );
    event["installation"]["id"] = json!(43);
    assert_eq!(
        send("pull_request_review_comment", event, false)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(receive.try_recv().is_err());
    server.abort();
}
