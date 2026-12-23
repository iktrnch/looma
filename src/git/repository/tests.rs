use super::*;
use std::{os::unix::fs::symlink, process::Command as Shell};

mod production;

fn git_command(p: &Path) -> Shell {
    let mut command = Shell::new("/usr/bin/git");
    command
        .current_dir(p)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ]);
    command
}

fn git(p: &Path, args: &[&str]) -> String {
    let out = git_command(p).args(args).output().unwrap();
    assert!(out.status.success(), "{:?}", out);
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
fn fixture() -> (TempDir, Git, Repo) {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("upstream");
    let root = tmp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "--template=", "-b", "main"]);
    fs::write(remote.join("initial"), "initial").unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "seed"]);
    let manager = Git::new(
        root,
        "Tester".into(),
        "test@example.com".into(),
        Duration::from_secs(5),
        Arc::new(
            Github::new(
                &crate::config::GithubConfig {
                    app_id: 1,
                    webhook_secret: String::new(),
                    private_key: Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/fixtures/github-app-test.pem"),
                },
                &[],
            )
            .unwrap(),
        ),
    );
    let repo = Repo {
        key: "repo".into(),
        github_repo: "owner/project".into(),
        installation_id: 42,
        base_branch: "main".into(),
        clone_url: remote.display().to_string(),
        required_checks: vec!["test".into()],
        mixins: vec![],
        linear_team_id: "team".into(),
        linear_project_id: "project".into(),
    };
    (tmp, manager, repo)
}

fn bare_fixture() -> (TempDir, Git, Repo) {
    let (tmp, manager, mut repo) = fixture();
    git(tmp.path(), &["clone", "--bare", "upstream", "remote.git"]);
    repo.clone_url = tmp.path().join("remote.git").to_str().unwrap().into();
    (tmp, manager, repo)
}

fn sandbox_git(fixture: Git, repo: &Repo, sandbox: crate::agent::sandbox::Sandbox) -> Git {
    let mut cfg =
        crate::config::Config::parse(include_str!("../../../looma.example.toml")).unwrap();
    cfg.service.workspace_root = fixture.root;
    cfg.service.git_name = fixture.name;
    cfg.service.git_email = fixture.email;
    cfg.github.private_key =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/github-app-test.pem");
    cfg.repositories = vec![repo.clone()];
    Git::for_sandbox(&cfg, sandbox).unwrap()
}

#[tokio::test]
async fn separate_issues_retain_edits_and_publish_exact_head() {
    let (_tmp, g, r) = fixture();
    g.check_remote(&r).await.unwrap();
    let remote = Path::new(&r.clone_url);
    let initial = git(remote, &["rev-parse", "main"]);
    let a = g.work(&r, "1", "../../test");
    let b = g.work(&r, "2", "../../test");
    assert_ne!(a.path, b.path);
    assert_ne!(a.branch, b.branch);
    g.prepare(&r, &a).await.unwrap();
    g.prepare(&r, &b).await.unwrap();
    assert!(g.candidate(&r, &a, true).await.is_err());
    fs::write(a.path.join("new"), "work").unwrap();
    g.prepare(&r, &a).await.unwrap();
    assert!(a.path.join("new").exists());
    assert!(!b.path.join("new").exists());
    assert!(g.cleanup(&r, &a, "test").await.is_err());
    assert!(g.candidate(&r, &a, false).await.is_err());
    let c = g.candidate(&r, &a, true).await.unwrap();
    assert_eq!(c.merge_base, initial);
    assert!(c.diff.contains("+work"));
    for _ in 0..2 {
        g.publish_branch(&r, &a, &c.head, None).await.unwrap();
    }
    assert_eq!(git(remote, &["rev-parse", &a.branch]), c.head);
    assert_eq!(git(remote, &["rev-parse", "main"]), initial);
    assert!(g.base_contains(&r, &initial).await.unwrap());
    assert!(!g.base_contains(&r, &c.head).await.unwrap());
    git(remote, &["merge", "--ff-only", &a.branch]);
    assert!(g.base_contains(&r, &c.head).await.unwrap());
    g.cleanup(&r, &a, "test").await.unwrap();
    assert!(!a.path.exists());
}

#[tokio::test]
async fn reject_traversal_symlink_and_remote_config_mutation_before_writes() {
    let (tmp, g, r) = fixture();
    let mut w = g.work(&r, "job", "JOB-1");
    let original = w.clone();
    w.path = g.root.join("../upstream");
    assert!(g.prepare(&r, &w).await.is_err());
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    w = original;
    symlink(&outside, &w.path).unwrap();
    assert!(g.prepare(&r, &w).await.is_err());
    assert!(g.cleanup(&r, &w, "test").await.is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    fs::remove_file(&w.path).unwrap();
    g.prepare(&r, &w).await.unwrap();
    git(
        &w.path,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            outside.to_str().unwrap(),
        ],
    );
    assert!(g.candidate(&r, &w, true).await.is_err());
    assert!(g.prepare(&r, &w).await.is_err());
    assert!(g.cleanup(&r, &w, "test").await.is_err());
    assert!(outside.is_dir());
}

