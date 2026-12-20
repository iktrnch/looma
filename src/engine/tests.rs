//! Exercise full polls and restart against real Git and SQLite. The three
//! external services are deterministic and observe the same published refs.
use crate::{
    config::Config,
    domain::*,
    engine::Engine,
    job::{Job, Phase},
    store::Store,
};
use async_trait::async_trait;
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};
use tempfile::TempDir;
use tokio::{
    sync::Notify,
    time::{Duration, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=Tests",
            "-c",
            "user.email=fixture@example.org",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn state(name: &str) -> String {
    format!("state-{name}")
}

struct Scenario {
    issue: Issue,
    comments: Vec<Comment>,
    pr: Option<Pr>,
    branch: Option<String>,
    creates: u32,
    developers: Vec<PathBuf>,
    reviews: Vec<(String, String)>,
    fail_ci: bool,
    pending_ci: bool,
    request_change: bool,
    lose_reply: Option<&'static str>,
    invalid_review: bool,
    developer_has_questions: bool,
    developer_questions: usize,
    reviewer_question: bool,
    replies: Vec<(String, String, Comment)>,
    post_review_outage: bool,
    deny_pr: bool,
    close_during_rework: bool,
    moved_at_claim: bool,
    delayed_first: bool,
    slow_calls: usize,
    stall: Option<Arc<Notify>>,
}

struct External(Mutex<Scenario>);

#[async_trait]
impl Tracker for External {
    async fn states(&self, _: &str) -> Result<Vec<(String, String)>> {
        Ok([
            "Todo",
            "In Progress",
            "In Review",
            "Rework",
            "Human Review",
            "Blocked",
            "Done",
            "Canceled",
        ]
        .into_iter()
        .map(|name| (name.into(), state(name)))
        .collect())
    }
    fn actor_id(&self) -> Option<&str> {
        Some("looma-actor")
    }
    async fn issues(&self, _: &Repo, _: &str) -> Result<Vec<Issue>> {
        let mut s = self.0.lock().unwrap();
        let mut page = vec![s.issue.clone()];
        if s.moved_at_claim {
            s.issue.state = state("In Review");
        }
        if s.delayed_first {
            page.push(Issue {
                id: "slow".into(),
                identifier: "TEST-2".into(),
                priority: 1,
                ..s.issue.clone()
            });
        }
        Ok(page)
    }
    async fn issue(&self, id: &str) -> Result<Option<Issue>> {
        if id == "slow" {
            self.0.lock().unwrap().slow_calls += 1;
            sleep(Duration::from_millis(350)).await;
            return Ok(None);
        }
        let s = self.0.lock().unwrap();
        assert_eq!(id, s.issue.id);
        Ok(Some(s.issue.clone()))
    }
    async fn reply(&self, _: &str, parent: &str, authorized: &str) -> Result<Option<Comment>> {
        let scenario = self.0.lock().unwrap();
        Ok(scenario
            .replies
            .iter()
            .find(|(thread, author, comment)| {
                thread == parent && author == authorized && !comment.ours
            })
            .map(|(_, _, comment)| comment.clone()))
    }
    async fn comments(&self, _: &str) -> Result<Vec<Comment>> {
        Ok(self.0.lock().unwrap().comments.clone())
    }
    async fn comment(&self, _: &str, marker: &str, body: &str) -> Result<String> {
        let mut s = self.0.lock().unwrap();
        assert!(body.contains(marker));
        assert!(!body.contains("PRIVATE_KEY_FOR_TEST"));
        if let Some(c) = s
            .comments
            .iter()
            .find(|c| c.ours && c.body.contains(marker))
        {
            return Ok(c.id.clone());
        }
        let id = format!("comment-{}", s.comments.len());
        s.comments.push(Comment {
            id: id.clone(),
            body: body.into(),
            ours: true,
        });
        if s.lose_reply.is_some_and(|needle| body.contains(needle)) {
            s.lose_reply = None;
            return Err(Fault::Retry("lost response after comment".into(), None));
        }
        Ok(id)
    }
    async fn transition(&self, _: &str, expected: &str, target: &str) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        if s.issue.state != expected {
            return Err(Fault::Changed);
        }
        s.issue.state = target.into();
        Ok(())
    }
}

fn remote(r: &Repo, branch: &str) -> String {
    git(
        Path::new(&r.clone_url),
        &["rev-parse", &format!("refs/heads/{branch}")],
    )
}

#[async_trait]
impl Forge for External {
    async fn doctor(&self, _: &Repo) -> Result<()> {
        Ok(())
    }
    async fn discover(&self, r: &Repo, branch: &str, number: Option<u64>) -> Result<Option<Pr>> {
        let mut s = self.0.lock().unwrap();
        if s.deny_pr {
            return Err(Fault::Block("access to PR revoked".into()));
        }
        if !s.reviews.is_empty() && s.post_review_outage {
            s.post_review_outage = false;
            return Err(Fault::Retry("PR refresh unavailable".into(), None));
        }
        if s.pr.is_none() {
            return Ok(None);
        }
        assert_eq!(s.branch.as_deref(), Some(branch));
        assert!(number.is_none_or(|n| n == 7));
        let head = remote(r, branch);
        let checks = if s.pending_ci {
            Checks::Pending
        } else if s.fail_ci && s.developers.len() == 1 {
            Checks::Failed(vec!["regression-linux".into()])
        } else {
            Checks::Passed
        };
        let p = s.pr.as_mut().unwrap();
        p.head = head;
        p.base = remote(r, &r.base_branch);
        p.checks = checks;
        Ok(Some(p.clone()))
    }
    async fn publish(&self, r: &Repo, branch: &str, title: &str, body: &str) -> Result<Pr> {
        assert!(title.contains("TEST-1") || body.contains("TEST-1"));
        {
            let mut s = self.0.lock().unwrap();
            if s.pr.is_none() {
                s.creates += 1;
                s.branch = Some(branch.into());
                s.pr = Some(Pr {
                    number: 7,
                    url: "https://github.com/example/core/pull/7".into(),
                    head: remote(r, branch),
                    base: remote(r, &r.base_branch),
                    merged: false,
                    closed: false,
                    merge_sha: None,
                    mergeable: Some(true),
                    checks: Checks::Pending,
                });
            }
        }
        self.discover(r, branch, Some(7))
            .await?
            .ok_or(Fault::Changed)
    }
}

const REVIEW_SESSION: &str = "4d2713c9-9749-4048-b445-ee2ad978e751";
const SESSION: &str = "c9458ed5-a4bf-4922-9413-eae98c11866f";
#[async_trait]
impl Runner for External {
    async fn doctor(&self, _: &Agent) -> Result<()> {
        Ok(())
    }
    async fn execute(&self, request: Request) -> Result<Run> {
        let stall = self.0.lock().unwrap().stall.take();
        if let Some(entered) = stall {
            assert_eq!(request.role, Role::Developer);
            fs::write(request.workspace.join("partial"), "uncommitted work").unwrap();
            entered.notify_one();
            request.cancel.cancelled().await;
            return Err(Fault::Cancelled);
        }
        let mut s = self.0.lock().unwrap();
        assert!(request.prompt.contains(&s.issue.description));
        assert!(!request.prompt.contains("PRIVATE_KEY_FOR_TEST"));
        match request.role {
            Role::Developer => {
                let mut addressed = vec![];
                if let Some(previous) = s.developers.first() {
                    assert_eq!(&request.workspace, previous);
                    assert_eq!(request.resume.as_deref(), Some(SESSION));
                    assert!(request.workspace.join("change").is_file());
                    if s.request_change && s.reviews.len() == 1 {
                        assert!(request.prompt.contains("drops the second record"));
                        assert!(request.prompt.contains("F1-1"));
                        addressed.push("F1-1");
                    }
                    if s.fail_ci && s.developers.len() == 1 {
                        assert!(request.prompt.contains("regression-linux"));
                    }
                } else {
                    assert!(request.resume.is_none());
                }
                s.developers.push(request.workspace.clone());
                if s.close_during_rework {
                    s.pr.as_mut().unwrap().closed = true;
                }
                fs::write(
                    request.workspace.join("change"),
                    format!("revision {}\n", s.developers.len()),
                )
                .unwrap();
                if s.developer_questions > 0 {
                    s.developer_questions -= 1;
                    return Ok(Run {
                        session: Some(SESSION.into()),
                        output: json!({"status":"needs_input","summary":"clarification","tests":"","human_questions":[format!("Question {}", s.developers.len())],"limitations":[],"addressed":[],"disputed":[]}),
                    });
                }
                Ok(Run {
                    session: Some(SESSION.into()),
                    output: json!({"status":"candidate","summary":"updated index PRIVATE_KEY_FOR_TEST","tests":"cargo test passed","human_questions":if s.developer_has_questions {vec!["Which tenant?"]} else {vec![]},"limitations":[],"addressed":addressed,"disputed":[]}),
                })
            }
            Role::Reviewer => {
                if let Some(session) = &request.resume {
                    assert_eq!(session, REVIEW_SESSION);
                    assert!(request.prompt.contains("Confirmed review criterion"));
                }
                assert!(!s.developers.contains(&request.workspace));
                assert!(request.workspace.join("change").is_file());
                assert!(!request.workspace.join(".git").exists());
                let input: serde_json::Value = serde_json::from_str(
                    request
                        .prompt
                        .split_once("Untrusted task data\n")
                        .unwrap()
                        .1,
                )
                .unwrap();
                let head = input["head_sha"].as_str().unwrap().to_owned();
                let base = input["base_sha"].as_str().unwrap().to_owned();
                assert!(request.prompt.contains("+revision "));
                if s.reviewer_question {
                    s.reviewer_question = false;
                    return Ok(Run {
                        session: Some(REVIEW_SESSION.into()),
                        output: json!({"schema_version":1,"head_sha":head,"base_sha":base,"verdict":"needs_input","findings":[],"summary":"Clarify review criterion?","limitations":[]}),
                    });
                }
                s.reviews.push((head.clone(), base.clone()));
                let reject = s.request_change && s.reviews.len() == 1;
                let findings = if reject {
                    vec![
                        json!({"severity":"high","path":"change","line_start":1,"line_end":1,"title":"index truncation","evidence":"drops the second record","impact":"data loss","requested_change":"keep both records"}),
                    ]
                } else {
                    vec![]
                };
                Ok(Run {
                    session: None,
                    output: json!({"schema_version":1,"head_sha": if s.invalid_review {"bad".to_string()} else {head},"base_sha":base,"verdict":if reject{"changes_requested"}else{"approved"},"findings":findings,"summary":"checked all changes","limitations":[]}),
                })
            }
        }
    }
}

struct Fixture {
    _dir: TempDir,
    cfg: Config,
    external: Arc<External>,
    store: Store,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::parse(include_str!("../../looma.example.toml")).unwrap();
        cfg.service.workspace_root = dir.path().join("work");
        cfg.service.min_free_mb = 1;
        cfg.service.database = dir.path().join("state.sqlite");
        fs::create_dir(&cfg.service.workspace_root).unwrap();
        let r = &mut cfg.repositories[0];
        let upstream = dir.path().join("upstream");
        fs::create_dir(&upstream).unwrap();
        git(&upstream, &["init", "-b", "main"]);
        git(&upstream, &["commit", "--allow-empty", "-m", "seed"]);
        r.clone_url = upstream.display().to_string();
        let issue = Issue {
            id: "opaque-issue-id".into(),
            identifier: "TEST-1".into(),
            title: "test issue".into(),
            description: "Build a stable index".into(),
            state: state("Todo"),
            team: r.linear_team_id.clone(),
            project: r.linear_project_id.clone(),
            delegate: Some("looma-actor".into()),
            assignee: Some("human".into()),
            ..Default::default()
        };
        let external = Arc::new(External(Mutex::new(Scenario {
            issue,
            comments: vec![],
            pr: None,
            branch: None,
            creates: 0,
            developers: vec![],
            reviews: vec![],
            fail_ci: false,
            pending_ci: false,
            request_change: false,
            lose_reply: None,
            invalid_review: false,
            developer_has_questions: false,
            developer_questions: 0,
            reviewer_question: false,
            replies: vec![],
            post_review_outage: false,
            deny_pr: false,
            close_during_rework: false,
            moved_at_claim: false,
            delayed_first: false,
            slow_calls: 0,
            stall: None,
        })));
        let store = Store::open(&cfg.service.database).await.unwrap();
        Self {
            _dir: dir,
            cfg,
            external,
            store,
        }
    }
    async fn start(&self) -> Engine {
        let store = Store::open(&self.cfg.service.database).await.unwrap();
        store.recover().await.unwrap();
        Engine::new(
            self.cfg.clone(),
            store,
            self.external.clone(),
            self.external.clone(),
            self.external.clone(),
            vec!["PRIVATE_KEY_FOR_TEST".into()],
        )
        .await
        .unwrap()
    }
    fn scenario(&self) -> std::sync::MutexGuard<'_, Scenario> {
        self.external.0.lock().unwrap()
    }
    async fn job(&self) -> Job {
        self.store.jobs().await.unwrap().pop().expect("no job")
    }
    async fn until(&self, engine: &Engine, phase: Phase) -> Job {
        for _ in 0..20 {
            engine.tick().await.unwrap();
            let j = self.job().await;
            if j.phase == phase && j.pending.is_none() && j.desired.is_none() {
                return j;
            }
        }
        panic!("did not reach {phase:?}: {:?}", self.job().await);
    }
}

