//! Controller operations use the production Guest path and an offline Sandboxes socket.
use super::*;
use axum::{
    Router,
    body::Bytes,
    http::{StatusCode, Uri},
    response::IntoResponse,
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

mod lifecycle;
mod publication;

const SOCKET: &str = "offline-sandbox.sock";
const EXEC: &str = "/v0/sandboxes/saved/exec";
const FILE: &str = "/v0/sandboxes/saved/files/content";
const WORKER_FS: &str = "/home/agent/workspace";

fn daemon(tmp: &TempDir, router: Router) -> crate::agent::sandbox::Sandbox {
    let socket = tmp.path().join(SOCKET);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    // Each #[tokio::test] owns the runtime and drops the server on teardown.
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    crate::agent::sandbox::Sandbox::new(&socket).unwrap()
}

fn worker(controller: &Git, repo: &Repo) -> Work {
    let mut work = controller.work(repo, "issue", "TEST-1");
    work.sandbox = Some("saved".into());
    work
}

fn commit(path: &Path, name: &str, body: &str) -> String {
    let file = path.join(name);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, body).unwrap();
    git(path, &["add", "--", name]);
    git(path, &["commit", "-m", name]);
    git(path, &["rev-parse", "HEAD"])
}

fn exec(exit: i32, stdout: &str) -> String {
    json!({"exit_code":exit,"stdout":STANDARD.encode(stdout),"stderr":"","incomplete":false})
        .to_string()
}

fn transfer_path(uri: &Uri) -> String {
    reqwest::Url::parse(&format!("http://localhost{uri}"))
        .unwrap()
        .query_pairs()
        .find(|(name, _)| name == "path")
        .unwrap()
        .1
        .into_owned()
}

fn uploaded_ref(tmp: &Path, bytes: &Bytes, reference: &str) -> String {
    let mut bundle = tempfile::NamedTempFile::new_in(tmp).unwrap();
    std::io::Write::write_all(&mut bundle, bytes).unwrap();
    let result = git(
        tmp,
        &[
            "bundle",
            "list-heads",
            bundle.path().to_str().unwrap(),
            reference,
        ],
    );
    let (sha, name) = result.split_once(' ').unwrap();
    assert_eq!(name, reference);
    sha.into()
}