#[tokio::test]
async fn reject_branch_and_head_changes_and_protected_push() {
    let (_tmp, g, mut r) = fixture();
    let w = g.work(&r, "job", "JOB-1");
    g.prepare(&r, &w).await.unwrap();
    fs::write(w.path.join("foo"), "1").unwrap();
    let c = g.candidate(&r, &w, true).await.unwrap();
    assert!(g.publish_branch(&r, &w, &c.base, None).await.is_err());
    let mut forged = w.clone();
    forged.branch = "main".into();
    assert!(g.publish_branch(&r, &forged, &c.head, None).await.is_err());
    git(&w.path, &["switch", "-c", "wrong"]);
    assert!(g.publish_branch(&r, &w, &c.head, None).await.is_err());
    assert!(g.prepare(&r, &w).await.is_err());
    assert_eq!(git(Path::new(&r.clone_url), &["rev-parse", "main"]), c.base);
    r.base_branch = w.branch.clone();
    assert!(g.publish_branch(&r, &w, &c.head, None).await.is_err());
    r.base_branch = "missing".into();
    assert!(g.check_remote(&r).await.is_err());
}

#[tokio::test]
async fn refuse_tampered_metadata_and_retain_unpublished_work() {
    let (tmp, g, r) = fixture();
    let w = g.work(&r, "job", "TASK");
    g.prepare(&r, &w).await.unwrap();
    let outside = tmp.path().join("sensitive");
    fs::write(&outside, "intact").unwrap();
    fs::remove_file(w.path.join(".git/FETCH_HEAD")).unwrap();
    symlink(&outside, w.path.join(".git/FETCH_HEAD")).unwrap();
    assert!(g.prepare(&r, &w).await.is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "intact");
    fs::remove_file(w.path.join(".git/FETCH_HEAD")).unwrap();
    fs::write(w.path.join("work"), "new").unwrap();
    g.candidate(&r, &w, true).await.unwrap();
    assert!(g.cleanup(&r, &w, "test").await.is_err());
    assert!(w.path.join("work").exists());
}

#[tokio::test]
async fn failure_to_fetch_is_safe_to_retry() {
    let (_tmp, g, mut r) = fixture();
    let w = g.work(&r, "job", "TASK");
    r.base_branch = "missing".into();
    assert!(g.prepare(&r, &w).await.is_err());
    assert!(!w.path.exists());
    r.base_branch = "main".into();
    g.prepare(&r, &w).await.unwrap();
}

#[tokio::test]
async fn deleted_job_branch_is_not_recreated_by_rework() {
    let (_tmp, g, r) = fixture();
    let w = g.work(&r, "job", "TASK");
    g.prepare(&r, &w).await.unwrap();
    fs::write(w.path.join("work"), "first").unwrap();
    let c = g.candidate(&r, &w, true).await.unwrap();
    g.publish_branch(&r, &w, &c.head, None).await.unwrap();
    let remote = Path::new(&r.clone_url);
    git(remote, &["branch", "-D", &w.branch]);
    fs::write(w.path.join("work"), "second").unwrap();
    let next = g.candidate(&r, &w, true).await.unwrap();
    assert!(g.publish_branch(&r, &w, &next.head, None).await.is_err());
    assert!(git(remote, &["branch", "--list", &w.branch]).is_empty());
}

#[tokio::test]
async fn disallow_redefining_actions_in_the_candidate() {
    let (_tmp, g, r) = fixture();
    let w = g.work(&r, "1", "ISS-1");
    g.prepare(&r, &w).await.unwrap();
    fs::create_dir_all(w.path.join(".github/workflows")).unwrap();
    fs::write(w.path.join(".github/workflows/check.yml"), "changed").unwrap();
    assert!(
        matches!(g.candidate(&r,&w,true).await,Err(Fault::Block(reason)) if reason.contains("workflow"))
    );
}