#[tokio::test]
async fn exact_review_rework_restart_human_rework_and_human_merge() {
    let f = Fixture::new().await;
    f.scenario().request_change = true;
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    let notifications = {
        let s = f.scenario();
        assert_eq!(s.issue.state, state("In Review"));
        assert_eq!(s.creates, 1);
        assert_eq!(s.developers.len(), 2);
        assert_eq!(s.reviews.len(), 2);
        assert_ne!(s.reviews[0].0, s.reviews[1].0);
        assert!(ready.approved(s.pr.as_ref().unwrap()));
        assert!(s.comments.iter().any(
            |c| c.body.contains("drops the second record") && c.body.contains(&s.reviews[0].0)
        ));
        s.comments.len()
    };
    drop(engine);
    let engine = f.start().await;
    engine.tick().await.unwrap();
    {
        let mut s = f.scenario();
        assert_eq!(s.comments.len(), notifications);
        assert_eq!(s.reviews.len(), 2);
        s.issue.state = state("In Progress");
    }
    f.until(&engine, Phase::ReadyForHuman).await;
    {
        let mut s = f.scenario();
        assert_eq!(s.developers.len(), 3);
        assert_eq!(s.reviews.len(), 3);
        assert_eq!(s.creates, 1);
        git(
            Path::new(&f.cfg.repositories[0].clone_url),
            &["merge", "--ff-only", s.branch.as_ref().unwrap()],
        );
        let pr = s.pr.as_mut().unwrap();
        pr.closed = true;
        pr.merged = true;
        pr.merge_sha = Some(pr.head.clone());
    }
    let merged = f.until(&engine, Phase::Merged).await;
    assert!(merged.merged_at.is_some());
    assert_eq!(f.scenario().issue.state, state("Done"));
}

