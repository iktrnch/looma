use super::*;

#[tokio::test]
async fn base_contains_follows_base_advancement_and_recovers_after_fetch_failure() {
    let (tmp, fixture, mut repo) = bare_fixture();
    let source = tmp.path().join("upstream");
    let initial = git(&source, &["rev-parse", "HEAD"]);
    let next = commit(&source, "next", "future base");
    git(
        &source,
        &["push", &repo.clone_url, "HEAD:refs/heads/future"],
    );
    let controller = sandbox_git(
        fixture,
        &repo,
        crate::agent::sandbox::Sandbox::new(&tmp.path().join("unused.sock")).unwrap(),
    );
    assert!(controller.base_contains(&repo, &initial).await.unwrap());
    assert!(!controller.base_contains(&repo, &next).await.unwrap());
    assert!(
        !controller
            .base_contains(&repo, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .await
            .unwrap()
    );
    repo.base_branch = "unavailable".into();
    assert!(controller.base_contains(&repo, &next).await.is_err());
    repo.base_branch = "main".into();
    git(&source, &["push", &repo.clone_url, "main"]);
    assert!(controller.base_contains(&repo, &next).await.unwrap());
    assert!(controller.base_contains(&repo, &initial).await.unwrap());
}

#[tokio::test]
async fn publisher_preserves_remote_branch_identity_and_commits_across_retries() {
    let (tmp, fixture, mut repo) = bare_fixture();
    let source = tmp.path().join("upstream");
    let remote = PathBuf::from(&repo.clone_url);
    let base = git(&source, &["rev-parse", "HEAD"]);
    let first = commit(&source, "first", "first candidate");
    let next = commit(&source, "second", "next candidate");
    let controller = sandbox_git(
        fixture,
        &repo,
        crate::agent::sandbox::Sandbox::new(&tmp.path().join("unused.sock")).unwrap(),
    );
    let work = worker(&controller, &repo);
    fs::create_dir(&work.path).unwrap();
    git(&work.path, &["init", "--bare", "--template="]);
    git(&work.path, &["fetch", source.to_str().unwrap(), "main"]);
    let mut protected = repo.clone();
    protected.base_branch = work.branch.clone();
    assert!(
        controller
            .publish_branch(&protected, &work, &first, None)
            .await
            .is_err()
    );
    assert!(git(&remote, &["branch", "--list", &work.branch]).is_empty());
    for _ in 0..2 {
        controller
            .publish_branch(&repo, &work, &first, None)
            .await
            .unwrap();
    }
    assert_eq!(git(&remote, &["rev-parse", &work.branch]), first);
    assert!(
        controller
            .publish_branch(&repo, &work, &base, Some(&first))
            .await
            .is_err()
    );
    assert!(
        controller
            .publish_branch(&repo, &work, &next, Some(&base))
            .await
            .is_err()
    );
    assert_eq!(git(&remote, &["rev-parse", &work.branch]), first);
    repo.clone_url = tmp
        .path()
        .join("temporarily-unavailable.git")
        .display()
        .to_string();
    assert!(
        controller
            .publish_branch(&repo, &work, &next, Some(&first))
            .await
            .is_err()
    );
    repo.clone_url = remote.display().to_string();
    controller
        .publish_branch(&repo, &work, &next, Some(&first))
        .await
        .unwrap();
    assert_eq!(git(&remote, &["rev-parse", &work.branch]), next);
    git(&remote, &["branch", "-D", &work.branch]);
    assert!(
        controller
            .publish_branch(&repo, &work, &next, Some(&first))
            .await
            .is_err()
    );
    assert!(git(&remote, &["branch", "--list", &work.branch]).is_empty());
    assert_eq!(git(&remote, &["rev-parse", "main"]), base);
}

fn hook(remote: &Path, name: &str, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let hooks = remote.join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let path = hooks.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[tokio::test]
async fn publisher_does_not_overwrite_a_ref_changed_between_advertisement_and_update() {
    let (tmp, fixture, repo) = bare_fixture();
    let source = tmp.path().join("upstream");
    let remote = Path::new(&repo.clone_url);
    let base = git(&source, &["rev-parse", "HEAD"]);
    let first = commit(&source, "first", "first candidate");
    let next = commit(&source, "second", "next candidate");
    git(&source, &["switch", "-c", "human", &base]);
    let human = commit(&source, "human", "concurrent human edit");
    git(&source, &["push", &repo.clone_url, "human"]);
    let controller = sandbox_git(
        fixture,
        &repo,
        crate::agent::sandbox::Sandbox::new(&tmp.path().join("unused.sock")).unwrap(),
    );
    let work = worker(&controller, &repo);
    fs::create_dir(&work.path).unwrap();
    git(&work.path, &["init", "--bare", "--template="]);
    git(&work.path, &["fetch", source.to_str().unwrap(), "main"]);
    controller
        .publish_branch(&repo, &work, &first, None)
        .await
        .unwrap();
    hook(
        remote,
        "pre-receive",
        &format!(
            "unset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES\n/usr/bin/git update-ref refs/heads/{} {human} {first}",
            work.branch
        ),
    );
    let result = controller
        .publish_branch(&repo, &work, &next, Some(&first))
        .await;
    assert!(result.is_err(), "publish overwrote a concurrent ref change");
    assert_eq!(git(remote, &["rev-parse", &work.branch]), human);
    assert_eq!(
        git(remote, &["show", &format!("{human}:human")]),
        "concurrent human edit"
    );
    assert_eq!(git(remote, &["rev-parse", "main"]), base);
}

#[tokio::test]
async fn publisher_recovers_when_the_remote_updated_before_push_timed_out() {
    let (tmp, fixture, repo) = bare_fixture();
    let source = tmp.path().join("upstream");
    let remote = Path::new(&repo.clone_url);
    let base = git(&source, &["rev-parse", "HEAD"]);
    let head = commit(&source, "first", "published despite disconnect");
    let mut controller = sandbox_git(
        fixture,
        &repo,
        crate::agent::sandbox::Sandbox::new(&tmp.path().join("unused.sock")).unwrap(),
    );
    let work = worker(&controller, &repo);
    fs::create_dir(&work.path).unwrap();
    git(&work.path, &["init", "--bare", "--template="]);
    git(&work.path, &["fetch", source.to_str().unwrap(), "main"]);
    controller.timeout = Duration::from_secs(2);
    let stalled = hook(
        remote,
        "post-receive",
        "printf applied > push-received\nexec /usr/bin/sleep 30",
    );
    let result = controller.publish_branch(&repo, &work, &head, None).await;
    assert!(matches!(result, Err(Fault::Retry(..))), "{result:?}");
    assert_eq!(
        fs::read_to_string(remote.join("push-received")).unwrap(),
        "applied"
    );
    assert_eq!(git(remote, &["rev-parse", &work.branch]), head);
    // A second push would fail, so success proves the controller reconciled the ref.
    fs::remove_file(stalled).unwrap();
    hook(remote, "pre-receive", "exit 1");
    controller
        .publish_branch(&repo, &work, &head, None)
        .await
        .unwrap();
    assert_eq!(git(remote, &["rev-parse", &work.branch]), head);
    assert_eq!(git(remote, &["rev-parse", "main"]), base);
}