#[tokio::test]
async fn prepare_retries_fetch_upload_and_interrupted_initialization_then_refreshes_base() {
    let (tmp, fixture, mut repo) = bare_fixture();
    let source = tmp.path().join("upstream");
    let remote = Path::new(&repo.clone_url).to_path_buf();
    let base = git(&remote, &["rev-parse", "main"]);
    let state = Arc::new(Mutex::new((None::<String>, None::<String>, 0)));
    let attempts = Arc::new(AtomicUsize::new(0));
    let uploads = attempts.clone();
    let upload = state.clone();
    let root = tmp.path().to_path_buf();
    let shell = state.clone();
    let router = Router::new()
        .route(
            FILE,
            axum::routing::put(move |uri: Uri, data: Bytes| {
                let upload = upload.clone();
                let root = root.clone();
                let attempt = uploads.fetch_add(1, Ordering::Relaxed);
                async move {
                    assert_eq!(
                        transfer_path(&uri),
                        format!("{WORKER_FS}/.looma-base.bundle")
                    );
                    let head = uploaded_ref(&root, &data, "refs/heads/looma-base");
                    if attempt == 0 {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    upload.lock().unwrap().1 = Some(head);
                    json!({"size_bytes":data.len()}).to_string().into_response()
                }
            }),
        )
        .route(
            EXEC,
            post(move |body: Bytes| {
                let state = shell.clone();
                async move {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert!(body.get("working_dir").is_none());
                    let args = body["cmd"].as_array().unwrap();
                    assert_eq!(args[5], crate::agent::sandbox::CHECKOUT);
                    let mut state = state.lock().unwrap();
                    if args.len() == 6 {
                        exec(0, state.0.as_deref().unwrap_or(""))
                    } else {
                        assert_eq!(args[6], format!("{WORKER_FS}/.looma-base.bundle"));
                        assert!(args[7].as_str().unwrap().starts_with("looma/"));
                        state.2 += 1;
                        if state.2 == 1 {
                            return exec(1, "");
                        }
                        state.0 = state.1.take();
                        exec(0, "")
                    }
                }
            }),
        );
    let controller = sandbox_git(fixture, &repo, daemon(&tmp, router));
    let work = worker(&controller, &repo);
    let invalid = Work {
        path: tmp.path().join("upstream"),
        ..work.clone()
    };
    assert!(matches!(
        controller.prepare(&repo, &invalid).await,
        Err(Fault::Block(_))
    ));
    repo.base_branch = "missing".into();
    assert!(controller.prepare(&repo, &work).await.is_err());
    assert_eq!(attempts.load(Ordering::Relaxed), 0);
    repo.base_branch = "main".into();
    assert!(matches!(
        controller.prepare(&repo, &work).await,
        Err(Fault::Retry(..))
    ));
    assert!(matches!(
        controller.prepare(&repo, &work).await,
        Err(Fault::Block(_))
    ));
    assert!(state.lock().unwrap().0.is_none());
    controller.prepare(&repo, &work).await.unwrap();
    controller.prepare(&repo, &work).await.unwrap();
    assert_eq!(state.lock().unwrap().0.as_deref(), Some(base.as_str()));
    assert_eq!(attempts.load(Ordering::Relaxed), 3);
    let advanced = commit(&source, "base-change", "new base");
    git(&source, &["push", &repo.clone_url, "main"]);
    controller.prepare(&repo, &work).await.unwrap();
    assert_eq!(state.lock().unwrap().0.as_deref(), Some(advanced.as_str()));
    assert_eq!(attempts.load(Ordering::Relaxed), 4);
    assert_eq!(
        git(&work.path, &["rev-parse", "refs/heads/looma-base"]),
        advanced
    );
    assert!(!work.path.join(".git").exists());
    assert!(!work.path.join("initial").exists());
}

fn candidate_pack(tmp: &TempDir, source: &Path, head: &str, base: &str) -> Vec<u8> {
    let inputs = tempfile::NamedTempFile::new_in(tmp).unwrap();
    fs::write(inputs.path(), format!("{head}\n^{base}\n")).unwrap();
    let out = git_command(source)
        .args(["pack-objects", "--stdout", "--revs", "--thin"])
        .stdin(Stdio::from(inputs.reopen().unwrap()))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    out.stdout
}

#[tokio::test]
async fn candidate_retries_transfer_and_imports_the_same_validated_objects() {
    let (tmp, fixture, repo) = bare_fixture();
    let source = tmp.path().join("upstream");
    let base = git(&source, &["rev-parse", "HEAD"]);
    let head = commit(&source, "feature", "candidate contents\n");
    let pack = Arc::new(candidate_pack(&tmp, &source, &head, &base));
    assert!(pack.starts_with(b"PACK"));
    let attempts = Arc::new(AtomicUsize::new(0));
    let downloads = attempts.clone();
    let mode_calls = Arc::new(Mutex::new(Vec::new()));
    let modes = mode_calls.clone();
    let candidate = head.clone();
    let checkout_base = base.clone();
    let packs = Arc::new(AtomicUsize::new(0));
    let requested = packs.clone();
    let router = Router::new()
        .route(
            EXEC,
            post(move |body: Bytes| {
                let modes = modes.clone();
                let sha = candidate.clone();
                let base = checkout_base.clone();
                let requested = requested.clone();
                async move {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let args = body["cmd"].as_array().unwrap();
                    if args.len() == 6 {
                        return exec(0, &base);
                    }
                    assert_eq!(body["working_dir"], crate::agent::sandbox::CHECKOUT);
                    if args.len() == 8 {
                        assert_eq!(args[5], sha);
                        assert_eq!(args[6], base);
                        assert_eq!(args[7], format!("{WORKER_FS}/.looma-candidate.pack"));
                        requested.fetch_add(1, Ordering::Relaxed);
                        return exec(0, "");
                    }
                    let mode = args[6].as_str().unwrap();
                    let mut modes = modes.lock().unwrap();
                    let dirty = modes.iter().all(|request| request != "commit");
                    modes.push(mode.to_owned());
                    if mode == "verify" && dirty {
                        exec(1, "")
                    } else {
                        exec(0, &sha)
                    }
                }
            }),
        )
        .route(
            FILE,
            get(move |uri: Uri| {
                let bytes = pack.clone();
                let attempt = downloads.fetch_add(1, Ordering::Relaxed);
                async move {
                    assert_eq!(
                        transfer_path(&uri),
                        format!("{WORKER_FS}/.looma-candidate.pack")
                    );
                    match attempt {
                        0 => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        1 => bytes[..8].to_vec().into_response(),
                        _ => bytes.to_vec().into_response(),
                    }
                }
            }),
        );
    let controller = sandbox_git(fixture, &repo, daemon(&tmp, router));
    let work = worker(&controller, &repo);
    assert!(matches!(
        controller.candidate(&repo, &work, false).await,
        Err(Fault::Block(_))
    ));
    assert_eq!(attempts.load(Ordering::Relaxed), 0);
    assert!(matches!(
        controller.candidate(&repo, &work, true).await,
        Err(Fault::Retry(..))
    ));
    assert!(
        controller
            .rev(&work.path, &format!("{head}^{{commit}}"))
            .await
            .is_err()
    );
    assert!(
        controller.candidate(&repo, &work, true).await.is_err(),
        "truncated pack was accepted"
    );
    assert!(
        controller
            .rev(&work.path, &format!("{head}^{{commit}}"))
            .await
            .is_err()
    );
    for commit in [true, false] {
        let result = controller.candidate(&repo, &work, commit).await.unwrap();
        assert_eq!(
            (
                result.head.as_str(),
                result.base.as_str(),
                result.merge_base.as_str()
            ),
            (head.as_str(), base.as_str(), base.as_str())
        );
        assert!(result.diff.contains("+candidate contents"));
    }
    assert_eq!(attempts.load(Ordering::Relaxed), 3);
    assert_eq!(packs.load(Ordering::Relaxed), 3);
    assert_eq!(
        *mode_calls.lock().unwrap(),
        ["verify", "commit", "commit", "commit", "verify"]
    );
}

#[tokio::test]
async fn candidate_uses_live_base_and_rejects_empty_diff_or_workflow_changes() {
    for workflow in [false, true] {
        let (tmp, fixture, repo) = bare_fixture();
        let source = tmp.path().join("upstream");
        let old_base = git(&source, &["rev-parse", "HEAD"]);
        let base = commit(&source, "latest", "base moved");
        git(&source, &["push", &repo.clone_url, "main"]);
        let head = if workflow {
            commit(&source, ".github/workflows/check.yml", "new workflow")
        } else {
            base.clone()
        };
        let pack = candidate_pack(&tmp, &source, &head, &base);
        let result = head.clone();
        let upload = Arc::new(Mutex::new(old_base));
        let installed = upload.clone();
        let root = tmp.path().to_path_buf();
        let router = Router::new()
            .route(
                FILE,
                get(move || {
                    let pack = pack.clone();
                    async move { pack }
                })
                .put(move |bytes: Bytes| {
                    let installed = installed.clone();
                    let root = root.clone();
                    async move {
                        *installed.lock().unwrap() =
                            uploaded_ref(&root, &bytes, "refs/heads/looma-base");
                        json!({"size_bytes":bytes.len()}).to_string()
                    }
                }),
            )
            .route(
                EXEC,
                post(move |body: Bytes| {
                    let result = result.clone();
                    let upload = upload.clone();
                    async move {
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        match body["cmd"].as_array().unwrap().len() {
                            6 => exec(0, &upload.lock().unwrap()),
                            9 => exec(0, &result),
                            _ => exec(0, ""),
                        }
                    }
                }),
            );
        let controller = sandbox_git(fixture, &repo, daemon(&tmp, router));
        let work = worker(&controller, &repo);
        let result = controller.candidate(&repo, &work, false).await;
        let expected = if workflow {
            "workflow changes"
        } else {
            "no meaningful"
        };
        assert!(
            matches!(&result,Err(Fault::Block(reason)) if reason.contains(expected)),
            "{result:?}"
        );
        assert_eq!(
            git(&work.path, &["rev-parse", "refs/heads/looma-base"]),
            base
        );
    }
}

#[tokio::test]
async fn synchronize_checks_the_remote_head_and_replays_after_interrupted_transfer() {
    let (tmp, fixture, repo) = bare_fixture();
    let source = tmp.path().join("upstream");
    let previous = git(&source, &["rev-parse", "HEAD"]);
    let requested = commit(&source, "human-change", "human edit");
    let reference = format!(
        "refs/heads/{}",
        fixture.work(&repo, "issue", "TEST-1").branch
    );
    git(
        &source,
        &["push", &repo.clone_url, &format!("{requested}:{reference}")],
    );
    let remote = PathBuf::from(&repo.clone_url);
    let remote_change = Arc::new(Mutex::new(Some(reference.clone())));
    let current = Arc::new(Mutex::new(previous.clone()));
    let transfers = Arc::new(AtomicUsize::new(0));
    let upload = transfers.clone();
    let switches = Arc::new(AtomicUsize::new(0));
    let update = switches.clone();
    let checkout = current.clone();
    let base = previous.clone();
    let desired = requested.clone();
    let root = tmp.path().to_path_buf();
    let router = Router::new()
        .route(
            FILE,
            axum::routing::put(move |uri: Uri, data: Bytes| {
                let root = root.clone();
                let desired = desired.clone();
                let attempt = upload.fetch_add(1, Ordering::Relaxed);
                async move {
                    assert_eq!(
                        transfer_path(&uri),
                        format!("{WORKER_FS}/.looma-base.bundle")
                    );
                    assert_eq!(uploaded_ref(&root, &data, "refs/heads/looma-pr"), desired);
                    if attempt == 0 {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    json!({"size_bytes":data.len()}).to_string().into_response()
                }
            }),
        )
        .route(
            EXEC,
            post(move |body: Bytes| {
                let base = base.clone();
                let remote = remote.clone();
                let remote_change = remote_change.clone();
                let checkout = checkout.clone();
                let update = update.clone();
                async move {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let command = body["cmd"].as_array().unwrap();
                    if command.len() == 6 {
                        if let Some(reference) = remote_change.lock().unwrap().take() {
                            // Change the remote after synchronization starts and before its PR fetch.
                            git(&remote, &["update-ref", &reference, &base]);
                        }
                        return exec(0, &base).into_response();
                    }
                    assert_eq!(body["working_dir"], crate::agent::sandbox::CHECKOUT);
                    assert!(
                        command[3]
                            .as_str()
                            .unwrap()
                            .contains("--no-overwrite-ignore")
                    );
                    assert_eq!(command[9], "refs/heads/looma-pr");
                    let head = command[7].as_str().unwrap();
                    let mut current = checkout.lock().unwrap();
                    assert!(
                        current.as_str() == command[6].as_str().unwrap()
                            || current.as_str() == head
                    );
                    *current = head.into();
                    if update.fetch_add(1, Ordering::Relaxed) == 0 {
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        exec(0, "").into_response()
                    }
                }
            }),
        );
    let controller = sandbox_git(fixture, &repo, daemon(&tmp, router));
    let work = worker(&controller, &repo);
    let target = Pr {
        number: 7,
        url: String::new(),
        head: requested.clone(),
        base: previous.clone(),
        merged: false,
        closed: false,
        draft: true,
        merge_sha: None,
        mergeable: Some(true),
        checks: crate::git::Checks::Pending,
    };
    assert!(matches!(
        controller
            .synchronize_candidate(&repo, &work, &target, &previous)
            .await,
        Err(Fault::Changed)
    ));
    assert_eq!(transfers.load(Ordering::Relaxed), 0);
    git(
        &source,
        &["push", &repo.clone_url, &format!("{requested}:{reference}")],
    );
    assert!(matches!(
        controller
            .synchronize_candidate(&repo, &work, &target, &previous)
            .await,
        Err(Fault::Retry(..))
    ));
    assert_eq!(*current.lock().unwrap(), previous);
    assert!(matches!(
        controller
            .synchronize_candidate(&repo, &work, &target, &previous)
            .await,
        Err(Fault::Retry(..))
    ));
    assert_eq!(*current.lock().unwrap(), requested);
    controller
        .synchronize_candidate(&repo, &work, &target, &previous)
        .await
        .unwrap();
    assert_eq!(*current.lock().unwrap(), requested);
    assert_eq!(transfers.load(Ordering::Relaxed), 3);
    assert_eq!(switches.load(Ordering::Relaxed), 2);
    assert_eq!(
        git(&work.path, &["rev-parse", "refs/heads/looma-pr"]),
        requested
    );
}