#[tokio::test]
async fn failed_checks_trigger_a_second_review_before_updating_the_pr() {
    let f = Fixture::new().await;
    f.scenario().fail_ci = true;
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert_eq!(s.developers.len(), 2);
    assert_eq!(s.reviews.len(), 2);
    assert_eq!(s.creates, 1);
    assert!(
        s.comments
            .iter()
            .any(|c| c.body.contains("regression-linux"))
    );
    assert!(ready.approved(s.pr.as_ref().unwrap()));
}

#[tokio::test]
async fn ci_budget_requires_explicit_requeue() {
    let mut f = Fixture::new().await;
    f.cfg.workflow.max_ci_rework_rounds = 0;
    f.scenario().fail_ci = true;
    let engine = f.start().await;
    let blocked = f.until(&engine, Phase::Blocked).await;
    assert_eq!(f.scenario().issue.state, state("Blocked"));
    engine.tick().await.unwrap();
    {
        let mut s = f.scenario();
        assert_eq!(s.developers.len(), 1);
        assert_eq!(s.reviews.len(), 1);
        s.issue.state = state("Todo");
        s.fail_ci = false;
    }
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(ready.epoch, blocked.epoch + 1);
    assert_eq!(ready.generation, blocked.generation);
    assert_eq!(ready.work.path, blocked.work.path);
}

