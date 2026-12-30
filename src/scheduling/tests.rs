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
    store.acknowledge(&first, false).await.unwrap();
    let retry = store.claim().await.unwrap().unwrap();
    store.acknowledge(&first, true).await.unwrap();
    let running = store.delivery("issue").await.unwrap();
    assert_eq!((running.1.as_str(), running.2), ("Running", 1));
    store.acknowledge(&retry, false).await.unwrap();
    store.seed_delivery(task.clone(), 5).await;
    assert_eq!(store.exhausted_attempts("issue").await, 2);

    store.enqueue(|| vec![task], 2, true).await.unwrap();
    let next = store.claim().await.unwrap().unwrap();
    store.acknowledge(&first, true).await.unwrap();
    let (id, status, attempts) = store.delivery("issue").await.unwrap();
    assert_ne!(id, running.0);
    assert_eq!((status.as_str(), attempts), ("Running", 0));
    store.acknowledge(&next, true).await.unwrap();
}

#[tokio::test]
async fn opening_store_does_not_recover_running_work_or_reset_the_budget() {
    let (dir, store) = fixture().await;
    store.seed_delivery(Dispatch::new("issue".into()), 2).await;
    let first = store.claim().await.unwrap().unwrap();
    store.acknowledge(&first, false).await.unwrap();
    let _interrupted = store.claim().await.unwrap().unwrap();
    let running = store.delivery("issue").await.unwrap();
    store.close().await;

    let reopened = Store::open(&dir.path().join("state.db")).await.unwrap();
    assert_eq!(reopened.delivery("issue").await.unwrap(), running);
    assert!(reopened.claim().await.unwrap().is_none());
    reopened.recover_deliveries().await.unwrap();
    let recovered = reopened.claim().await.unwrap().unwrap();
    assert_eq!(reopened.delivery("issue").await.unwrap(), running);
    reopened.acknowledge(&recovered, false).await.unwrap();
    assert_eq!(reopened.exhausted_attempts("issue").await, 2);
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
        store.run_worker(1, |_| async { Ok(()) }),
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
    store.acknowledge(&claim, true).await.unwrap();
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
            Ok(())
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
