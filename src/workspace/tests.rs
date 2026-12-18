use super::*;
use std::{
    os::unix::fs::{PermissionsExt, symlink},
    process::Command as Shell,
};

fn git(p: &Path, args: &[&str]) -> String {
    let out = Shell::new("git")
        .current_dir(p)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=test@example.com",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out);
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
fn fixture() -> (TempDir, Git, Repo) {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("upstream");
    let root = tmp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-b", "main"]);
    fs::write(remote.join("initial"), "initial").unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-m", "seed"]);
    let manager = Git::new(
        root,
        "Tester".into(),
        "test@example.com".into(),
        Duration::from_secs(5),
    );
    let repo = Repo {
        key: "repo".into(),
        github_repo: "owner/project".into(),
        base_branch: "main".into(),
        clone_url: remote.display().to_string(),
        required_checks: vec!["test".into()],
        linear_team_id: "team".into(),
        linear_project_id: "project".into(),
        developer_prompt: PathBuf::new(),
        reviewer_prompt: PathBuf::new(),
        hooks: Default::default(),
    };
    (tmp, manager, repo)
}

#[tokio::test]
async fn separate_generations_retain_edits_and_publish_exact_head() {
    let (_tmp, g, r) = fixture();
    g.doctor(&r).await.unwrap();
    let remote = Path::new(&r.clone_url);
    let initial = git(remote, &["rev-parse", "main"]);
    let a = g.work(&r, "1", "../../test", 1);
    let b = g.work(&r, "2", "../../test", 1);
    assert_ne!(a.path, b.path);
    assert_ne!(a.branch, g.work(&r, "1", "../../test", 2).branch);
    g.prepare(&r, &a).await.unwrap();
    g.prepare(&r, &b).await.unwrap();
    assert!(g.candidate(&r, &a, true).await.is_err());
    fs::write(a.path.join("new"), "work").unwrap();
    g.prepare(&r, &a).await.unwrap();
    assert!(a.path.join("new").exists());
    assert!(!b.path.join("new").exists());
    assert!(g.cleanup(&r, &a).await.is_err());
    assert!(g.candidate(&r, &a, false).await.is_err());
    let c = g.candidate(&r, &a, true).await.unwrap();
    assert_eq!(c.merge_base, initial);
    assert!(c.diff.contains("+work"));
    let snap = g.snapshot(&r, &a, &c).await.unwrap();
    assert_eq!(fs::read_to_string(snap.path().join("new")).unwrap(), "work");
    assert!(!snap.path().join(".git").exists());
    fs::write(snap.path().join("new"), "isolated").unwrap();
    assert_eq!(fs::read_to_string(a.path.join("new")).unwrap(), "work");
    for _ in 0..2 {
        g.push(&r, &a, &c.head).await.unwrap();
    }
    assert_eq!(git(remote, &["rev-parse", &a.branch]), c.head);
    assert_eq!(git(remote, &["rev-parse", "main"]), initial);
    assert!(g.contains(&r, &initial).await.unwrap());
    assert!(!g.contains(&r, &c.head).await.unwrap());
    git(remote, &["merge", "--ff-only", &a.branch]);
    assert!(g.contains(&r, &c.head).await.unwrap());
    g.cleanup(&r, &a).await.unwrap();
    assert!(!a.path.exists());
}

#[tokio::test]
async fn reject_traversal_symlink_and_remote_config_mutation_before_writes() {
    let (tmp, g, r) = fixture();
    let mut w = g.work(&r, "job", "JOB-1", 1);
    let original = w.clone();
    w.path = g.root.join("../upstream");
    assert!(g.prepare(&r, &w).await.is_err());
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    w = original;
    symlink(&outside, &w.path).unwrap();
    assert!(g.prepare(&r, &w).await.is_err());
    assert!(g.cleanup(&r, &w).await.is_err());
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
    assert!(g.cleanup(&r, &w).await.is_err());
    assert!(outside.is_dir());
}

#[tokio::test]
async fn reject_branch_and_head_changes_and_protected_push() {
    let (_tmp, g, mut r) = fixture();
    let w = g.work(&r, "job", "JOB-1", 1);
    g.prepare(&r, &w).await.unwrap();
    fs::write(w.path.join("foo"), "1").unwrap();
    let c = g.candidate(&r, &w, true).await.unwrap();
    assert!(g.push(&r, &w, &c.base).await.is_err());
    let mut forged = w.clone();
    forged.branch = "main".into();
    assert!(g.push(&r, &forged, &c.head).await.is_err());
    git(&w.path, &["switch", "-c", "wrong"]);
    assert!(g.push(&r, &w, &c.head).await.is_err());
    assert!(g.prepare(&r, &w).await.is_err());
    assert_eq!(git(Path::new(&r.clone_url), &["rev-parse", "main"]), c.base);
    r.base_branch = w.branch.clone();
    assert!(g.push(&r, &w, &c.head).await.is_err());
    r.base_branch = "missing".into();
    assert!(g.doctor(&r).await.is_err());
}

#[tokio::test]
async fn trusted_hooks_are_bounded_and_setup_runs_once() {
    let (tmp, mut g, mut r) = fixture();
    let w = g.work(&r, "job", "JOB-1", 1);
    let script = tmp.path().join("setup");
    fs::write(
        &script,
        "#!/bin/sh\ntest -z \"$HOME\" && echo ran >> count\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    r.hooks.setup = Some(script.clone());
    for _ in 0..2 {
        g.prepare(&r, &w).await.unwrap();
    }
    assert_eq!(fs::read_to_string(w.path.join("count")).unwrap(), "ran\n");
    fs::write(&script, "#!/bin/sh\nsleep 90\n").unwrap();
    g.timeout = Duration::from_millis(100);
    assert!(matches!(
        g.hook(&w, &script).await,
        Err(Fault::Retry(_, None))
    ));
}

#[tokio::test]
async fn refuse_tampered_metadata_and_retain_unpublished_work() {
    let (tmp, g, r) = fixture();
    let w = g.work(&r, "job", "TASK", 1);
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
    assert!(g.cleanup(&r, &w).await.is_err());
    assert!(w.path.join("work").exists());
}

#[tokio::test]
async fn failure_to_fetch_is_safe_to_retry() {
    let (_tmp, g, mut r) = fixture();
    let w = g.work(&r, "job", "TASK", 1);
    r.base_branch = "missing".into();
    assert!(g.prepare(&r, &w).await.is_err());
    assert!(!w.path.exists());
    r.base_branch = "main".into();
    g.prepare(&r, &w).await.unwrap();
}

#[tokio::test]
async fn deleted_job_branch_is_not_recreated_by_rework() {
    let (_tmp, g, r) = fixture();
    let w = g.work(&r, "job", "TASK", 1);
    g.prepare(&r, &w).await.unwrap();
    fs::write(w.path.join("work"), "first").unwrap();
    let c = g.candidate(&r, &w, true).await.unwrap();
    g.push(&r, &w, &c.head).await.unwrap();
    let remote = Path::new(&r.clone_url);
    git(remote, &["branch", "-D", &w.branch]);
    fs::write(w.path.join("work"), "second").unwrap();
    let next = g.candidate(&r, &w, true).await.unwrap();
    assert!(g.push(&r, &w, &next.head).await.is_err());
    assert!(git(remote, &["branch", "--list", &w.branch]).is_empty());
}

#[tokio::test]
async fn disallow_redefining_actions_in_the_candidate() {
    let (_tmp, g, r) = fixture();
    let w = g.work(&r, "1", "ISS-1", 1);
    g.prepare(&r, &w).await.unwrap();
    fs::create_dir_all(w.path.join(".github/workflows")).unwrap();
    fs::write(w.path.join(".github/workflows/check.yml"), "changed").unwrap();
    assert!(
        matches!(g.candidate(&r,&w,true).await,Err(Fault::Block(reason)) if reason.contains("workflow"))
    );
}