#[tokio::test]
async fn authenticated_controller_provisions_guest_without_github_credentials() {
    use axum::{Router, body::Bytes, http::HeaderMap, routing::get};
    use serde_json::{Value, json};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    let (dir, fixture, repo) = fixture();
    let github = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/app/installations/42/access_tokens"))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(json!({"token":"controller-only-token","permissions":{}})),
        )
        .expect(1)
        .mount(&github)
        .await;
    let socket = dir.path().join("sandboxd.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let sandbox = crate::agent::sandbox::Sandbox::new(&socket).unwrap();
    let mut git = sandbox_git(fixture, &repo, sandbox);
    git.forge = Arc::new(
        Github::app(
            123,
            include_bytes!("../../../tests/fixtures/github-app-test.pem"),
            std::slice::from_ref(&repo),
            &github.uri(),
        )
        .unwrap(),
    );
    git.forge.git_authorization(&repo).await.unwrap();

    let daemon = tokio::spawn(async move {
        axum::serve(listener, Router::new()
            .route("/v0/sandboxes", get(|| async { json!({"sandboxes":[]}).to_string() })
                .post(|headers: HeaderMap, bytes: Bytes| async move {
                    assert!(!headers.contains_key("authorization"));
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    let name = body["display_name"].as_str().unwrap();
                    assert_eq!(body, json!({
                        "display_name":name,
                        "kits":[{"ref":crate::agent::sandbox::KIT}],
                        "bindings":{"credentials":[{"service":"openai","secret_id":"openai"}]}
                    }));
                    json!({"id":"saved","display_name":name,"status":"running"}).to_string()
                }))
            .route("/v0/sandboxes/saved", get(|| async { json!({"id":"saved","status":"running"}).to_string() }))
        ).await.unwrap();
    });
    let mut work = git.work(&repo, "issue", "TEST-1");
    git.provision(&repo, &mut work, "deployment").await.unwrap();
    assert_eq!(work.sandbox.as_deref(), Some("saved"));
    assert!(
        !serde_json::to_string(&work)
            .unwrap()
            .contains("controller-only-token")
    );
    daemon.abort();
}

#[tokio::test]
async fn native_fixture_preserves_unpublished_dirty_and_ignored_work_before_sync() {
    let (tmp, controller, repo) = bare_fixture();
    let source = tmp.path().join("upstream");
    fs::write(source.join(".gitignore"), "scratch\n").unwrap();
    git(&source, &["add", ".gitignore"]);
    git(&source, &["commit", "-m", "ignore local scratch"]);
    git(&source, &["push", &repo.clone_url, "main"]);
    let original = git(&source, &["rev-parse", "HEAD"]);
    let work = controller.work(&repo, "issue", "TEST-1");
    controller.prepare(&repo, &work).await.unwrap();

    fs::write(work.path.join("local-commit"), "unpublished").unwrap();
    let local = controller.candidate(&repo, &work, true).await.unwrap();
    fs::write(work.path.join("dirty"), "unsaved edit").unwrap();
    fs::write(source.join("new-base"), "base advance").unwrap();
    git(&source, &["add", "new-base"]);
    git(&source, &["commit", "-m", "advance base"]);
    git(&source, &["push", &repo.clone_url, "main"]);
    controller.prepare(&repo, &work).await.unwrap();
    assert_eq!(git(&work.path, &["rev-parse", "HEAD"]), local.head);
    assert_eq!(
        fs::read_to_string(work.path.join("dirty")).unwrap(),
        "unsaved edit"
    );
    assert_eq!(
        fs::read_to_string(work.path.join("local-commit")).unwrap(),
        "unpublished"
    );

    fs::write(source.join("scratch"), "human PR version").unwrap();
    git(&source, &["add", "-f", "scratch"]);
    git(&source, &["commit", "-m", "track scratch"]);
    let head = git(&source, &["rev-parse", "HEAD"]);
    git(
        &source,
        &[
            "push",
            &repo.clone_url,
            &format!("HEAD:refs/heads/{}", work.branch),
        ],
    );
    let target = Pr {
        number: 7,
        url: String::new(),
        head: head.clone(),
        base: original.clone(),
        merged: false,
        closed: false,
        draft: true,
        merge_sha: None,
        mergeable: Some(true),
        checks: crate::git::Checks::Pending,
    };

    assert!(
        controller
            .synchronize_candidate(&repo, &work, &target, &local.head)
            .await
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(work.path.join("dirty")).unwrap(),
        "unsaved edit"
    );
    fs::remove_file(work.path.join("dirty")).unwrap();
    assert!(
        controller
            .synchronize_candidate(&repo, &work, &target, &original)
            .await
            .is_err()
    );
    assert_eq!(git(&work.path, &["rev-parse", "HEAD"]), local.head);
    assert_eq!(
        fs::read_to_string(work.path.join("local-commit")).unwrap(),
        "unpublished"
    );

    git(&work.path, &["reset", "--hard", &original]);
    fs::write(work.path.join("scratch"), "ignored local version").unwrap();
    assert!(
        controller
            .synchronize_candidate(&repo, &work, &target, &original)
            .await
            .is_err()
    );
    assert_eq!(git(&work.path, &["rev-parse", "HEAD"]), original);
    assert_eq!(
        fs::read_to_string(work.path.join("scratch")).unwrap(),
        "ignored local version"
    );
    fs::remove_file(work.path.join("scratch")).unwrap();
    for _ in 0..2 {
        controller
            .synchronize_candidate(&repo, &work, &target, &original)
            .await
            .unwrap();
    }
    assert_eq!(git(&work.path, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read_to_string(work.path.join("scratch")).unwrap(),
        "human PR version"
    );
}