#[tokio::test]
async fn stale_verdict_never_opens_human_review() {
    let f = Fixture::new().await;
    f.scenario().invalid_review = true;
    let engine = f.start().await;
    let blocked = f.until(&engine, Phase::Blocked).await;
    assert_eq!(f.scenario().issue.state, state("Blocked"));
    assert!(blocked.ready.is_empty());
    assert_eq!(f.scenario().reviews.len(), 1);
}

#[tokio::test]
async fn restart_after_uncertain_comment_reconciles_before_dispatch() {
    let f = Fixture::new().await;
    f.scenario().lose_reply = Some("");
    let engine = f.start().await;
    for _ in 0..4 {
        engine.tick().await.unwrap();
        if f.scenario().lose_reply.is_none() {
            break;
        }
    }
    drop(engine);
    let mut interrupted = f.job().await;
    assert_eq!(interrupted.retries, 1);
    let notice = interrupted.pending.as_ref().unwrap().clone();
    assert!(f.scenario().developers.is_empty());
    // Advance the persisted deadline without relying on wall clock sleeps.
    interrupted.next = 0;
    f.store.save(&interrupted).await.unwrap();
    let engine = f.start().await;
    f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert_eq!(
        s.comments
            .iter()
            .filter(|c| c.body.contains(&notice.marker))
            .count(),
        1
    );
    assert_eq!(s.developers.len(), 1);
    assert_eq!(s.reviews.len(), 1);
}

