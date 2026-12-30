//! Exercise the durable queue independently of workflow decisions.
use super::*;
use crate::engine::tracker::Issue;
use std::sync::Mutex;
use tokio::time::{sleep, timeout};

async fn fixture() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("state.db")).await.unwrap();
    (dir, store)
}

#[tokio::test]
async fn concurrent_claims_have_one_owner_and_stale_acks_cannot_change_it() {
    let (_dir, store) = fixture().await;
    let task = Dispatch::new("issue".into());
    store.seed_delivery(task.clone(), 2).await;
    let (a, b) = tokio::join!(store.claim(), store.claim());
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a.is_some(), b.is_some());
    let first = a.or(b).unwrap();
    store.acknowledge(&first, Outcome::Failed).await.unwrap();
    let retry = store.claim().await.unwrap().unwrap();
    store.acknowledge(&first, Outcome::Completed).await.unwrap();
    let running = store.delivery("issue").await.unwrap();
    assert_eq!((running.1.as_str(), running.2), ("Running", 1));
    store.acknowledge(&retry, Outcome::Failed).await.unwrap();
    store.seed_delivery(task.clone(), 5).await;
    assert_eq!(store.exhausted_attempts("issue").await, 2);

    store
        .enqueue(|| vec![(order(&Issue::default(), true), task)], 2, true)
        .await
        .unwrap();
    let next = store.claim().await.unwrap().unwrap();
    store.acknowledge(&first, Outcome::Completed).await.unwrap();
    let (id, status, attempts) = store.delivery("issue").await.unwrap();
    assert_ne!(id, running.0);
    assert_eq!((status.as_str(), attempts), ("Running", 0));
    store.acknowledge(&next, Outcome::Completed).await.unwrap();
}

#[tokio::test]
async fn opening_store_does_not_recover_running_work_or_reset_the_budget() {
    let (dir, store) = fixture().await;
    store.seed_delivery(Dispatch::new("issue".into()), 2).await;
    let first = store.claim().await.unwrap().unwrap();
    store.acknowledge(&first, Outcome::Failed).await.unwrap();
    let _interrupted = store.claim().await.unwrap().unwrap();
    let running = store.delivery("issue").await.unwrap();
    store.close().await;

    let reopened = Store::open(&dir.path().join("state.db")).await.unwrap();
    assert_eq!(reopened.delivery("issue").await.unwrap(), running);
    assert!(reopened.claim().await.unwrap().is_none());
    reopened.recover_deliveries().await.unwrap();
    let recovered = reopened.claim().await.unwrap().unwrap();
    assert_eq!(reopened.delivery("issue").await.unwrap(), running);
    reopened
        .acknowledge(&recovered, Outcome::Failed)
        .await
        .unwrap();
    assert_eq!(reopened.exhausted_attempts("issue").await, 2);
}

#[tokio::test]
async fn cooldown_after_claim_preserves_the_last_attempt() {
    let (_dir, store) = fixture().await;
    store.seed_delivery(Dispatch::new("issue".into()), 2).await;
    let first = store.claim().await.unwrap().unwrap();
    store.acknowledge(&first, Outcome::Failed).await.unwrap();
    let pending = store.delivery("issue").await.unwrap();
    let last = store.claim().await.unwrap().unwrap();
    store.defer("control", now() + 60).await.unwrap();
    store.acknowledge(&last, Outcome::Deferred).await.unwrap();
    assert_eq!(store.delivery("issue").await.unwrap(), pending);
    store.expire_control().await;
    let retry = store.claim().await.unwrap().unwrap();
    store.acknowledge(&retry, Outcome::Failed).await.unwrap();
    assert_eq!(store.exhausted_attempts("issue").await, 2);
}

#[tokio::test]
async fn independently_enqueued_rows_keep_the_full_issue_order_after_reopen() {
    let (dir, store) = fixture().await;
    for (id, priority, known, created) in [
        ("unset", 0, true, "1"),
        ("b", 1, false, "2"),
        ("a", 1, false, "2"),
        ("c", 1, false, "1"),
        ("resumed", 1, true, "3"),
        ("low", 4, true, "1"),
    ] {
        let issue = Issue {
            id: id.into(),
            priority,
            created: created.into(),
            ..Issue::default()
        };
        let signals = Mutex::new(Signals::default());
        signals.lock().unwrap().wake(&issue, known);
        store
            .schedule(&signals, None::<std::iter::Empty<Issue>>, 0)
            .await
            .unwrap();
    }
    store.close().await;
    let reopened = Store::open(&dir.path().join("state.db")).await.unwrap();
    for expected in ["resumed", "c", "a", "b", "low", "unset"] {
        let claim = reopened.claim().await.unwrap().unwrap();
        assert_eq!(claim.task.issue, expected);
        reopened
            .acknowledge(&claim, Outcome::Completed)
            .await
            .unwrap();
    }
    assert!(reopened.claim().await.unwrap().is_none());
}

#[tokio::test]
async fn enqueue_between_empty_claim_and_wait_keeps_a_notification() {
    let (_dir, store) = fixture().await;
    assert!(store.claim().await.unwrap().is_none());
    store
        .clone()
        .seed_delivery(Dispatch::new("issue".into()), 1)
        .await;
    timeout(Duration::from_secs(1), store.ready.notified())
        .await
        .unwrap();
    assert_eq!(store.claim().await.unwrap().unwrap().task.issue, "issue");
}

