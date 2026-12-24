use super::webhooks::{WebhookServer, acknowledgement, created, webhook_client};
use super::*;
use std::sync::Arc;
use tokio::sync::mpsc;

pub(super) async fn session_pool(db: &tempfile::TempDir) -> sqlx::SqlitePool {
    crate::engine::store::Store::open(&db.path().join("looma.db"))
        .await
        .unwrap()
        .pool()
        .clone()
}

pub(super) async fn persisted(pool: &sqlx::SqlitePool, issue: &str) -> Option<String> {
    sqlx::query_scalar("SELECT session_id FROM linear_sessions WHERE issue_id = ?")
        .bind(issue)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn stop_session_writes(pool: &sqlx::SqlitePool) {
    sqlx::query(
        "CREATE TRIGGER unavailable BEFORE INSERT ON linear_sessions
         BEGIN SELECT RAISE(ABORT, 'session writes unavailable'); END",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn resume_session_writes(pool: &sqlx::SqlitePool) {
    sqlx::query("DROP TRIGGER unavailable")
        .execute(pool)
        .await
        .unwrap();
}

pub(super) async fn activity(api: &LinearClient) -> Option<bool> {
    api.issue_activity("issue", ActivityContent::Thought { body: "Progress" }, true)
        .await
}

fn progress(session: &str) -> MockBuilder {
    operation("mutation CreateActivity").and(body_partial_json(json!({"variables":{"input":{
        "agentSessionId":session,"content":{"type":"thought","body":"Progress"},"ephemeral":true
    }}})))
}

#[tokio::test]
async fn session_recovery_persists_missing_association_and_preserves_existing_one() {
    let server = MockServer::start().await;
    let db = tempfile::tempdir().unwrap();
    let pool = session_pool(&db).await;
    let api = client(&server)
        .with_session_store(pool.clone())
        .await
        .unwrap();
    assert_eq!(persisted(&pool, "issue").await, None);
    assert!(api.recover_session("issue", "recovered").await.unwrap());
    assert_eq!(
        persisted(&pool, "issue").await.as_deref(),
        Some("recovered")
    );

    stop_session_writes(&pool).await;
    assert!(api.recover_session("issue", "recovered").await.unwrap());
    assert!(!api.recover_session("issue", "conflict").await.unwrap());
    assert_eq!(
        persisted(&pool, "issue").await.as_deref(),
        Some("recovered")
    );
    progress("recovered")
        .respond_with(accepted_mutation("progress"))
        .expect(2)
        .mount(&server)
        .await;
    assert_eq!(activity(&api).await, Some(true));

    drop(api);
    pool.close().await;
    let restored = client(&server)
        .with_session_store(session_pool(&db).await)
        .await
        .unwrap();
    assert_eq!(activity(&restored).await, Some(true));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn session_recovery_reports_unconfigured_storage_without_enabling_activity() {
    let server = MockServer::start().await;
    let api = client(&server);
    assert!(matches!(
        api.recover_session("issue", "session").await,
        Err(LinearError::Block(_))
    ));
    assert_eq!(activity(&api).await, None);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn session_recovery_retries_failed_persistence_without_installing_in_memory() {
    let server = MockServer::start().await;
    let db = tempfile::tempdir().unwrap();
    let pool = session_pool(&db).await;
    let api = client(&server)
        .with_session_store(pool.clone())
        .await
        .unwrap();
    stop_session_writes(&pool).await;
    assert!(matches!(
        api.recover_session("issue", "session").await,
        Err(LinearError::Retry(..))
    ));
    assert_eq!(activity(&api).await, None);
    assert_eq!(persisted(&pool, "issue").await, None);
    assert!(server.received_requests().await.unwrap().is_empty());
    resume_session_writes(&pool).await;
    assert!(api.recover_session("issue", "session").await.unwrap());
    assert_eq!(persisted(&pool, "issue").await.as_deref(), Some("session"));
    progress("session")
        .respond_with(accepted_mutation("progress"))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(activity(&api).await, Some(true));
}

#[tokio::test]
async fn session_webhook_retries_after_failed_write_and_restores_replacement_after_restart() {
    let server = MockServer::start().await;
    let db = tempfile::tempdir().unwrap();
    let pool = session_pool(&db).await;
    let api = Arc::new(
        webhook_client(&server)
            .with_session_store(pool.clone())
            .await
            .unwrap(),
    );
    let (events, mut received) = mpsc::channel(2);
    let route = WebhookServer::start(api.clone(), events).await;
    acknowledgement("first")
        .respond_with(accepted_mutation("ack"))
        .expect(2)
        .mount(&server)
        .await;
    acknowledgement("replacement")
        .respond_with(accepted_mutation("ack"))
        .expect(1)
        .mount(&server)
        .await;
    progress("first")
        .respond_with(accepted_mutation("progress"))
        .expect(1)
        .mount(&server)
        .await;
    progress("replacement")
        .respond_with(accepted_mutation("progress"))
        .expect(2)
        .mount(&server)
        .await;

    stop_session_writes(&pool).await;
    let first = created("first");
    assert_eq!(route.deliver(&first, "first").await, 503);
    assert!(matches!(
        received.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(activity(&api).await, None);
    assert_eq!(persisted(&pool, "issue").await, None);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    resume_session_writes(&pool).await;
    for (payload, delivery, session) in [
        (first, "first", "first"),
        (created("replacement"), "replace", "replacement"),
    ] {
        assert_eq!(route.deliver(&payload, delivery).await, 200);
        assert!(
            matches!(received.try_recv().unwrap(), IssueNotification::SessionCreated { issue_id } if issue_id == "issue")
        );
        assert_eq!(persisted(&pool, "issue").await.as_deref(), Some(session));
        assert_eq!(activity(&api).await, Some(true));
    }

    drop(route);
    drop(api);
    pool.close().await;
    let restored = webhook_client(&server)
        .with_session_store(session_pool(&db).await)
        .await
        .unwrap();
    assert_eq!(activity(&restored).await, Some(true));
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
}

#[tokio::test]
async fn activity_distinguishes_absence_and_failure_and_recovers_after_timeout() {
    let server = MockServer::start().await;
    let db = tempfile::tempdir().unwrap();
    let api = client(&server)
        .with_session_store(session_pool(&db).await)
        .await
        .unwrap();
    assert_eq!(activity(&api).await, None);
    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(api.recover_session("issue", "session").await.unwrap());
    for (priority, response) in [
        (1, ResponseTemplate::new(503)),
        (
            2,
            accepted_mutation("progress").set_delay(Duration::from_secs(30)),
        ),
        (3, accepted_mutation("progress")),
    ] {
        progress("session")
            .respond_with(response)
            .with_priority(priority)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    assert_eq!(activity(&api).await, Some(false));
    let timed_out = tokio::time::timeout(Duration::from_secs(8), activity(&api))
        .await
        .expect("activity exceeded its operation timeout");
    assert_eq!(timed_out, Some(false));
    assert_eq!(activity(&api).await, Some(true));
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn publishes_the_supported_agent_activity_types() {
    let server = MockServer::start().await;
    let db = tempfile::tempdir().unwrap();
    let api = client(&server)
        .with_session_store(session_pool(&db).await)
        .await
        .unwrap();
    assert!(api.recover_session("issue", "session").await.unwrap());
    for (content, ephemeral, expected) in [
        (
            ActivityContent::Thought { body: "Reading" },
            true,
            json!({"ephemeral":true,"content":{"type":"thought","body":"Reading"}}),
        ),
        (
            ActivityContent::Action {
                action: "Inspect",
                parameter: "file",
                result: Some("Found"),
            },
            false,
            json!({"content":{"type":"action","action":"Inspect","parameter":"file","result":"Found"}}),
        ),
        (
            ActivityContent::Elicitation {
                body: "Please reply on the issue",
            },
            false,
            json!({"content":{"type":"elicitation","body":"Please reply on the issue"}}),
        ),
        (
            ActivityContent::Response { body: "Done" },
            false,
            json!({"content":{"type":"response","body":"Done"}}),
        ),
        (
            ActivityContent::Error { body: "Failed" },
            false,
            json!({"content":{"type":"error","body":"Failed"}}),
        ),
    ] {
        let mut expected = expected;
        expected["agentSessionId"] = json!("session");
        Mock::given(body_string_contains("mutation CreateActivity"))
            .and(body_partial_json(json!({"variables":{"input":expected}})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data":{"result":{"success":true,"node":{"id":"activity"}}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            api.issue_activity("issue", content, ephemeral).await,
            Some(true)
        );
    }
}
