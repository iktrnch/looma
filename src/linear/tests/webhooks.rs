use super::{
    sessions::{activity, persisted, session_store},
    *,
};
use std::sync::Arc;
use tokio::sync::mpsc;

pub(super) struct WebhookServer {
    url: String,
    http: reqwest::Client,
    serving: tokio::task::JoinHandle<()>,
}

impl WebhookServer {
    pub(super) async fn start(
        api: Arc<LinearClient>,
        events: mpsc::Sender<IssueNotification>,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/webhooks/linear", listener.local_addr().unwrap());
        let router = webhook_router(api, events);
        let serving = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap();
        Self { url, http, serving }
    }

    async fn request(&self, body: Vec<u8>, tag: Option<&str>, delivery: Option<&str>) -> u16 {
        let mut request = self.http.post(&self.url).body(body);
        if let Some(tag) = tag {
            request = request.header("Linear-Signature", tag);
        }
        if let Some(delivery) = delivery {
            request = request.header("Linear-Delivery", delivery);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        assert!(response.bytes().await.unwrap().is_empty());
        status
    }

    pub(super) async fn deliver(&self, payload: &Value, delivery: &str) -> u16 {
        let body = serde_json::to_vec_pretty(payload).unwrap();
        let tag = signature(&body);
        self.request(body, Some(&tag), Some(delivery)).await
    }
}

impl Drop for WebhookServer {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

fn now_millis() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn current_webhook(kind: &str, action: &str) -> Value {
    // The sanitized trace retains the wire shape of the captured deliveries.
    let mut body = serde_json::from_str::<Vec<Value>>(include_str!(
        "../../../tests/fixtures/linear_webhooks.json"
    ))
    .unwrap()
    .into_iter()
    .find(|body| body["type"] == kind && body["action"] == action)
    .unwrap();
    body["webhookTimestamp"] = json!(now_millis());
    body
}

const SECRET: &str = "test-signing-secret";

fn signature(body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

pub(super) fn webhook_client(server: &MockServer) -> LinearClient {
    client(server).with_webhook_secret(SECRET.into())
}

pub(super) fn created(session: &str) -> Value {
    let mut body = current_webhook("AgentSessionEvent", "created");
    body["agentSession"]["id"] = json!(session);
    body["agentActivity"]["agentSessionId"] = json!(session);
    body
}

pub(super) fn acknowledgement(session: &str) -> MockBuilder {
    operation("mutation CreateActivity").and(body_partial_json(json!({"variables":{"input":{
        "agentSessionId":session,"content":{"type":"thought","body":"Looma received the request."},"ephemeral":true
    }}})))
}

#[tokio::test]
async fn webhook_rejects_invalid_deliveries_without_dispatch_or_remote_writes() {
    let server = MockServer::start().await;
    let (events, mut received) = mpsc::channel(8);
    let route = WebhookServer::start(Arc::new(webhook_client(&server)), events.clone()).await;
    let payload = current_webhook("Issue", "update");
    let body = serde_json::to_vec_pretty(&payload).unwrap();
    let tag = signature(&body);
    let tampered = serde_json::to_vec(&payload).unwrap();
    for (case, body, tag, delivery) in [
        (
            "malformed signature",
            body.clone(),
            Some("invalid"),
            Some("delivery"),
        ),
        ("missing signature", body.clone(), None, Some("delivery")),
        ("missing delivery", body.clone(), Some(tag.as_str()), None),
        ("empty delivery", body.clone(), Some(tag.as_str()), Some("")),
        (
            "changed raw bytes",
            tampered,
            Some(tag.as_str()),
            Some("delivery"),
        ),
    ] {
        assert_eq!(route.request(body, tag, delivery).await, 404, "{case}");
    }
    let unsigned = WebhookServer::start(Arc::new(client(&server)), events).await;
    assert_eq!(unsigned.deliver(&payload, "missing-secret").await, 404);

    let mut wrong_org = created("session");
    wrong_org["organizationId"] = json!("other");
    let mut stale = created("session");
    stale["webhookTimestamp"] = json!(now_millis() - 120_000);
    let mut future = created("session");
    future["webhookTimestamp"] = json!(now_millis() + 120_000);
    let mut invalid = created("session");
    invalid["agentSession"]["id"] = Value::Null;
    for (case, payload) in [
        ("wrong organization", wrong_org),
        ("expired", stale),
        ("future", future),
        ("invalid event", invalid),
    ] {
        assert_eq!(route.deliver(&payload, case).await, 404, "{case}");
    }
    let invalid_json = b"{";
    assert_eq!(
        route
            .request(
                invalid_json.to_vec(),
                Some(&signature(invalid_json)),
                Some("malformed-json")
            )
            .await,
        404
    );
    assert!(matches!(
        received.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn webhook_reports_exact_issue_routing_flags() {
    let server = MockServer::start().await;
    let (events, mut received) = mpsc::channel(1);
    let route = WebhookServer::start(Arc::new(webhook_client(&server)), events).await;
    let delegated = current_webhook("Issue", "update");
    let mut status = delegated.clone();
    status["data"]["stateId"] = json!("active");
    status["updatedFrom"] = json!({"stateId":"todo"});
    let mut looma_status = status.clone();
    looma_status["actor"]["id"] = json!("bot");
    let mut undelegated = delegated.clone();
    undelegated["data"]["delegateId"] = Value::Null;
    undelegated["updatedFrom"] = json!({"delegateId":"bot"});
    let mut description = delegated.clone();
    description["data"]["description"] = json!("Updated requirements");
    description["updatedFrom"] = json!({"description":"Example context"});
    let mut created = current_webhook("Issue", "create");
    created["data"]["delegateId"] = json!("bot");
    let mut removed = current_webhook("Issue", "create");
    removed["action"] = json!("remove");

    for (case, payload, expected_flags) in [
        ("delegation", delegated, (false, false, true)),
        ("human status", status, (false, true, true)),
        ("Looma status", looma_status, (false, true, false)),
        ("delegation removed", undelegated, (false, false, true)),
        ("description only", description, (false, false, false)),
        ("delegated issue created", created, (false, false, false)),
        ("issue removed", removed, (true, false, false)),
    ] {
        assert_eq!(route.deliver(&payload, case).await, 200, "{case}");
        let event = received.try_recv().unwrap();
        let IssueNotification::IssueChanged {
            issue,
            removed,
            state_changed,
            human_routing_change,
        } = event
        else {
            panic!("{case}: expected IssueChanged, got {event:?}");
        };
        assert_eq!(
            (removed, state_changed, human_routing_change),
            expected_flags,
            "{case}"
        );
        assert_eq!(issue.id, "issue", "{case}");
        assert_eq!(issue.assignee_id.as_deref(), Some("human"), "{case}");
        assert_eq!(
            issue.state_id,
            payload["data"]["stateId"].as_str().unwrap(),
            "{case}"
        );
        assert_eq!(
            issue.delegate_id.as_deref(),
            payload["data"]["delegateId"].as_str(),
            "{case}"
        );
        assert_eq!(
            issue.description.as_deref(),
            payload["data"]["description"].as_str(),
            "{case}"
        );
        assert!(
            matches!(received.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "{case}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn webhook_delivers_comment_and_session_notifications_and_ignores_irrelevant_payloads() {
    let server = MockServer::start().await;
    let db = tempfile::tempdir().unwrap();
    let store = session_store(&db).await;
    let api = Arc::new(
        webhook_client(&server)
            .with_session_store(store.clone())
            .await
            .unwrap(),
    );
    let (events, mut received) = mpsc::channel(8);
    let route = WebhookServer::start(api.clone(), events).await;
    acknowledgement("session")
        .respond_with(accepted_mutation("ack"))
        .expect(1)
        .mount(&server)
        .await;

    for (action, parent) in [("create", Some("parent")), ("update", None)] {
        assert_eq!(
            route
                .deliver(&current_webhook("Comment", action), action)
                .await,
            200
        );
        assert!(matches!(received.try_recv().unwrap(),
            IssueNotification::CommentChanged { issue_id, author_id, parent_id, comment_id }
            if issue_id == "issue" && author_id == "human" && parent_id.as_deref() == parent && comment_id == "comment"
        ));
    }
    let mut prompt = current_webhook("AgentSessionEvent", "prompted");
    prompt["agentActivity"]["signal"] = Value::Null;
    assert_eq!(route.deliver(&prompt, "prompt").await, 200);
    assert!(matches!(received.try_recv().unwrap(),
        IssueNotification::SessionPrompted { issue_id, prompt }
        if issue_id == "issue" && prompt.session_id == "session" && prompt.id == "activity" &&
        prompt.author_id == "human" && prompt.body == "Example prompt"
    ));
    assert_eq!(activity(&api).await, None);
    assert_eq!(route.deliver(&created("session"), "created").await, 200);
    assert!(
        matches!(received.try_recv().unwrap(), IssueNotification::SessionCreated { issue_id } if issue_id == "issue")
    );

    let mut own = current_webhook("Comment", "create");
    own["data"]["userId"] = json!("bot");
    let mut reaction = current_webhook("Comment", "update");
    reaction["updatedFrom"] = json!({"reactionData":{}});
    let mut deleted = current_webhook("Comment", "create");
    deleted["action"] = json!("remove");
    let mut foreign = prompt;
    foreign["agentActivity"]["agentSessionId"] = json!("another-session");
    let mut foreign_creation = created("foreign-session");
    foreign_creation["appUserId"] = json!("other-app");
    let stop = current_webhook("AgentSessionEvent", "prompted");
    let mut foreign_stop = stop.clone();
    foreign_stop["appUserId"] = json!("other-app");
    let mut stale_stop = stop.clone();
    stale_stop["agentSession"]["id"] = json!("older-session");
    stale_stop["agentActivity"]["agentSessionId"] = json!("older-session");
    for (case, ignored) in [
        ("application comment", own),
        ("reaction only", reaction),
        ("deleted comment", deleted),
        ("foreign activity", foreign),
        ("foreign app creation", foreign_creation),
        ("foreign app stop", foreign_stop),
        ("stale stop", stale_stop),
        (
            "unsupported type",
            current_webhook("AppUserNotification", "issueSubscribed"),
        ),
    ] {
        assert_eq!(route.deliver(&ignored, case).await, 200, "{case}");
        assert!(
            matches!(received.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "{case}"
        );
    }
    assert_eq!(route.deliver(&stop, "stop").await, 200);
    assert!(
        matches!(received.try_recv().unwrap(), IssueNotification::StopRequested { issue_id } if issue_id == "issue")
    );

    let mut recovery_stop = stop;
    recovery_stop["agentSession"]["issueId"] = json!("unmapped-issue");
    recovery_stop["agentSession"]["issue"]["id"] = json!("unmapped-issue");
    recovery_stop["agentSession"]["id"] = json!("recovered-session");
    recovery_stop["agentActivity"]["agentSessionId"] = json!("recovered-session");
    assert_eq!(persisted(&store, "unmapped-issue").await, None);
    assert_eq!(
        route.deliver(&recovery_stop, "stop-with-recovery").await,
        200
    );
    assert!(
        matches!(received.try_recv().unwrap(), IssueNotification::StopRequested { issue_id } if issue_id == "unmapped-issue")
    );
    assert_eq!(
        persisted(&store, "unmapped-issue").await.as_deref(),
        Some("recovered-session")
    );
    assert!(matches!(
        received.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn webhook_full_channel_rejects_then_delivers_on_retry_and_closed_channel_rejects() {
    let server = MockServer::start().await;
    let (events, mut received) = mpsc::channel(1);
    let route = WebhookServer::start(Arc::new(webhook_client(&server)), events).await;
    let first = current_webhook("Issue", "update");
    let second = current_webhook("Comment", "create");
    assert_eq!(route.deliver(&first, "first").await, 200);
    assert_eq!(route.deliver(&second, "second").await, 503);
    assert!(matches!(
        received.try_recv().unwrap(),
        IssueNotification::IssueChanged { .. }
    ));
    assert_eq!(route.deliver(&second, "second").await, 200);
    assert!(
        matches!(received.try_recv().unwrap(), IssueNotification::CommentChanged { comment_id, .. } if comment_id == "comment")
    );
    assert!(matches!(
        received.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    drop(received);
    assert_eq!(route.deliver(&first, "closed").await, 503);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn webhook_retries_session_creation_after_acknowledgement_and_dispatch_failures() {
    let server = MockServer::start().await;
    let db = tempfile::tempdir().unwrap();
    let store = session_store(&db).await;
    let api = Arc::new(
        webhook_client(&server)
            .with_session_store(store.clone())
            .await
            .unwrap(),
    );
    let (events, mut received) = mpsc::channel(1);
    let route = WebhookServer::start(api.clone(), events).await;
    acknowledgement("session")
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    acknowledgement("session")
        .respond_with(accepted_mutation("ack"))
        .expect(1)
        .mount(&server)
        .await;
    let body = created("session");
    assert_eq!(route.deliver(&body, "delivery").await, 503);
    assert!(matches!(
        received.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(activity(&api).await, None);
    assert_eq!(persisted(&store, "issue").await, None);

    let queued = current_webhook("Issue", "update");
    assert_eq!(route.deliver(&queued, "fill-channel").await, 200);
    assert_eq!(route.deliver(&body, "delivery").await, 503);
    assert_eq!(persisted(&store, "issue").await.as_deref(), Some("session"));
    server.verify().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert!(matches!(
        received.try_recv().unwrap(),
        IssueNotification::IssueChanged { issue, .. } if issue.id == "issue"
    ));
    assert!(matches!(
        received.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    assert_eq!(route.deliver(&body, "delivery").await, 200);
    assert!(
        matches!(received.try_recv().unwrap(), IssueNotification::SessionCreated { issue_id } if issue_id == "issue")
    );
    assert_eq!(route.deliver(&body, "duplicate").await, 200);
    assert_eq!(persisted(&store, "issue").await.as_deref(), Some("session"));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn concurrent_session_webhooks_deliver_both_notifications_with_retry_if_busy() {
    let server = MockServer::start().await;
    let db = tempfile::tempdir().unwrap();
    let store = session_store(&db).await;
    let api = Arc::new(
        webhook_client(&server)
            .with_session_store(store.clone())
            .await
            .unwrap(),
    );
    let (events, mut received) = mpsc::channel(2);
    let route = WebhookServer::start(api, events).await;
    for session in ["session", "other-session"] {
        acknowledgement(session)
            .respond_with(accepted_mutation("ack"))
            .expect(1)
            .mount(&server)
            .await;
    }
    let first = created("session");
    let mut second = created("other-session");
    second["agentSession"]["issueId"] = json!("other-issue");
    second["agentSession"]["issue"]["id"] = json!("other-issue");
    let (a, b) = tokio::join!(
        route.deliver(&first, "first"),
        route.deliver(&second, "second")
    );
    for (status, payload, delivery) in [(a, &first, "first"), (b, &second, "second")] {
        if status == 503 {
            assert_eq!(route.deliver(payload, delivery).await, 200);
        } else {
            assert_eq!(status, 200);
        }
    }
    let mut issues = [received.try_recv().unwrap(), received.try_recv().unwrap()].map(|event| {
        let IssueNotification::SessionCreated { issue_id } = event else {
            panic!("unexpected notification {event:?}")
        };
        issue_id
    });
    issues.sort();
    assert_eq!(issues, ["issue", "other-issue"]);
    assert!(matches!(
        received.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(persisted(&store, "issue").await.as_deref(), Some("session"));
    assert_eq!(
        persisted(&store, "other-issue").await.as_deref(),
        Some("other-session")
    );
}