#[tokio::test]
async fn failed_acknowledgement_stops_worker_and_leaves_claim_recoverable() {
    let (_dir, store) = fixture().await;
    store.seed_delivery(Dispatch::new("issue".into()), 1).await;
    query(
        "CREATE TRIGGER reject_ack BEFORE UPDATE OF attempts ON deliveries
           BEGIN SELECT RAISE(ABORT, 'ack failed'); END",
    )
    .execute(&store.pool)
    .await
    .unwrap();
    let result = timeout(
        Duration::from_secs(3),
        store.run_worker(1, |_| async { Ok(Outcome::Completed) }),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(result.root_cause().to_string().contains("ack failed"));
    let (_, status, attempts) = store.delivery("issue").await.unwrap();
    assert_eq!((status.as_str(), attempts), ("Running", 0));
    query("DROP TRIGGER reject_ack")
        .execute(&store.pool)
        .await
        .unwrap();
    store.recover_deliveries().await.unwrap();
    let claim = store.claim().await.unwrap().unwrap();
    store.acknowledge(&claim, Outcome::Completed).await.unwrap();
    assert_eq!(store.delivery("issue").await.unwrap().1, "Completed");
}

#[tokio::test]
async fn panicking_handler_releases_capacity_and_restores_pending_input() {
    let (_dir, store) = fixture().await;
    let signals = Arc::new(Mutex::new(Signals::default()));
    let issue = Issue {
        id: "issue".into(),
        ..Issue::default()
    };
    signals.lock().unwrap().wake(&issue, false).session_created = true;
    store
        .schedule(&signals, None::<std::iter::Empty<Issue>>, 1)
        .await
        .unwrap();
    let worker = store.run_worker(1, {
        let signals = signals.clone();
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        move |task| async move {
            let mut active = Signals::start(&signals, &task).unwrap();
            active.wake = signals.lock().unwrap().pending.remove(&task.issue);
            if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                panic!("injected handler failure");
            }
            assert!(active.wake.take().unwrap().session_created);
            Ok(Outcome::Completed)
        }
    });
    tokio::select! {
        result = worker => panic!("worker exited: {result:?}"),
        _ = async {
            loop {
                let (_, status, attempts) = store.delivery("issue").await.unwrap();
                if status == "Completed" {
                    assert_eq!(attempts, 2);
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        } => {}
        _ = sleep(Duration::from_secs(3)) => panic!("retry did not complete"),
    }
    let state = signals.lock().unwrap();
    assert!(state.active.is_empty() && state.pending.is_empty());
}

#[tokio::test]
async fn upgrade_from_0009_preserves_controller_state_and_starts_with_an_empty_queue() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.db");
    let old = Store::database_at(&db, 9).await;
    // Include the old queue and a pending job that has no checkpoint.
    sqlx::raw_sql(
        r#"CREATE TABLE _apalis_migrations AS SELECT * FROM _sqlx_migrations WHERE 0;
         CREATE TABLE Workers(id TEXT PRIMARY KEY, worker_type TEXT, storage_name TEXT,
                              layers TEXT, last_seen INTEGER, started_at INTEGER);
         CREATE TABLE Jobs(id TEXT PRIMARY KEY, job BLOB, job_type TEXT, status TEXT,
                           attempts INTEGER, max_attempts INTEGER, run_at INTEGER, last_result TEXT,
                           lock_at INTEGER, lock_by TEXT REFERENCES Workers(id), done_at INTEGER,
                           priority INTEGER, metadata TEXT, idempotency_key TEXT,
                           UNIQUE(job_type, idempotency_key));
         INSERT INTO Jobs(id,job,job_type,status,idempotency_key)
            VALUES('old',CAST('{"issue":"queued"}' AS BLOB),'looma-issues-v3','Pending','queued');
         INSERT INTO controller VALUES(1,'deployment');
         INSERT INTO linear_sessions VALUES('issue','session');
         INSERT INTO cooldowns VALUES('control',unixepoch()+3600);"#,
    )
    .execute(&old)
    .await
    .unwrap();
    let until: i64 = query_scalar("SELECT until FROM cooldowns")
        .fetch_one(&old)
        .await
        .unwrap();
    let config = crate::config::Config::parse(include_str!("../../looma.example.toml")).unwrap();
    let job = Job::new(
        Issue {
            id: "issue".into(),
            ..Issue::default()
        },
        &config.repositories[0],
        crate::git::Work {
            sandbox: Some("sandbox".into()),
            path: "checkout".into(),
            branch: "branch".into(),
        },
    );
    let data = serde_json::to_value(&job).unwrap();
    query("INSERT INTO checkpoints VALUES('issue',?)")
        .bind(data.to_string())
        .execute(&old)
        .await
        .unwrap();
    let tables: i64 = query_scalar("SELECT count(*) FROM sqlite_master WHERE name='deliveries'")
        .fetch_one(&old)
        .await
        .unwrap();
    assert_eq!(tables, 0);
    old.close().await;

    let store = Store::open(&db).await.unwrap();
    assert_eq!(store.deployment().await.unwrap(), "deployment");
    assert_eq!(
        store.stored_session("issue").await.unwrap().as_deref(),
        Some("session")
    );
    assert_eq!(store.cooldown("control").await.unwrap(), Some(until));
    let saved = store.checkpoint("issue").await.unwrap().unwrap();
    assert_eq!(serde_json::to_value(saved).unwrap(), data);
    let count: i64 = query_scalar("SELECT count(*) FROM deliveries")
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let legacy: String = query_scalar("SELECT status FROM Jobs WHERE id='old'")
        .fetch_one(&store.pool)
        .await
        .unwrap();
    assert_eq!(legacy, "Pending");
}