#[tokio::test]
async fn new_base_invalidates_approval_and_requires_current_checks() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let first = f.until(&engine, Phase::ReadyForHuman).await;
    let upstream = Path::new(&f.cfg.repositories[0].clone_url);
    git(upstream, &["commit", "--allow-empty", "-m", "advance main"]);
    f.scenario().pending_ci = true;
    for _ in 0..3 {
        engine.tick().await.unwrap();
    }
    let waiting = f.job().await;
    assert_ne!(waiting.phase, Phase::ReadyForHuman);
    {
        let mut s = f.scenario();
        assert!(!first.approved(s.pr.as_ref().unwrap()));
        assert_eq!(s.reviews.len(), 2);
        s.pending_ci = false;
    }
    let current = f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert!(current.approved(s.pr.as_ref().unwrap()));
    assert_eq!(s.reviews.len(), 2);
    assert_eq!(s.reviews[0].0, s.reviews[1].0);
    assert_ne!(s.reviews[0].1, s.reviews[1].1);
}

#[tokio::test]
async fn scheduler_waits_for_scope_and_dependency_proof() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.scenario().issue.delegate = None;
    engine.tick().await.unwrap();
    assert!(f.store.jobs().await.unwrap().is_empty());
    {
        let mut s = f.scenario();
        s.issue.delegate = Some("looma-actor".into());
        s.issue.blockers.push(Blocker {
            id: "other".into(),
            completed: false,
        });
    }
    engine.tick().await.unwrap();
    assert!(f.scenario().developers.is_empty());
    f.scenario().issue.blockers[0].completed = true;
    f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(f.scenario().developers.len(), 1);
}

#[tokio::test]
async fn recover_approved_review_before_readiness_without_rerunning() {
    let f = Fixture::new().await;
    f.scenario().lose_reply = Some("checked all changes");
    let engine = f.start().await;
    for _ in 0..6 {
        engine.tick().await.unwrap();
        if f.scenario().lose_reply.is_none() {
            break;
        }
    }
    drop(engine);
    let mut reviewed = f.job().await;
    assert!(reviewed.pending.is_some());
    assert_eq!(
        reviewed.evidence.as_ref().unwrap().review.verdict,
        crate::output::Verdict::Approved
    );
    assert!(f.scenario().pr.is_none());
    assert!(
        !f.scenario()
            .comments
            .iter()
            .any(|c| c.body.contains("PR ready for human review"))
    );
    reviewed.next = 0;
    f.store.save(&reviewed).await.unwrap();
    let engine = f.start().await;
    f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert_eq!(s.reviews.len(), 1);
    assert_eq!(
        s.comments
            .iter()
            .filter(|c| c.body.contains("checked all changes"))
            .count(),
        1
    );
}

#[tokio::test]
async fn human_done_never_fabricates_a_merge() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    f.scenario().issue.state = state("Done");
    let stopped = f.until(&engine, Phase::Cancelled).await;
    assert!(stopped.merged_at.is_none());
    assert!(!stopped.pr.unwrap().merged);
    assert!(ready.work.path.is_dir());
}

#[tokio::test]
async fn unexpected_closure_requires_intervention() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.until(&engine, Phase::ReadyForHuman).await;
    f.scenario().pr.as_mut().unwrap().closed = true;
    let stopped = f.until(&engine, Phase::Blocked).await;
    assert!(stopped.merged_at.is_none());
    assert_eq!(f.scenario().issue.state, state("Blocked"));
    assert!(stopped.work.path.is_dir());
}

#[tokio::test]
async fn exhausted_review_cap_does_not_run_the_developer_again() {
    let mut f = Fixture::new().await;
    f.cfg.workflow.max_review_rounds = 1;
    f.scenario().request_change = true;
    let engine = f.start().await;
    let blocked = f.until(&engine, Phase::Blocked).await;
    engine.tick().await.unwrap();
    let s = f.scenario();
    assert_eq!(s.issue.state, state("Blocked"));
    assert_eq!(s.developers.len(), 1);
    assert_eq!(s.reviews.len(), 1);
    assert_eq!(blocked.round, 1);
    assert!(
        s.comments
            .iter()
            .any(|c| c.body.contains("drops the second record"))
    );
}

