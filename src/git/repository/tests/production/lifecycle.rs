use super::*;
use axum::http::HeaderMap;

const RESOURCE: &str = "/v0/sandboxes/saved";

#[tokio::test]
async fn provisioning_recovers_lost_creation_and_failed_start_across_controllers_then_stops() {
    let (tmp, fixture, repo) = bare_fixture();
    let state = Arc::new(Mutex::new(None::<(String, &'static str)>));
    let list = state.clone();
    let create = state.clone();
    let inspect = state.clone();
    let start = state.clone();
    let stop = state.clone();
    let starts = Arc::new(AtomicUsize::new(0));
    let tries = starts.clone();
    let stop_count = Arc::new(AtomicUsize::new(0));
    let stop_tries = stop_count.clone();
    let router = Router::new()
        .route(
            "/v0/sandboxes",
            get(move |uri: Uri| {
                let list = list.clone();
                async move {
                    let state = list.lock().unwrap();
                    let items = state
                        .iter()
                        .map(|(name, status)| {
                            let url =
                                reqwest::Url::parse(&format!("http://localhost{uri}")).unwrap();
                            assert!(url.query_pairs().any(|(key, value)| key == "filter"
                                && value == format!("display_name={name}")));
                            json!({"id":"saved","display_name":name,"status":status})
                        })
                        .collect::<Vec<_>>();
                    json!({"sandboxes":items}).to_string()
                }
            })
            .post(move |headers: HeaderMap, bytes: Bytes| {
                let create = create.clone();
                async move {
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    let name = body["display_name"].as_str().unwrap();
                    assert_eq!(headers["idempotency-key"], format!("looma-create-{name}"));
                    assert!(!headers.contains_key("authorization"));
                    let mut state = create.lock().unwrap();
                    assert!(state.is_none(), "duplicate sandbox creation");
                    *state = Some((name.into(), "stopped"));
                    StatusCode::SERVICE_UNAVAILABLE
                }
            }),
        )
        .route(
            RESOURCE,
            get(move || {
                let inspect = inspect.clone();
                async move {
                    let state = inspect.lock().unwrap();
                    let (name, status) = state.as_ref().unwrap();
                    json!({"id":"saved","display_name":name,"status":status}).to_string()
                }
            }),
        )
        .route(
            "/v0/sandboxes/saved/start",
            post(move || {
                let start = start.clone();
                let attempt = tries.fetch_add(1, Ordering::Relaxed);
                async move {
                    if attempt == 0 {
                        return StatusCode::SERVICE_UNAVAILABLE;
                    }
                    start.lock().unwrap().as_mut().unwrap().1 = "running";
                    StatusCode::NO_CONTENT
                }
            }),
        )
        .route(
            "/v0/sandboxes/saved/stop",
            post(move || {
                let stop = stop.clone();
                let attempt = stop_tries.fetch_add(1, Ordering::Relaxed);
                async move {
                    if attempt == 0 {
                        return StatusCode::SERVICE_UNAVAILABLE;
                    }
                    stop.lock().unwrap().as_mut().unwrap().1 = "stopped";
                    StatusCode::NO_CONTENT
                }
            }),
        );
    let socket = daemon(&tmp, router);
    let controller = sandbox_git(fixture.clone(), &repo, socket.clone());
    let mut work = controller.work(&repo, "issue", "TEST-1");
    assert!(matches!(
        controller.provision(&repo, &mut work, "deployment").await,
        Err(Fault::Retry(..))
    ));
    assert!(work.sandbox.is_none());
    assert!(work.path.join("objects").is_dir());
    drop(controller);
    let controller = sandbox_git(fixture, &repo, socket);
    let mut work = controller.work(&repo, "issue", "TEST-1");
    assert!(matches!(
        controller.provision(&repo, &mut work, "deployment").await,
        Err(Fault::Retry(..))
    ));
    assert_eq!(work.sandbox.as_deref(), Some("saved"));
    let mut restored: Work = serde_json::from_slice(&serde_json::to_vec(&work).unwrap()).unwrap();
    controller
        .provision(&repo, &mut restored, "deployment")
        .await
        .unwrap();
    controller
        .provision(&repo, &mut restored, "deployment")
        .await
        .unwrap();
    assert_eq!(restored.sandbox, work.sandbox);
    assert_eq!(starts.load(Ordering::Relaxed), 2);
    assert!(matches!(
        controller.stop(&restored, "deployment").await,
        Err(Fault::Retry(..))
    ));
    assert_eq!(state.lock().unwrap().as_ref().unwrap().1, "running");
    controller.stop(&restored, "deployment").await.unwrap();
    controller.stop(&restored, "deployment").await.unwrap();
    assert_eq!(stop_count.load(Ordering::Relaxed), 2);
    assert_eq!(state.lock().unwrap().as_ref().unwrap().1, "stopped");
    assert!(restored.path.exists());
}

#[tokio::test]
async fn cleanup_preserves_unverified_work_and_recovers_an_uncertain_deletion() {
    let (tmp, fixture, repo) = bare_fixture();
    let live = Arc::new(Mutex::new(Some("different-sandbox".to_owned())));
    let inspect = live.clone();
    let remove = live.clone();
    let deletes = Arc::new(AtomicUsize::new(0));
    let attempts = deletes.clone();
    let router = Router::new().route(
        RESOURCE,
        get(move || {
            let inspect = inspect.clone();
            async move {
                let state = inspect.lock().unwrap();
                match &*state {
                    Some(name) => json!({"id":"saved","display_name":name,"status":"stopped"})
                        .to_string()
                        .into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        })
        .delete(move |headers: HeaderMap| {
            let remove = remove.clone();
            let attempt = attempts.fetch_add(1, Ordering::Relaxed);
            async move {
                assert_eq!(headers["idempotency-key"], "saved");
                if attempt == 1 {
                    *remove.lock().unwrap() = None;
                }
                StatusCode::SERVICE_UNAVAILABLE
            }
        }),
    );
    let controller = sandbox_git(fixture, &repo, daemon(&tmp, router));
    let work = worker(&controller, &repo);
    fs::create_dir(&work.path).unwrap();
    let saved = work.path.join("keep");
    fs::write(&saved, "existing work").unwrap();
    let bad_path = Work {
        path: tmp.path().join("upstream"),
        ..work.clone()
    };
    assert!(matches!(
        controller.cleanup(&repo, &bad_path, "deployment").await,
        Err(Fault::Block(_))
    ));
    assert!(matches!(
        controller.cleanup(&repo, &work, "deployment").await,
        Err(Fault::Block(_))
    ));
    assert_eq!(deletes.load(Ordering::Relaxed), 0);
    let (_, stem) = job_branch_parts(&work.branch).unwrap();
    *live.lock().unwrap() = Some(format!(
        "looma-{}",
        &crate::config::hash(format!("deployment/{stem}"))[..48]
    ));
    for exists in [true, false] {
        assert!(matches!(
            controller.cleanup(&repo, &work, "deployment").await,
            Err(Fault::Retry(..))
        ));
        assert_eq!(live.lock().unwrap().is_some(), exists);
        assert_eq!(fs::read_to_string(&saved).unwrap(), "existing work");
    }
    fs::create_dir(work.path.join(".git")).unwrap();
    assert!(matches!(
        controller.cleanup(&repo, &work, "deployment").await,
        Err(Fault::Block(_))
    ));
    assert_eq!(fs::read_to_string(&saved).unwrap(), "existing work");
    fs::remove_dir(work.path.join(".git")).unwrap();
    controller
        .cleanup(&repo, &work, "deployment")
        .await
        .unwrap();
    controller
        .cleanup(&repo, &work, "deployment")
        .await
        .unwrap();
    assert!(!work.path.exists());
    assert_eq!(deletes.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn missing_saved_worker_survives_daemon_restart_without_substitution() {
    let (tmp, fixture, repo) = bare_fixture();
    let mut work = fixture.work(&repo, "issue", "TEST-1");
    let name = fixture.worker_name(&work, "deployment").unwrap();
    work.sandbox = Some("saved".into());
    let reads = Arc::new(AtomicUsize::new(0));
    let router = Router::new().route(
        RESOURCE,
        get(move || {
            let read = reads.fetch_add(1, Ordering::Relaxed);
            let name = name.clone();
            async move {
                match read {
                    0..=4 | 6 => (StatusCode::NOT_FOUND, String::new()),
                    5 => (
                        StatusCode::OK,
                        json!({"id":"saved","display_name":"unrelated","status":"running"})
                            .to_string(),
                    ),
                    7 => (
                        StatusCode::OK,
                        json!({"id":"saved","display_name":name,"status":"creating"}).to_string(),
                    ),
                    _ => (
                        StatusCode::OK,
                        json!({"id":"saved","display_name":name,"status":"running"}).to_string(),
                    ),
                }
            }
        }),
    );
    let controller = sandbox_git(fixture, &repo, daemon(&tmp, router));
    for hint in ["missing on inspection", "unexpected worker name"] {
        let error = controller
            .provision(&repo, &mut work, "deployment")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(hint) && error.contains("start saved sandbox saved"),
            "{error}"
        );
        assert_eq!(work.sandbox.as_deref(), Some("saved"));
    }
    controller
        .provision(&repo, &mut work, "deployment")
        .await
        .unwrap();
    assert_eq!(work.sandbox.as_deref(), Some("saved"));
}
