//! Exercise the engine's checkpoints around Sandbox REST mutations. No guest
//! commands can run through this socket.
use super::*;
use axum::{
    Router,
    body::Bytes,
    http::StatusCode,
    routing::{get, post},
};

async fn sandbox_engine(f: &Fixture, router: Router) -> Engine {
    let socket = f._dir.path().join("sandbox.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut engine = f.start().await;
    let mut cfg = f.cfg.clone();
    cfg.github.private_key =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/github-app-test.pem");
    engine.git =
        Git::for_sandbox(&cfg, crate::agent::sandbox::Sandbox::new(&socket).unwrap()).unwrap();
    engine
}

#[tokio::test]
async fn lost_sandbox_creation_and_start_responses_recover_one_worker_identity() {
    #[derive(Default)]
    struct Worker {
        name: Option<String>,
        creates: u32,
        starts: u32,
    }
    let worker = Arc::new(Mutex::new(Worker::default()));
    let list = worker.clone();
    let create = worker.clone();
    let inspect = worker.clone();
    let start = worker.clone();
    let router = Router::new()
        .route(
            "/v0/sandboxes",
            get(move || async move {
                let state = list.lock().unwrap();
                let items = state
                    .name
                    .iter()
                    .map(|name| {
                        json!({
                            "id": "saved", "display_name": name, "status": "stopped"
                        })
                    })
                    .collect::<Vec<_>>();
                json!({"items": items}).to_string()
            })
            .post(move |body: Bytes| async move {
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let mut state = create.lock().unwrap();
                state.creates += 1;
                state.name = Some(body["display_name"].as_str().unwrap().into());
                StatusCode::SERVICE_UNAVAILABLE
            }),
        )
        .route(
            "/v0/sandboxes/saved",
            get(move || async move {
                let state = inspect.lock().unwrap();
                json!({"id":"saved", "display_name":state.name,
                    "status": if state.starts == 0 { "stopped" } else { "running" }
                })
                .to_string()
            }),
        )
        .route(
            "/v0/sandboxes/saved/start",
            post(move || async move {
                start.lock().unwrap().starts += 1;
                StatusCode::SERVICE_UNAVAILABLE
            }),
        )
        .route(
            "/v0/sandboxes/saved/exec",
            post(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        );
    let f = Fixture::new().await;
    let mut engine = sandbox_engine(&f, router).await;
    let guest = engine.git.clone();
    engine.route(f.issue_event()).await.unwrap();
    for saved in [None, None, Some("saved")] {
        let error = f.deliver(&engine).await.unwrap_err();
        assert!(
            matches!(error.downcast_ref::<Fault>(), Some(Fault::Retry(..))),
            "{error:#}"
        );
        let job = f.job().await;
        assert_eq!(job.phase, Phase::Developing);
        assert_eq!(job.work.sandbox.as_deref(), saved);
        assert!(job.attempt.is_none());
        drop(engine);
        engine = f.start().await;
        engine.git = guest.clone();
    }
    let state = worker.lock().unwrap();
    assert_eq!((state.creates, state.starts), (1, 1));
    assert!(f.scenario().attempt_ids.is_empty());
}

struct ParkingWorker {
    running: bool,
    stop_requests: usize,
}

fn parking_fixture(name: String) -> (Router, Arc<Mutex<ParkingWorker>>) {
    let worker = Arc::new(Mutex::new(ParkingWorker {
        running: true,
        stop_requests: 0,
    }));
    let inspect = worker.clone();
    let stop = worker.clone();
    let router = Router::new()
        .route(
            "/v0/sandboxes/saved",
            get(move || async move {
                let status = if inspect.lock().unwrap().running {
                    "running"
                } else {
                    "stopped"
                };
                json!({"id": "saved", "display_name": name, "status": status}).to_string()
            }),
        )
        .route(
            "/v0/sandboxes/saved/stop",
            post(move || async move {
                let mut worker = stop.lock().unwrap();
                worker.stop_requests += 1;
                if worker.stop_requests == 1 {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    worker.running = false;
                    StatusCode::NO_CONTENT
                }
            }),
        );
    (router, worker)
}

#[tokio::test]
async fn a_parking_outage_does_not_discard_a_blocked_outcome() {
    let mut f = Fixture::new().await;
    let engine = f.start().await;
    let mut candidate = f.start_cycle(&engine, Phase::Publishing).await;
    let attempts = f.scenario().attempt_ids.clone();
    let (router, worker) = parking_fixture(
        engine
            .git
            .worker_name(&candidate.work, &engine.deployment)
            .unwrap(),
    );
    candidate.work.sandbox = Some("saved".into());
    f.store.save(&candidate).await.unwrap();
    drop(engine);
    // The old checkpoint's repository mapping can no longer be used.
    let original_remote = std::mem::replace(
        &mut f.cfg.repositories[0].github_repo,
        "example/new-repository".into(),
    );
    let engine = sandbox_engine(&f, router).await;
    let error = f.deliver(&engine).await.unwrap_err();
    assert!(
        matches!(error.downcast_ref::<Fault>(), Some(Fault::Retry(..))),
        "{error:#}"
    );
    let interrupted = f.job().await;
    {
        let worker = worker.lock().unwrap();
        assert_eq!(worker.stop_requests, 1);
        assert!(worker.running);
    }
    assert!(candidate.work.path.exists());
    assert_eq!(f.scenario().publishes, 0);

    let guest = engine.git.clone();
    drop(engine);
    f.cfg.repositories[0].github_repo = original_remote;
    let mut engine = f.start().await;
    engine.git = guest;
    f.scenario().fail_activity = Some("repository mapping changed");
    let error = f.deliver(&engine).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Fault>(),
        Some(Fault::Retry(..))
    ));
    let parked = f.job().await;
    assert_eq!(parked.phase, Phase::Blocked);
    assert_eq!(
        parked.pending.as_ref().unwrap().marker,
        interrupted.pending.as_ref().unwrap().marker
    );
    assert_eq!(f.scenario().issue.state, state("Blocked"));

    f.deliver(&engine).await.unwrap();
    let blocked = f.job().await;
    {
        let worker = worker.lock().unwrap();
        assert_eq!(worker.stop_requests, 2);
        assert!(!worker.running);
    }
    assert_eq!(f.scenario().attempt_ids, attempts);
    assert_eq!(f.scenario().publishes, 0);
    assert!(!blocked.published_attempt && blocked.pr.is_none());
    let upstream = Path::new(&f.cfg.repositories[0].clone_url);
    let branch = format!("refs/heads/{}", candidate.work.branch);
    assert!(
        git(
            upstream,
            &["for-each-ref", "--format=%(objectname)", &branch]
        )
        .is_empty()
    );
    assert_eq!(blocked.phase, Phase::Blocked);
    assert_eq!(blocked.session, candidate.session);
    assert_eq!(blocked.reviewer_thread, candidate.reviewer_thread);
    assert_eq!(blocked.work.sandbox, candidate.work.sandbox);
    assert_eq!(blocked.work.path, candidate.work.path);
    assert!(blocked.pending.is_none() && blocked.desired.is_none());
    assert_eq!(f.scenario().issue.state, state("Blocked"));
    assert_eq!(
        f.scenario()
            .comments
            .iter()
            .filter(|c| c.body.contains("Human input required"))
            .count(),
        1
    );
    assert_eq!(
        interrupted.phase,
        Phase::Blocked,
        "parking failure left the job eligible for publication after restart"
    );
    assert!(interrupted.pending.is_some());
}