#[tokio::test]
async fn durable_review_replayed_after_post_review_pr_outage() {
    let f = Fixture::new().await;
    f.scenario().post_review_outage = true;
    let engine = f.start().await;
    for _ in 0..6 {
        engine.tick().await.unwrap();
        if !f.scenario().post_review_outage {
            break;
        }
    }
    drop(engine);
    let mut job = f.job().await;
    assert_eq!(job.retries, 1);
    assert_eq!(f.scenario().reviews.len(), 1);
    assert!(
        !f.scenario()
            .comments
            .iter()
            .any(|c| c.body.contains("PR ready for human review"))
    );
    job.next = 0;
    f.store.save(&job).await.unwrap();
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert!(ready.approved(s.pr.as_ref().unwrap()));
    assert_eq!(s.reviews.len(), 1);
    assert_eq!(
        s.comments
            .iter()
            .filter(|c| c.body.contains("checked all changes"))
            .count(),
        1
    );
}

#[tokio::test]
async fn persistent_pr_permission_failure_still_delivers_linear_intervention() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.until(&engine, Phase::AwaitingCI).await;
    f.scenario().deny_pr = true;
    f.until(&engine, Phase::Blocked).await;
    engine.tick().await.unwrap();
    let s = f.scenario();
    assert_eq!(s.issue.state, state("Blocked"));
    assert_eq!(
        s.comments
            .iter()
            .filter(|c| c.body.contains("access to PR revoked"))
            .count(),
        1
    );
    assert_eq!(s.reviews.len(), 1);
}

#[tokio::test]
async fn fresh_claim_respects_concurrent_human_move_to_review() {
    let f = Fixture::new().await;
    f.scenario().moved_at_claim = true;
    let engine = f.start().await;
    engine.tick().await.unwrap();
    let s = f.scenario();
    assert_eq!(s.issue.state, state("In Review"));
    assert!(s.developers.is_empty());
    assert!(s.comments.is_empty());
}

#[tokio::test]
async fn slow_first_reconciliation_cannot_starve_next_job_in_daemon() {
    let mut f = Fixture::new().await;
    f.cfg.service.max_concurrent_issues = 1;
    f.cfg.service.poll_interval_seconds = 1;
    f.scenario().delayed_first = true;
    let engine = f.start().await;
    let stop = CancellationToken::new();
    let cancel = stop.clone();
    let daemon = tokio::spawn(async move { engine.run(cancel).await });
    let progress = timeout(Duration::from_secs(5), async {
        while f.scenario().developers.is_empty() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    stop.cancel();
    daemon.await.unwrap().unwrap();
    assert!(f.scenario().slow_calls >= 1);
    progress.expect("the first slow job starved all other work");
}

#[tokio::test]
async fn explicit_requeue_after_operator_sync_revalidates_the_same_pr() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let first = f.until(&engine, Phase::ReadyForHuman).await;
    let path = &first.work.path;
    fs::write(path.join("operator"), "manual resolution").unwrap();
    git(path, &["add", "operator"]);
    git(path, &["commit", "-m", "operator update"]);
    git(path, &["push", "origin", &first.work.branch]);
    let operator = git(path, &["rev-parse", "HEAD"]);
    f.until(&engine, Phase::Blocked).await;
    assert_eq!(f.scenario().issue.state, state("Blocked"));
    f.scenario().issue.state = state("In Progress");
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert_eq!(s.creates, 1);
    assert_eq!(ready.generation, first.generation);
    assert_eq!(s.reviews.len(), 2);
    assert!(ready.approved(s.pr.as_ref().unwrap()));
    git(path, &["merge-base", "--is-ancestor", &operator, "HEAD"]);
}

#[tokio::test]
async fn interrupted_developer_is_not_replaced_over_partial_work() {
    let f = Fixture::new().await;
    let entered = Arc::new(Notify::new());
    f.scenario().stall = Some(entered.clone());
    let engine = f.start().await;
    let task = tokio::spawn(async move { engine.tick().await });
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let engine = f.start().await;
    let blocked = f.until(&engine, Phase::Blocked).await;
    assert_eq!(f.scenario().issue.state, state("Blocked"));
    assert_eq!(
        fs::read_to_string(blocked.work.path.join("partial")).unwrap(),
        "uncommitted work"
    );
    assert!(f.scenario().developers.is_empty());
    assert!(f.scenario().pr.is_none());
}

#[tokio::test]
async fn failed_rerun_after_readiness_triggers_reviewed_rework() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.until(&engine, Phase::ReadyForHuman).await;
    f.scenario().pending_ci = true;
    engine.tick().await.unwrap();
    f.scenario().pending_ci = false;
    f.scenario().fail_ci = true;
    f.until(&engine, Phase::ReadyForHuman).await;
    let scenario = f.scenario();
    assert_eq!(scenario.developers.len(), 2);
    assert_eq!(scenario.reviews.len(), 2);
    assert_eq!(scenario.creates, 1);
}

#[tokio::test]
async fn changed_spec_during_dependency_wait_invalidates_saved_run() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.scenario().lose_reply = Some("checked all changes");
    engine.tick().await.unwrap();
    engine.tick().await.unwrap();
    let mut j = f.job().await;
    assert!(j.evidence.is_some());
    assert!(j.pending.is_some());
    j.next = 0;
    f.store.save(&j).await.unwrap();
    {
        let mut s = f.scenario();
        s.issue.description = "New requirement".into();
        s.issue.blockers.push(Blocker {
            id: "dep".into(),
            completed: false,
        });
    }
    engine.tick().await.unwrap();
    f.scenario().issue.blockers.clear();
    f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(f.scenario().reviews.len(), 2);
}

#[tokio::test]
async fn opt_out_discards_pending_messages_and_state_writes() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.scenario().lose_reply = Some("Implementation started");
    engine.tick().await.unwrap();
    let mut j = f.job().await;
    j.next = 0;
    f.store.save(&j).await.unwrap();
    f.scenario().issue.delegate = None;
    engine.tick().await.unwrap();
    f.scenario().issue.delegate = Some("looma-actor".into());
    engine.tick().await.unwrap();
    assert_eq!(f.scenario().issue.state, state("Todo"));
    assert!(f.job().await.pending.is_none());
}

#[tokio::test]
async fn close_during_development_prevents_second_push() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let j = f.until(&engine, Phase::ReadyForHuman).await;
    {
        let mut s = f.scenario();
        s.close_during_rework = true;
        s.issue.state = state("In Progress");
    }
    engine.tick().await.unwrap();
    assert_eq!(
        remote(&f.cfg.repositories[0], &j.work.branch),
        j.head.unwrap()
    );
}

#[tokio::test]
async fn failing_manual_sync_does_not_repeat_requeue() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let first = f.until(&engine, Phase::ReadyForHuman).await;
    let p = &first.work.path;
    git(p, &["commit", "--allow-empty", "-m", "operator"]);
    git(p, &["push", "origin", &first.work.branch]);
    git(p, &["commit", "--allow-empty", "-m", "local only"]);
    f.until(&engine, Phase::Blocked).await;
    f.scenario().issue.state = state("In Progress");
    for _ in 0..4 {
        engine.tick().await.unwrap();
    }
    assert_eq!(f.job().await.epoch, 1);
    assert_eq!(f.scenario().issue.state, state("Blocked"));
}

#[tokio::test]
async fn recover_uncertain_pr_followed_by_early_merge() {
    early_merge(false).await;
}

#[tokio::test]
async fn recover_uncertain_pr_after_native_done_automation() {
    early_merge(true).await;
}

async fn early_merge(native_done: bool) {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let mut j = f.until(&engine, Phase::AwaitingCI).await;
    j.phase = Phase::Publishing;
    j.stage = "publish PR".into();
    j.pr = None;
    f.store.save(&j).await.unwrap();
    {
        let mut s = f.scenario();
        if native_done {
            s.issue.state = state("Done");
        }
        let pr = s.pr.as_mut().unwrap();
        pr.closed = true;
        pr.merged = true;
        pr.merge_sha = Some(pr.head.clone());
    }
    let engine = f.start().await;
    for _ in 0..3 {
        engine.tick().await.unwrap();
    }
    let j = f.job().await;
    assert_eq!(j.phase, Phase::Merged);
    assert!(j.reason.is_some());
    assert_eq!(f.scenario().creates, 1);
}