#[tokio::test]
async fn a_stopped_checkpoint_retries_parking_after_restart() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let mut candidate = f.start_cycle(&engine, Phase::Publishing).await;
    let (router, worker) = parking_fixture(
        engine
            .git
            .worker_name(&candidate.work, &engine.deployment)
            .unwrap(),
    );
    candidate.work.sandbox = Some("saved".into());
    f.store.save(&candidate).await.unwrap();
    drop(engine);

    let engine = sandbox_engine(&f, router).await;
    engine
        .route(IssueNotification::StopRequested {
            issue_id: candidate.issue.id.clone(),
        })
        .await
        .unwrap();
    let error = f.deliver(&engine).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Fault>(),
        Some(Fault::Retry(..))
    ));
    let stopped = f.job().await;
    assert_eq!(stopped.phase, Phase::Cancelled);
    assert!(stopped.pending.is_some());
    assert!(worker.lock().unwrap().running);

    let guest = engine.git.clone();
    drop(engine);
    let mut engine = f.start().await;
    engine.git = guest;
    f.deliver(&engine).await.unwrap();
    engine.route(f.issue_event()).await.unwrap();
    f.deliver(&engine).await.unwrap();
    let stopped = f.job().await;
    assert_eq!(stopped.phase, Phase::Cancelled);
    assert!(stopped.pending.is_none());
    assert_eq!(stopped.work.sandbox, candidate.work.sandbox);
    assert_eq!(stopped.work.path, candidate.work.path);
    assert_eq!(stopped.session, candidate.session);
    assert_eq!(f.scenario().attempt_ids.len(), 1);
    assert_eq!(f.scenario().publishes, 0);
    let worker = worker.lock().unwrap();
    assert_eq!(worker.stop_requests, 2);
    assert!(!worker.running);
}