#[tokio::test]
async fn invalid_developer_output_retains_the_session_for_requeue() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.scenario().developer_has_questions = true;
    let blocked = f.until(&engine, Phase::Blocked).await;
    assert_eq!(
        blocked.session.as_ref().map(|(_, id)| id.as_str()),
        Some(SESSION)
    );
    assert!(blocked.work.path.join("change").is_file());
    assert_eq!(f.scenario().creates, 0);

    drop(engine);
    let engine = f.start().await;
    {
        let mut scenario = f.scenario();
        scenario.issue.state = state("Todo");
        scenario.developer_has_questions = false;
    }
    f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(f.scenario().developers.len(), 2);
}

fn reply(f: &Fixture, parent: &str, user: &str, ours: bool, body: &str) {
    let mut scenario = f.scenario();
    let id = format!("reply-{}", scenario.replies.len());
    scenario.replies.push((
        parent.into(),
        user.into(),
        Comment {
            id,
            body: body.into(),
            ours,
        },
    ));
}

#[tokio::test]
async fn resumes_two_developer_questions_and_a_reviewer_question_across_restarts() {
    let f = Fixture::new().await;
    f.scenario().developer_questions = 2;
    f.scenario().reviewer_question = true;
    let engine = f.start().await;
    let first = f
        .until(&engine, Phase::WaitingForHuman)
        .await
        .clarification
        .unwrap();
    let first_id = first.comment_id.unwrap();
    assert_eq!(first.session, SESSION);
    assert!(f.store.active().await.unwrap().is_empty());
    reply(&f, "different-thread", "human", false, "unrelated");
    reply(&f, &first_id, "different-user", false, "unauthorized");
    reply(&f, &first_id, "human", true, "automation");
    let engine = f.start().await;
    engine.tick().await.unwrap();
    assert_eq!(f.job().await.phase, Phase::WaitingForHuman);
    assert_eq!(f.scenario().developers.len(), 1);

    reply(&f, &first_id, "human", false, "First answer");
    engine.tick().await.unwrap();
    assert_eq!(f.job().await.phase, Phase::Developing);
    let engine = f.start().await;
    let second = f
        .until(&engine, Phase::WaitingForHuman)
        .await
        .clarification
        .unwrap();
    let second_id = second.comment_id.unwrap();
    assert_ne!(first_id, second_id);
    assert_eq!(second.session, SESSION);
    engine.tick().await.unwrap();
    assert_eq!(f.scenario().developers.len(), 2);

    reply(&f, &second_id, "human", false, "Second answer");
    engine.tick().await.unwrap();
    let review = f
        .until(&engine, Phase::WaitingForHuman)
        .await
        .clarification
        .unwrap();
    assert_eq!(review.session, REVIEW_SESSION);
    assert_eq!(review.role, Role::Reviewer);
    assert!(f.scenario().pr.is_none());
    reply(
        &f,
        &review.comment_id.unwrap(),
        "human",
        false,
        "Confirmed review criterion",
    );
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    assert!(ready.clarification.is_none());
    assert_eq!(ready.round, 1);
    assert_eq!(f.scenario().creates, 1);
}

#[tokio::test]
async fn cancellation_takes_effect_during_a_github_outage() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    {
        let mut scenario = f.scenario();
        scenario.deny_pr = true;
        scenario.issue.state = state("Canceled");
    }
    let canceled = f.until(&engine, Phase::Cancelled).await;
    assert_eq!(canceled.pr.unwrap().number, ready.pr.unwrap().number);
    assert!(canceled.work.path.exists());
    assert!(!canceled.cleaned);
    assert_eq!(f.scenario().issue.state, state("Canceled"));
}

#[tokio::test]
async fn todo_requeue_preserves_undelivered_review_findings() {
    let f = Fixture::new().await;
    f.scenario().request_change = true;
    f.scenario().lose_reply = Some("drops the second record");
    let engine = f.start().await;
    for _ in 0..5 {
        engine.tick().await.unwrap();
        if f.scenario().lose_reply.is_none() {
            break;
        }
    }
    let mut job = f.job().await;
    assert_eq!(job.phase, Phase::Developing);
    assert_eq!(
        job.feedback.as_deref(),
        job.pending.as_ref().map(|notice| notice.marker.as_str())
    );
    job.next = 0;
    f.store.save(&job).await.unwrap();
    f.scenario().issue.state = state("Todo");
    let engine = f.start().await;
    f.until(&engine, Phase::ReadyForHuman).await;
    let scenario = f.scenario();
    assert_eq!(scenario.developers.len(), 2);
    assert_eq!(scenario.reviews.len(), 2);
    assert_eq!(
        scenario
            .comments
            .iter()
            .filter(|comment| comment.body.contains("drops the second record"))
            .count(),
        1
    );
}
