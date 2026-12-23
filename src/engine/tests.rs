//! Exercise issue events, workflow steps and restart against real Git and SQLite. The three
//! external services are deterministic and observe the same published refs.
use super::{
    Engine,
    job::{Job, Phase},
    store::Store,
    types::{Fault, Result, Review},
};
use crate::{
    agent::{
        Request, Role, Run, RunEvent, Runner,
        codex::{RateLimitSnapshot, RateLimitWindow},
    },
    config::{Config, Repo},
    engine::tracker::{Blocker, Comment, Issue, Tracker},
    git::{Checks, Event, Forge, Git, GithubNotification, Message, Pr, Thread},
    linear::{ActivityContent, IssueNotification},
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
use tokio::time::{Duration, sleep, timeout};
use tokio_util::sync::CancellationToken;

mod delivery;
mod reliability;
mod sandbox;

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(path)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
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
    activities: Vec<String>,
    linear: Option<Arc<crate::linear::LinearClient>>,
    prompt_turn: Option<(Role, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    steered: Vec<String>,
    reject_steering: bool,
    fail_activity: Option<&'static str>,
    reactions: Vec<String>,
    fail_reaction: bool,
    reply_reads: usize,
    issue_reads: usize,
    issue_fault: Option<(usize, Fault)>,
    issue_unavailable: bool,
    issue_pause: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    issue_missing: bool,
    transitions: Vec<String>,
    reject_transition: bool,
    missing_session: bool,
    developer_prompts: Vec<String>,
    reviewer_prompts: Vec<String>,
    rate_limits: Vec<RateLimitSnapshot>,
    no_edit: bool,
    github_replies: Vec<(Message, Option<String>, bool)>,
    pr: Option<Pr>,
    branch: Option<String>,
    creates: u32,
    publishes: u32,
    parked: Vec<String>,
    developers: Vec<PathBuf>,
    reviews: Vec<(String, String)>,
    posted_reviews: Vec<(String, Review)>,
    fail_ci: bool,
    pending_ci: bool,
    checks: Option<Checks>,
    draft_writes: Vec<bool>,
    request_change: bool,
    lose_reply: Option<&'static str>,
    invalid_review: bool,
    developer_has_questions: bool,
    developer_questions: usize,
    question_text: Option<&'static str>,
    ambiguity: bool,
    replies: Vec<(String, String, Comment)>,
    post_review_outage: bool,
    deny_pr: bool,
    close_during_rework: bool,
    slow_calls: usize,
    probe_calls: std::collections::HashMap<String, usize>,
    probe_order: Vec<String>,
    probe_active: usize,
    probe_peak: usize,
    pause_turn: Option<Arc<tokio::sync::Notify>>,
    attempt_ids: Vec<String>,
    run_fault: Option<Fault>,
    rebuild_thread: bool,
    verify_run: Option<Store>,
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
    fn actor_id(&self) -> &str {
        "looma-actor"
    }
    async fn activity(
        &self,
        issue: &str,
        content: ActivityContent<'_>,
        ephemeral: bool,
    ) -> Option<bool> {
        let linear = self.0.lock().unwrap().linear.clone();
        if let Some(linear) = linear {
            return linear.issue_activity(issue, content, ephemeral).await;
        }
        let mut s = self.0.lock().unwrap();
        if s.missing_session {
            return None;
        }
        let activity = serde_json::json!({"content":content,"ephemeral":ephemeral}).to_string();
        if s.fail_activity.is_some_and(|body| activity.contains(body)) {
            s.fail_activity = None;
            return Some(false);
        }
        s.activities.push(activity);
        Some(true)
    }
    async fn recover_session(&self, issue: &str, session: &str) -> Result<bool> {
        let linear = self.0.lock().unwrap().linear.clone();
        match linear {
            Some(linear) => Ok(linear.recover_session(issue, session).await?),
            None => Ok(true),
        }
    }

    async fn respond_to_prompt(&self, session: &str, body: &str) {
        let linear = self.0.lock().unwrap().linear.clone();
        if let Some(linear) = linear {
            linear
                .post_activity(session, ActivityContent::Response { body }, false)
                .await;
        } else {
            self.activity(session, ActivityContent::Response { body }, false)
                .await;
        }
    }

    async fn acknowledge_comment(&self, comment: &str) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        s.reactions.push(comment.into());
        if s.fail_reaction {
            Err(Fault::Retry("reaction unavailable".into(), None))
        } else {
            Ok(())
        }
    }
    async fn issue(&self, id: &str) -> Result<Option<Issue>> {
        if id.starts_with("probe-") {
            let call = {
                let mut s = self.0.lock().unwrap();
                s.probe_order.push(id.into());
                let calls = s.probe_calls.entry(id.into()).or_default();
                *calls += 1;
                let call = *calls;
                s.probe_active += 1;
                s.probe_peak = s.probe_peak.max(s.probe_active);
                call
            };
            let delay = if id == "probe-orphan" && call == 1 {
                60_000
            } else {
                300
            };
            sleep(Duration::from_millis(delay)).await;
            self.0.lock().unwrap().probe_active -= 1;
            if id == "probe-retry" && call == 1 {
                return Err(Fault::Retry("mock tracker unavailable".into(), None));
            }
            return Ok(None);
        }
        if id == "slow" {
            self.0.lock().unwrap().slow_calls += 1;
            sleep(Duration::from_millis(350)).await;
            return Ok(None);
        }
        let (pause, result) = {
            let mut s = self.0.lock().unwrap();
            assert_eq!(id, s.issue.id);
            s.issue_reads += 1;
            let reads = s.issue_reads;
            let result = match s.issue_fault.take_if(|(at, _)| reads == *at) {
                Some((_, fault)) => Err(fault),
                None if s.issue_unavailable => {
                    Err(Fault::Retry("tracker unavailable".into(), None))
                }
                None => Ok((!s.issue_missing).then(|| s.issue.clone())),
            };
            (s.issue_pause.take(), result)
        };
        if let Some((entered, release)) = pause {
            entered.notify_one();
            release.notified().await;
        }
        result
    }
    async fn comments(&self, _: &str) -> Result<Vec<Comment>> {
        let scenario = self.0.lock().unwrap();
        let mut comments = scenario.comments.clone();
        comments.extend(scenario.replies.iter().map(|(_, _, reply)| reply.clone()));
        Ok(comments)
    }
    async fn reply(&self, _: &str, parent: &str, authorized: &str) -> Result<Option<Comment>> {
        let mut scenario = self.0.lock().unwrap();
        scenario.reply_reads += 1;
        Ok(scenario
            .replies
            .iter()
            .find(|(thread, author, comment)| {
                thread == parent && author == authorized && !comment.ours
            })
            .map(|(_, _, comment)| comment.clone()))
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
            ..Default::default()
        });
        if s.lose_reply.is_some_and(|needle| body.contains(needle)) {
            s.lose_reply = None;
            return Err(Fault::Retry("lost response after comment".into(), None));
        }
        Ok(id)
    }
    async fn transition(&self, _: &str, expected: &str, target: &str) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        if s.issue.state == target {
            return Ok(());
        }
        if s.issue.state != expected {
            return Err(Fault::Changed);
        }
        if std::mem::take(&mut s.reject_transition) {
            return Err(Fault::Retry("status service unavailable".into(), None));
        }
        s.issue.state = target.into();
        s.transitions.push(target.into());
        if s.lose_reply == Some("status transition") {
            s.lose_reply = None;
            return Err(Fault::Retry("status response lost".into(), None));
        }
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
    async fn authorize_message(&self, _: &Repo, _: u64, message: &mut Message) -> Result<bool> {
        if matches!(message.thread, Thread::Inline { .. }) {
            message.parent = Some("looma[bot]: preserve record order".into());
        }
        Ok(message.author == "alice")
    }

    async fn respond_to_message(
        &self,
        _: &Repo,
        _: u64,
        message: &Message,
        reply: Option<&str>,
        actionable: bool,
    ) -> Result<()> {
        assert!(reply.is_none_or(|body| !body.contains("PRIVATE_KEY_FOR_TEST")));
        self.0.lock().unwrap().github_replies.push((
            message.clone(),
            reply.map(str::to_owned),
            actionable,
        ));
        Ok(())
    }

    async fn git_authorization(&self, _: &Repo) -> Result<String> {
        unreachable!("native Git fixtures use local remotes")
    }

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
        let checks = if let Some(checks) = &s.checks {
            checks.clone()
        } else if s.pending_ci {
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
    async fn publish(
        &self,
        r: &Repo,
        branch: &str,
        known: Option<u64>,
        head: &str,
        title: &str,
        body: &str,
    ) -> Result<Pr> {
        assert!(title.contains("TEST-1") || body.contains("TEST-1"));
        {
            let mut s = self.0.lock().unwrap();
            assert_eq!(remote(r, branch), head);
            s.publishes += 1;
            if let Some(pr) = &s.pr {
                assert!(known.is_none_or(|number| number == pr.number));
                assert!(pr.draft);
            } else {
                assert!(known.is_none());
                s.creates += 1;
                s.branch = Some(branch.into());
                s.pr = Some(Pr {
                    number: 7,
                    url: "https://github.com/example/core/pull/7".into(),
                    head: remote(r, branch),
                    base: remote(r, &r.base_branch),
                    merged: false,
                    closed: false,
                    draft: true,
                    merge_sha: None,
                    mergeable: Some(true),
                    checks: Checks::Pending,
                });
            }
            if s.lose_reply == Some("PR publication") {
                s.lose_reply = None;
                return Err(Fault::Retry("PR response lost".into(), None));
            }
        }
        self.discover(r, branch, Some(7))
            .await?
            .ok_or(Fault::Changed)
    }
    async fn set_draft(&self, _: &Repo, _: &str, pr: &Pr, draft: bool) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        let actual = s.pr.as_mut().unwrap();
        assert_eq!(pr.number, actual.number);
        assert_eq!(pr.head, actual.head);
        assert_eq!(pr.base, actual.base);
        actual.draft = draft;
        s.draft_writes.push(draft);
        if s.lose_reply == Some("draft mutation") {
            s.lose_reply = None;
            return Err(Fault::Retry("draft response lost".into(), None));
        }
        Ok(())
    }

    async fn submit_review(
        &self,
        _: &Repo,
        _: &str,
        pr: &Pr,
        marker: &str,
        review: &Review,
    ) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        assert!(s.pr.as_ref().unwrap().draft);
        assert_eq!(pr.head, review.head_sha);
        assert_eq!(pr.base, review.base_sha);
        assert!(!review.summary.contains("PRIVATE_KEY_FOR_TEST"));
        if s.posted_reviews.iter().any(|(saved, _)| saved == marker) {
            return Ok(());
        }
        s.posted_reviews.push((marker.into(), review.clone()));
        if s.lose_reply == Some("review publication") {
            s.lose_reply = None;
            return Err(Fault::Retry("review response lost".into(), None));
        }
        Ok(())
    }
}

const REVIEW_SESSION: &str = "4d2713c9-9749-4048-b445-ee2ad978e751";
const SESSION: &str = "c9458ed5-a4bf-4922-9413-eae98c11866f";
#[async_trait]
impl Runner for External {
    async fn close(&self, sandbox_id: &str) {
        self.0.lock().unwrap().parked.push(sandbox_id.into());
    }

    fn rate_limits(&self) -> Vec<RateLimitSnapshot> {
        self.0.lock().unwrap().rate_limits.clone()
    }

    async fn execute(&self, mut request: Request) -> Result<Run> {
        let description = self.0.lock().unwrap().issue.description.clone();
        assert!(request.prompt.contains(&description));
        let store = self.0.lock().unwrap().verify_run.clone();
        if let Some(store) = &store {
            let job = store.jobs().await.unwrap().pop().unwrap();
            assert_eq!(
                job.attempt,
                Some((request.role, request.attempt_id.clone()))
            );
            let (phase, model, reasoning) = match request.role {
                Role::Developer => (Phase::Developing, "developer-fixture", "medium"),
                Role::Reviewer => (Phase::Reviewing, "reviewer-fixture", "high"),
            };
            assert_eq!(job.phase, phase);
            assert_eq!(request.agent.model.as_deref(), Some(model));
            assert_eq!(request.agent.reasoning_effort.as_deref(), Some(reasoning));
        }
        if request.resume.is_none() {
            let (ack, saved) = tokio::sync::oneshot::channel();
            let session = match request.role {
                Role::Developer => SESSION,
                Role::Reviewer => REVIEW_SESSION,
            };
            request
                .events
                .send(RunEvent::Thread(session.into(), ack))
                .await
                .unwrap();
            tokio::select! {
                biased;
                _ = request.cancel.cancelled() => return Err(Fault::Cancelled),
                result = saved => result.unwrap(),
            }
            if let Some(store) = &store {
                let mut job = store.jobs().await.unwrap().pop().unwrap();
                assert_eq!(job.thread(request.role).as_deref(), Some(session));
            }
        }
        let pause = {
            let mut scenario = self.0.lock().unwrap();
            scenario.attempt_ids.push(request.attempt_id.clone());
            if let Some(fault) = scenario.run_fault.take() {
                scenario.rebuild_thread = matches!(fault, Fault::ThreadMissing);
                return Err(fault);
            }
            scenario.pause_turn.take()
        };
        if let Some(entered) = pause {
            fs::write(request.workspace.join("retained"), "partial work").unwrap();
            entered.notify_one();
            request.cancel.cancelled().await;
            return Err(Fault::Cancelled);
        }
        let prompt_turn = {
            let mut s = self.0.lock().unwrap();
            s.prompt_turn.take_if(|(role, _, _)| *role == request.role)
        };
        if let Some((role, entered, release)) = prompt_turn {
            assert_eq!(request.steering.is_some(), role == Role::Developer);
            entered.notify_one();
            tokio::select! {
                _ = request.cancel.cancelled() => return Err(Fault::Cancelled),
                _ = release.notified() => {},
            }
            if let Some(input) = request
                .steering
                .as_mut()
                .and_then(|steering| steering.try_recv().ok())
            {
                let reject = self.0.lock().unwrap().reject_steering;
                if !reject {
                    self.0.lock().unwrap().steered.push(input.input);
                    request
                        .events
                        .try_send(RunEvent::Steered(input.id))
                        .unwrap();
                }
            }
        }
        let mut s = self.0.lock().unwrap();
        assert!(!request.prompt.contains("PRIVATE_KEY_FOR_TEST"));
        for comment in s.comments.iter().filter(|comment| !comment.ours) {
            assert!(
                request
                    .prompt
                    .contains(&comment.body.replace("PRIVATE_KEY_FOR_TEST", "[REDACTED]"))
            );
        }

        match request.role {
            Role::Developer => {
                let context: serde_json::Value =
                    serde_json::from_str(request.prompt.split_once('\n').unwrap().1).unwrap();
                let feedback = context["github_feedback"].as_array().unwrap();
                assert!(
                    s.pr.as_ref()
                        .is_none_or(|pr| pr.draft || !feedback.is_empty())
                );
                let replies: Vec<_> = feedback
                    .iter()
                    .filter_map(|message| {
                        let body = message["body"].as_str().unwrap();
                        (!body.starts_with("Thanks")).then(|| {
                            json!({
                                "id": message["id"],
                                "body": if body.contains("[REDACTED]") { "Verified PRIVATE_KEY_FOR_TEST" } else { "Verified record ordering." },
                                "actionable": body.starts_with("Replace"),
                            })
                        })
                    })
                    .collect();
                let mut addressed = vec![];
                if let Some(previous) = s.developers.first() {
                    assert_eq!(&request.workspace, previous);
                    assert_eq!(request.resume.as_deref(), Some(SESSION));
                    assert!(request.workspace.join("change").is_file());
                    if s.request_change && s.reviews.len() == 1 {
                        let evidence = if s.ambiguity {
                            "The issue does not specify the order"
                        } else {
                            "drops the second record"
                        };
                        assert!(request.prompt.contains(evidence));
                        assert!(request.prompt.contains("F1-1"));
                        addressed.push("F1-1");
                    }
                    if s.fail_ci && s.developers.len() == 1 {
                        assert!(request.prompt.contains("regression-linux"));
                    }
                } else if std::mem::take(&mut s.rebuild_thread) {
                    assert!(request.resume.is_none());
                } else {
                    assert_eq!(
                        request.resume.as_deref(),
                        (s.attempt_ids.len() > 1).then_some(SESSION)
                    );
                }
                s.developer_prompts.push(request.prompt.clone());
                s.developers.push(request.workspace.clone());
                if s.close_during_rework {
                    s.pr.as_mut().unwrap().closed = true;
                }
                if !s.no_edit {
                    fs::write(
                        request.workspace.join("change"),
                        format!("revision {}\n", s.developers.len()),
                    )
                    .unwrap();
                    assert!(request.events.try_send(RunEvent::FilesChanged).is_ok());
                }
                if s.developer_questions > 0 {
                    s.developer_questions -= 1;
                    let question = s
                        .question_text
                        .map_or_else(|| format!("Question {}", s.developers.len()), str::to_owned);
                    return Ok(Run {
                        session: Some(SESSION.into()),
                        output: json!({"status":"needs_input","summary":"clarification","tests":"","human_questions":[question],"limitations":[],"addressed":[],"disputed":[]}).to_string(),
                    });
                }
                Ok(Run {
                    session: Some(SESSION.into()),
                    output: json!({"status":"candidate","summary":"updated index PRIVATE_KEY_FOR_TEST","tests":"cargo test passed","human_questions":if s.developer_has_questions {vec!["Which tenant?"]} else {vec![]},"limitations":[],"addressed":addressed,"disputed":[],"pr_replies":replies}).to_string(),
                })
            }
            Role::Reviewer => {
                let pr = s.pr.as_ref().expect("draft PR before independent review");
                assert!(pr.draft);
                assert_eq!(pr.checks, Checks::Passed);
                if !s.reviews.is_empty() {
                    assert_eq!(request.resume.as_deref(), Some(REVIEW_SESSION));
                }
                if let Some(session) = &request.resume {
                    assert_eq!(session, REVIEW_SESSION);
                }
                if s.request_change && s.reviews.len() == 1 {
                    assert!(request.prompt.contains("F1-1"));
                    assert!(request.prompt.contains("\"addressed\":[\"F1-1\"]"));
                }
                assert!(s.developers.contains(&request.workspace));
                assert!(request.workspace.join("change").is_file());
                assert!(request.workspace.join(".git").exists());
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
                assert_eq!(input["pull_request"]["number"], pr.number);
                assert_eq!(input["pull_request"]["url"], pr.url);
                assert_eq!(input["pull_request"]["required_checks"], json!(["test"]));
                assert_eq!(input["pull_request"]["checks_passed"], true);
                assert_eq!(head, pr.head);
                assert_eq!(base, pr.base);
                s.reviewer_prompts.push(request.prompt.clone());
                s.reviews.push((head.clone(), base.clone()));
                let reject = s.request_change && s.reviews.len() == 1;
                let findings = if reject && s.ambiguity {
                    vec![
                        json!({"severity":"medium","path":"","line_start":0,"line_end":0,"title":"Clarify sort order","evidence":"The issue does not specify the order","impact":"Either ordering could be wrong","requested_change":"Confirm the required order with the assignee"}),
                    ]
                } else if reject {
                    vec![
                        json!({"severity":"high","path":"change","line_start":1,"line_end":1,"title":"index truncation","evidence":"drops the second record","impact":"data loss","requested_change":"keep both records"}),
                    ]
                } else {
                    vec![]
                };
                Ok(Run {
                    session: Some(REVIEW_SESSION.into()),
                    output: json!({"schema_version":1,"head_sha": if s.invalid_review {"bad".to_string()} else {head},"base_sha":base,"verdict":if reject{"fail"}else{"pass"},"findings":findings,"summary":"checked all changes PRIVATE_KEY_FOR_TEST","limitations":[]}).to_string(),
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
            activities: vec![],
            linear: None,
            prompt_turn: None,
            steered: Vec::new(),
            reject_steering: false,
            fail_activity: None,
            reactions: vec![],
            fail_reaction: false,
            reply_reads: 0,
            issue_reads: 0,
            issue_fault: None,
            issue_unavailable: false,
            issue_pause: None,
            issue_missing: false,
            transitions: vec![],
            reject_transition: false,
            missing_session: false,
            developer_prompts: vec![],
            reviewer_prompts: vec![],
            rate_limits: vec![],
            no_edit: false,
            github_replies: vec![],
            pr: None,
            branch: None,
            creates: 0,
            publishes: 0,
            parked: vec![],
            developers: vec![],
            reviews: vec![],
            posted_reviews: vec![],
            fail_ci: false,
            pending_ci: false,
            checks: None,
            draft_writes: vec![],
            request_change: false,
            lose_reply: None,
            invalid_review: false,
            developer_has_questions: false,
            developer_questions: 0,
            question_text: None,
            ambiguity: false,
            replies: vec![],
            post_review_outage: false,
            deny_pr: false,
            close_during_rework: false,
            slow_calls: 0,
            probe_calls: Default::default(),
            probe_order: vec![],
            probe_active: 0,
            probe_peak: 0,
            pause_turn: None,
            attempt_ids: Vec::new(),
            run_fault: None,
            rebuild_thread: false,
            verify_run: None,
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
        let service = &self.cfg.service;
        let store = Store::open(&service.database).await.unwrap();
        let git = Git::new(
            service.workspace_root.clone(),
            service.git_name.clone(),
            service.git_email.clone(),
            Duration::from_secs(service.command_timeout_seconds),
            self.external.clone(),
        );
        Engine::with_git(
            self.cfg.clone(),
            store,
            self.external.clone(),
            self.external.clone(),
            vec!["PRIVATE_KEY_FOR_TEST".into()],
            git,
        )
        .await
        .unwrap()
    }
    fn scenario(&self) -> std::sync::MutexGuard<'_, Scenario> {
        self.external.0.lock().unwrap()
    }
    fn sidebar(&self, id: &str, author: &str) -> IssueNotification {
        IssueNotification::SessionPrompted {
            issue_id: self.scenario().issue.id.clone(),
            prompt: crate::linear::SessionPrompt {
                id: id.into(),
                session_id: "session".into(),
                author_id: author.into(),
                body: format!("Sidebar feedback {id}"),
            },
        }
    }

    async fn job(&self) -> Job {
        self.store.jobs().await.unwrap().pop().expect("no job")
    }
    fn github(&self, event: Event) -> GithubNotification {
        GithubNotification {
            repository: self.cfg.repositories[0].github_repo.clone(),
            event,
        }
    }

    fn issue_event(&self) -> IssueNotification {
        issue_event(&self.scenario().issue)
    }

    async fn tick(&self, engine: &Engine) -> anyhow::Result<()> {
        engine.route(self.issue_event()).await?;
        let issue = self.scenario().issue.id.clone();
        if let Some(job) = self.store.checkpoint(&issue).await?
            && job.phase == Phase::WaitingForHuman
            && let Some(parent) = job
                .clarification
                .as_ref()
                .and_then(|question| question.comment_id.as_deref())
        {
            let replies = self.scenario().replies.clone();
            for (thread, author, _) in &replies {
                if thread == parent {
                    engine
                        .route(comment_event(&issue, Some(thread), author))
                        .await?;
                }
            }
        }
        let task = engine
            .signals
            .lock()
            .unwrap()
            .pending
            .get(&issue)
            .map(|wake| wake.task.clone());
        if let Some(task) = task
            && let Err(error) = engine.advance(&task, false).await
            && !matches!(
                error.downcast_ref::<Fault>(),
                Some(Fault::Retry(..) | Fault::TurnRetry(..))
            )
        {
            return Err(error);
        }
        Ok(())
    }

    async fn until(&self, engine: &Engine, phase: Phase) -> Job {
        for _ in 0..20 {
            self.tick(engine).await.unwrap();
            let j = self.job().await;
            if j.phase == phase && j.pending.is_none() && j.desired.is_none() {
                return j;
            }
        }
        panic!("did not reach {phase:?}: {:?}", self.job().await);
    }
}

#[tokio::test]
async fn pass_publishes_review_and_parks_the_retained_worker() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let mut job = f.start_cycle(&engine, Phase::Reviewing).await;
    job.work.sandbox = Some("retained-worker".into());
    job.reviewer_thread = Some(REVIEW_SESSION.into());
    job.attempt = Some((Role::Reviewer, "legacy-attempt".into()));
    f.store.save(&job).await.unwrap();

    let ready = f.deliver_until(&engine, Phase::ReadyForHuman).await;
    f.deliver(&engine).await.unwrap();
    let s = f.scenario();
    let pr = s.pr.as_ref().unwrap();
    assert!(!pr.draft && !pr.merged && ready.approved(pr));
    assert_eq!(s.posted_reviews[0].1.verdict, super::Verdict::Pass);
    assert_eq!(s.issue.state, state("In Review"));
    assert_eq!(s.parked, ["retained-worker"]);
    assert_eq!(ready.work.sandbox, job.work.sandbox);
    assert_eq!(ready.session, job.session);
    assert_eq!(ready.reviewer_thread, job.reviewer_thread);
    assert!(s.attempt_ids.last().unwrap().starts_with("review-"));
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
        assert_eq!(s.posted_reviews.len(), 2);
        let rejected = &s.posted_reviews[0].1;
        assert_eq!(rejected.verdict, super::Verdict::Fail);
        assert_eq!(rejected.head_sha, s.reviews[0].0);
        assert_eq!(rejected.findings[0].evidence, "drops the second record");
        assert!(
            !s.comments
                .iter()
                .any(|c| c.body.contains("drops the second record"))
        );
        assert!(!s.pr.as_ref().unwrap().draft);
        s.comments.len()
    };
    drop(engine);
    let engine = f.start().await;
    f.tick(&engine).await.unwrap();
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
    f.tick(&engine).await.unwrap();
    assert!(f.job().await.cleaned);
    assert!(!merged.work.path.exists());
}

#[tokio::test]
async fn clarification_resolves_review_finding_on_the_same_commit() {
    let f = Fixture::new().await;
    {
        let mut s = f.scenario();
        s.request_change = true;
        s.ambiguity = true;
    }
    let engine = f.start().await;
    let rework = f.until(&engine, Phase::Developing).await;
    {
        let mut s = f.scenario();
        s.no_edit = true;
        s.developer_questions = 1;
    }
    let waiting = f.until(&engine, Phase::WaitingForHuman).await;
    let parent = waiting
        .clarification
        .as_ref()
        .unwrap()
        .comment_id
        .as_deref()
        .unwrap();
    reply(&f, parent, "human", false, "The current order is correct.");
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert_eq!(ready.head, rework.head);
    assert_eq!(ready.base, rework.base);
    assert_eq!(ready.session, rework.session);
    assert_eq!(ready.reviewer_thread, rework.reviewer_thread);
    assert_eq!(s.publishes, 1);
    assert_eq!(s.posted_reviews[0].1.verdict, super::Verdict::Fail);
    assert_eq!(s.posted_reviews[1].1.verdict, super::Verdict::Pass);
    assert_ne!(s.posted_reviews[0].0, s.posted_reviews[1].0);
    assert!(s.developer_prompts[1].contains("Confirm the required order with the assignee"));
    assert!(s.reviewer_prompts[1].contains("The current order is correct."));
}

#[tokio::test]
async fn retry_resumes_a_legacy_no_commit_block_with_the_same_workspace_and_pr() {
    let f = Fixture::new().await;
    f.scenario().request_change = true;
    let engine = f.start().await;
    let mut blocked = f.until(&engine, Phase::Developing).await;
    blocked.phase = Phase::Blocked;
    blocked.reason = Some("rework produced no new commit".into());
    blocked.issue.state = state("Blocked");
    blocked.work.sandbox = Some("retained-worker".into());
    f.store.save(&blocked).await.unwrap();
    {
        let mut s = f.scenario();
        s.issue.state = state("Blocked");
        s.no_edit = true;
    }
    drop(engine);

    let engine = f.start().await;
    engine
        .route(IssueNotification::SessionCreated {
            issue_id: blocked.issue.id.clone(),
        })
        .await
        .unwrap();
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(ready.head, blocked.head);
    assert_eq!(ready.work.branch, blocked.work.branch);
    assert_eq!(ready.work.path, blocked.work.path);
    assert_eq!(ready.work.sandbox, blocked.work.sandbox);
    assert_eq!(ready.session, blocked.session);
    assert_eq!(ready.reviewer_thread, blocked.reviewer_thread);
    assert_eq!(ready.pr.unwrap().number, blocked.pr.unwrap().number);
    assert!(ready.reason.is_none());
    let s = f.scenario();
    assert_eq!(s.publishes, 1);
    assert_eq!(s.posted_reviews.len(), 2);
}

#[tokio::test]
async fn threaded_feedback_gets_a_fresh_review_budget_in_the_same_developer_thread() {
    let mut f = Fixture::new().await;
    f.cfg.workflow.max_review_rounds = 1;
    let engine = f.start().await;
    let first = f.until(&engine, Phase::ReadyForHuman).await;
    let issue = first.issue.id.clone();
    let parent = {
        let mut s = f.scenario();
        let parent = s
            .comments
            .iter()
            .find(|c| c.body.contains("PR ready for human review"))
            .unwrap()
            .id
            .clone();
        s.comments.push(Comment {
            id: "issue-discussion".into(),
            body: "The index must preserve the original record order.".into(),
            parent_id: Some(parent.clone()),
            author_id: Some("human".into()),
            ..Default::default()
        });
        parent
    };
    engine
        .route(comment_event(&issue, Some(&parent), "human"))
        .await
        .unwrap();
    let second = f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(first.session, second.session);
    assert_eq!(second.round, 1);
    let s = f.scenario();
    assert_eq!(s.reviews.len(), 2);
    assert_eq!(s.creates, 1);
    let context: serde_json::Value =
        serde_json::from_str(s.developer_prompts[1].split_once('\n').unwrap().1).unwrap();
    let thread = context["issue_comments"].as_array().unwrap();
    assert_eq!(thread[0]["id"], parent);
    assert!(
        thread[0]["body"]
            .as_str()
            .unwrap()
            .contains("PR ready for human review")
    );
    assert_eq!(thread[1]["parent_id"], thread[0]["id"]);
    assert_eq!(thread[1]["author_id"], "human");
    assert!(s.reactions.iter().any(|id| id == "issue-discussion"));
    assert!(
        thread[1]["body"]
            .as_str()
            .unwrap()
            .contains("preserve the original record order")
    );
}

#[tokio::test]
async fn human_feedback_requires_fresh_review_even_without_a_new_commit() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let first = f.until(&engine, Phase::ReadyForHuman).await;
    {
        let mut scenario = f.scenario();
        scenario.no_edit = true;
        scenario.comments.push(Comment {
            id: "feedback".into(),
            body: "Confirm that empty input is covered.".into(),
            ..Default::default()
        });
    }
    engine
        .route(comment_event(&first.issue.id, None, "human"))
        .await
        .unwrap();
    let latest = f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(latest.head, first.head);
    assert_eq!(latest.reviewer_thread, first.reviewer_thread);
    assert_eq!(latest.session, first.session);
    let scenario = f.scenario();
    assert_eq!(scenario.reviews.len(), 2);
    assert_eq!(scenario.reviews[0], scenario.reviews[1]);
    assert_eq!(scenario.creates, 1);
}

#[tokio::test]
async fn a_new_review_cycle_completes_the_session_once_on_the_same_head() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let initial = f.until(&engine, Phase::ReadyForHuman).await;
    f.scenario().no_edit = true;
    f.scenario().issue.state = state("Todo");
    let revised = f.until(&engine, Phase::ReadyForHuman).await;
    f.tick(&engine).await.unwrap();
    assert_eq!(initial.head, revised.head);
    let scenario = f.scenario();
    assert_eq!(scenario.reviews.len(), 2);
    assert_eq!(
        scenario
            .activities
            .iter()
            .filter(|activity| { activity.contains("independent review and CI passed") })
            .count(),
        2
    );
}

#[tokio::test]
async fn session_completion_retries_without_reposting_the_issue_comment_or_reactivating() {
    let f = Fixture::new().await;
    f.scenario().fail_activity = Some("ready for human review");
    let engine = f.start().await;
    let before = f.until(&engine, Phase::AwaitingCI).await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    f.tick(&engine).await.unwrap();
    f.tick(&engine).await.unwrap();
    assert_eq!(ready.session, before.session);
    assert!(before.reviewer_thread.is_none());
    assert_eq!(ready.reviewer_thread.as_deref(), Some(REVIEW_SESSION));
    assert_eq!(ready.work.path, before.work.path);
    assert!(ready.work.path.is_dir());
    let scenario = f.scenario();
    assert_eq!(
        scenario
            .comments
            .iter()
            .filter(|c| c.body.contains("PR ready for human review"))
            .count(),
        1
    );
    let last: serde_json::Value =
        serde_json::from_str(scenario.activities.last().unwrap()).unwrap();
    assert_eq!(last["content"]["type"], "response");
    assert_eq!(last["ephemeral"], false);
    assert_eq!(
        scenario
            .activities
            .iter()
            .filter(|a| a.contains("ready for human review"))
            .count(),
        1
    );
}

#[tokio::test]
async fn late_session_creation_gets_the_existing_result() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    f.scenario().activities.clear();
    engine
        .route(IssueNotification::SessionCreated {
            issue_id: ready.issue.id,
        })
        .await
        .unwrap();
    f.tick(&engine).await.unwrap();
    let scenario = f.scenario();
    assert_eq!(scenario.activities.len(), 1);
    assert!(scenario.activities[0].contains("ready for human review"));
    assert_eq!(scenario.developers.len(), 1);
    assert_eq!(scenario.reviews.len(), 1);
}

#[tokio::test]
async fn after_restart_ci_completes_the_original_linear_session() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::body_partial_json};
    let f = Fixture::new().await;
    f.scenario().pending_ci = true;
    let issue_id = f.scenario().issue.id.clone();
    sqlx::query("INSERT INTO linear_sessions VALUES(?, ?)")
        .bind(&issue_id)
        .bind("original-session")
        .execute(f.store.pool())
        .await
        .unwrap();
    let engine = f.start().await;
    let awaiting = f.until(&engine, Phase::AwaitingCI).await;
    for _ in 0..3 {
        f.tick(&engine).await.unwrap();
    }
    assert!(awaiting.pr.as_ref().unwrap().draft);
    assert!(f.scenario().reviewer_prompts.is_empty());
    assert_eq!(f.job().await.phase, Phase::AwaitingCI);
    drop(engine);
    let server = MockServer::start().await;
    Mock::given(body_partial_json(json!({"variables":{"input":{
        "agentSessionId": "original-session", "content": {"type":"response"}
    }}})))
    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "data":{"result":{"success":true,"node":{"id":"completed"}}}
    })))
    .expect(1)
    .mount(&server)
    .await;
    let restarted_store = Store::open(&f.cfg.service.database).await.unwrap();
    f.scenario().linear = Some(Arc::new(
        crate::linear::tests::client(&server)
            .with_session_store(restarted_store.pool().clone())
            .await
            .unwrap(),
    ));
    f.scenario().pending_ci = false;
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(ready.session, awaiting.session);
    assert_eq!(ready.reviewer_thread.as_deref(), Some(REVIEW_SESSION));
}

#[tokio::test]
async fn sidebar_recovers_only_an_authorised_missing_association() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::body_partial_json};
    let f = Fixture::new().await;
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    let server = MockServer::start().await;
    for (id, kind, body) in [
        (
            "session",
            "response",
            "Use the Linear issue discussion for requirements and clarification.",
        ),
        (
            "session",
            "response",
            "Use the GitHub PR for implementation feedback or the Linear issue for requirements.",
        ),
        (
            "stale",
            "response",
            "This session is no longer current. Use the latest Looma session on the issue.",
        ),
    ] {
        Mock::given(body_partial_json(json!({"variables":{"input":{
            "agentSessionId":id,"content":{"type":kind,"body":body}
        }}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"result":{"success":true,"node":{"id":"activity"}}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    }
    f.scenario().linear = Some(Arc::new(
        crate::linear::tests::client(&server)
            .with_session_store(f.store.pool().clone())
            .await
            .unwrap(),
    ));
    let session = || {
        sqlx::query_scalar::<_, String>("SELECT session_id FROM linear_sessions WHERE issue_id=?")
            .bind(&ready.issue.id)
            .fetch_optional(f.store.pool())
    };

    engine
        .route(f.sidebar("unauthorised", "teammate"))
        .await
        .unwrap();
    assert_eq!(session().await.unwrap(), None);
    engine.route(f.sidebar("legacy", "human")).await.unwrap();
    assert_eq!(session().await.unwrap().as_deref(), Some("session"));
    let IssueNotification::SessionPrompted {
        issue_id,
        mut prompt,
    } = f.sidebar("old", "human")
    else {
        unreachable!()
    };
    prompt.session_id = "stale".into();
    engine
        .route(IssueNotification::SessionPrompted { issue_id, prompt })
        .await
        .unwrap();
    assert_eq!(session().await.unwrap().as_deref(), Some("session"));
}

#[tokio::test]
async fn github_feedback_steers_development_and_queues_during_review() {
    for role in [Role::Developer, Role::Reviewer] {
        let mut f = Fixture::new().await;
        f.cfg.service.poll_interval_seconds = 1;
        let engine = f.start().await;
        let ready = f.until(&engine, Phase::ReadyForHuman).await;
        let handled: &[_] = match role {
            Role::Developer => &["comment-30", "comment-31"],
            Role::Reviewer => &["comment-31"],
        };
        if role == Role::Reviewer {
            f.scenario().issue.state = state("In Progress");
            f.until(&engine, Phase::Reviewing).await;
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        {
            let mut s = f.scenario();
            s.no_edit = true;
            s.prompt_turn = Some((role, entered.clone(), release.clone()));
        }
        if role == Role::Developer {
            let question = github_message("comment-30", Thread::Comment(30), "Why this index?");
            engine
                .route_github(f.github(Event::Discussion(7, Box::new(question))))
                .await
                .unwrap();
        }
        let stop = CancellationToken::new();
        let worker = engine.clone();
        let shutdown = stop.clone();
        let daemon = tokio::spawn(async move { worker.run(shutdown).await });
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();

        let followup = github_message(
            "comment-31",
            Thread::Comment(31),
            "What about record ordering?",
        );
        engine
            .route_github(f.github(Event::Discussion(7, Box::new(followup))))
            .await
            .unwrap();
        release.notify_one();
        f.wait_for_github_handled(&ready.issue.id, handled).await;
        stop.cancel();
        daemon.await.unwrap().unwrap();
        drop(engine);
        f.assert_reopened_github_handled(&ready.issue.id, handled)
            .await;
        let s = f.scenario();
        assert!(
            s.github_replies
                .iter()
                .any(|(message, _, _)| message.id == "comment-31")
        );
        assert_eq!(s.steered.len(), usize::from(role == Role::Developer));
        if role == Role::Reviewer {
            assert!(
                s.developer_prompts
                    .last()
                    .unwrap()
                    .contains("What about record ordering?")
            );
            assert!(
                !s.reviewer_prompts
                    .last()
                    .unwrap()
                    .contains("What about record ordering?")
            );
        }
    }
}

#[tokio::test]
async fn sidebar_redirect_preserves_pr_readiness() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let first = f.until(&engine, Phase::ReadyForHuman).await;
    engine.route(f.sidebar("followup", "human")).await.unwrap();
    f.tick(&engine).await.unwrap();
    let current = f.job().await;
    let s = f.scenario();
    assert_eq!(current.phase, Phase::ReadyForHuman);
    assert_eq!(current.head, first.head);
    assert_eq!(s.reviews.len(), 1);
    assert_eq!(s.developers.len(), 1);
}

#[tokio::test]
async fn quota_reset_releases_agent_dispatch_across_controller_restart() {
    let f = Fixture::new().await;
    let reset = super::now() + 3;
    f.scenario().rate_limits.push(RateLimitSnapshot {
        limit_id: None,
        limit_name: None,
        primary: None,
        secondary: Some(RateLimitWindow {
            used_percent: 100,
            window_duration_mins: Some(300),
            resets_at: Some(reset),
        }),
        credits: None,
    });
    let engine = f.start().await;
    f.tick(&engine).await.unwrap();
    f.tick(&engine).await.unwrap();
    assert_eq!(f.store.cooldown("Codex").await.unwrap(), Some(reset));
    assert!(f.scenario().developers.is_empty());
    f.scenario().rate_limits.clear();
    let engine = f.start().await;
    f.tick(&engine).await.unwrap();
    assert!(f.scenario().developers.is_empty());
    while super::now() < reset {
        sleep(Duration::from_millis(50)).await;
    }
    f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(f.scenario().creates, 1);
}

#[tokio::test]
async fn failed_checks_return_to_development_before_independent_review() {
    let f = Fixture::new().await;
    f.scenario().fail_ci = true;
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert_eq!(s.developers.len(), 2);
    assert_eq!(s.reviews.len(), 1);
    assert_eq!(s.reviews[0].0, ready.head.as_deref().unwrap());
    assert!(s.developer_prompts[1].contains("regression-linux"));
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
    f.tick(&engine).await.unwrap();
    {
        let mut s = f.scenario();
        assert_eq!(s.developers.len(), 1);
        assert!(s.reviewer_prompts.is_empty());
        s.issue.state = state("Todo");
        s.fail_ci = false;
    }
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(ready.work.path, blocked.work.path);
}

#[tokio::test]
async fn stale_verdict_never_opens_human_review() {
    let f = Fixture::new().await;
    f.scenario().invalid_review = true;
    let engine = f.start().await;
    let blocked = f.until(&engine, Phase::Blocked).await;
    assert_eq!(f.scenario().issue.state, state("Blocked"));
    assert!(blocked.last_ready.is_none());
    assert_eq!(f.scenario().reviews.len(), 1);
}

#[tokio::test]
async fn restart_after_uncertain_clarification_post_reuses_the_comment_and_thread() {
    let f = Fixture::new().await;
    {
        let mut scenario = f.scenario();
        scenario.developer_questions = 1;
        scenario.lose_reply = Some("Clarification required");
    }
    let engine = f.start().await;
    engine.route(f.issue_event()).await.unwrap();
    let error = f.deliver(&engine).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Fault>(),
        Some(Fault::Retry(..))
    ));
    drop(engine);
    let interrupted = f.job().await;
    let marker = &interrupted.pending.as_ref().unwrap().marker;
    let engine = f.start().await;
    let waiting = f.deliver_until(&engine, Phase::WaitingForHuman).await;
    let question = waiting.clarification.unwrap();
    assert_eq!(waiting.session, interrupted.session);
    reply(
        &f,
        question.comment_id.as_deref().unwrap(),
        "human",
        false,
        "Use stable ordering.",
    );
    engine
        .route(comment_event(
            &waiting.issue.id,
            question.comment_id.as_deref(),
            "human",
        ))
        .await
        .unwrap();
    f.deliver_until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert_eq!(
        s.comments
            .iter()
            .filter(|c| c.body.contains(marker))
            .count(),
        1
    );
    assert_eq!(s.developers.len(), 2);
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
        f.tick(&engine).await.unwrap();
    }
    let waiting = f.job().await;
    assert_ne!(waiting.phase, Phase::ReadyForHuman);
    {
        let mut s = f.scenario();
        assert!(!first.approved(s.pr.as_ref().unwrap()));
        assert_eq!(s.reviews.len(), 1);
        assert!(s.pr.as_ref().unwrap().draft);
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
    f.tick(&engine).await.unwrap();
    assert!(f.store.jobs().await.unwrap().is_empty());
    {
        let mut s = f.scenario();
        s.issue.delegate = Some("looma-actor".into());
        s.issue.blockers.push(Blocker {
            id: "other".into(),
            completed: false,
        });
    }
    f.tick(&engine).await.unwrap();
    assert!(f.scenario().developers.is_empty());
    let activity: serde_json::Value =
        serde_json::from_str(f.scenario().activities.last().unwrap()).unwrap();
    assert_eq!(activity["content"]["action"], "Waiting for dependencies");
    assert_eq!(activity["ephemeral"], true);
    f.scenario().issue.blockers[0].completed = true;
    f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(f.scenario().developers.len(), 1);
}

#[tokio::test]
async fn restart_recovers_the_draft_created_before_a_lost_response() {
    let f = Fixture::new().await;
    f.scenario().lose_reply = Some("PR publication");
    let engine = f.start().await;
    f.start_cycle(&engine, Phase::Publishing).await;
    let error = f.deliver(&engine).await.unwrap_err();
    assert!(matches!(
        error.downcast_ref::<Fault>(),
        Some(Fault::Retry(..))
    ));
    let saved = f.job().await;
    assert!(saved.published_attempt && saved.pr.is_none());
    assert!(f.scenario().pr.as_ref().unwrap().draft);
    assert!(f.scenario().reviews.is_empty());
    drop(engine);
    let engine = f.start().await;
    let ready = f.deliver_until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert_eq!(s.creates, 1);
    assert_eq!(s.posted_reviews.len(), 1);
    assert_eq!(ready.pr.unwrap().number, 7);
}

#[tokio::test]
async fn stage_one_checkpoint_reuses_its_pr_and_matching_approval() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let original = f.until(&engine, Phase::ReadyForHuman).await;
    let mut checkpoint = serde_json::to_value(&original).unwrap();
    checkpoint["phase"] = json!("AwaitingCI");
    checkpoint.as_object_mut().unwrap().remove("pending_review");
    checkpoint["pr"].as_object_mut().unwrap().remove("draft");
    let saved: Job = serde_json::from_value(checkpoint).unwrap();
    f.store.save(&saved).await.unwrap();
    drop(engine);

    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(ready.head, original.head);
    assert_eq!(ready.pr.unwrap().number, original.pr.unwrap().number);
    let scenario = f.scenario();
    assert_eq!(scenario.creates, 1);
    assert_eq!(scenario.reviews.len(), 1);
    assert_eq!(scenario.posted_reviews.len(), 1);
}

#[tokio::test]
async fn recover_approved_review_before_readiness_without_rerunning() {
    let f = Fixture::new().await;
    f.scenario().lose_reply = Some("review publication");
    let engine = f.start().await;
    for _ in 0..6 {
        f.tick(&engine).await.unwrap();
        if f.scenario().lose_reply.is_none() {
            break;
        }
    }
    drop(engine);
    let reviewed = f.job().await;
    let marker = reviewed.pending_review.as_ref().unwrap().marker.clone();
    assert_eq!(reviewed.phase, Phase::Reviewing);
    assert!(reviewed.approved_spec.is_none());
    assert!(f.scenario().pr.as_ref().unwrap().draft);
    assert!(
        !f.scenario()
            .comments
            .iter()
            .any(|c| c.body.contains("PR ready for human review"))
    );
    let mut checkpoint = serde_json::to_value(&reviewed).unwrap();
    for (legacy, expected) in [
        ("approved", Some(super::Verdict::Pass)),
        ("changes_requested", Some(super::Verdict::Fail)),
        ("blocked", None),
        ("needs_input", None),
    ] {
        checkpoint["pending_review"]["review"]["verdict"] = json!(legacy);
        let loaded: Job = serde_json::from_value(checkpoint.clone()).unwrap();
        assert_eq!(
            loaded.pending_review.map(|pending| pending.review.verdict),
            expected
        );
    }
    checkpoint["pending_review"]["review"]["verdict"] = json!("approved");
    sqlx::query("UPDATE checkpoints SET data=? WHERE issue=?")
        .bind(checkpoint.to_string())
        .bind(&reviewed.issue.id)
        .execute(f.store.pool())
        .await
        .unwrap();
    let engine = f.start().await;
    f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert_eq!(s.reviews.len(), 1);
    assert_eq!(s.creates, 1);
    assert_eq!(s.posted_reviews.len(), 1);
    assert_eq!(s.posted_reviews[0].0, marker);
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
    f.tick(&engine).await.unwrap();
    let s = f.scenario();
    assert_eq!(s.issue.state, state("Blocked"));
    assert_eq!(s.developers.len(), 1);
    assert_eq!(s.reviews.len(), 1);
    assert_eq!(blocked.round, 1);
    assert_eq!(
        s.posted_reviews[0].1.findings[0].evidence,
        "drops the second record"
    );
    assert!(s.pr.as_ref().unwrap().draft);
}

#[tokio::test]
async fn durable_review_replayed_after_post_review_pr_outage() {
    let f = Fixture::new().await;
    f.scenario().post_review_outage = true;
    let engine = f.start().await;
    for _ in 0..8 {
        let _ = f.tick(&engine).await;
        if !f.scenario().post_review_outage {
            break;
        }
    }
    drop(engine);
    let job = f.job().await;
    assert_eq!(f.scenario().reviews.len(), 1);
    assert!(
        !f.scenario()
            .comments
            .iter()
            .any(|c| c.body.contains("PR ready for human review"))
    );
    f.store.save(&job).await.unwrap();
    let engine = f.start().await;
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert!(ready.approved(s.pr.as_ref().unwrap()));
    assert_eq!(s.reviews.len(), 1);
    assert_eq!(s.posted_reviews.len(), 1);
}

#[tokio::test]
async fn persistent_pr_permission_failure_still_delivers_linear_intervention() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.until(&engine, Phase::AwaitingCI).await;
    f.scenario().deny_pr = true;
    f.until(&engine, Phase::Blocked).await;
    f.tick(&engine).await.unwrap();
    let s = f.scenario();
    assert_eq!(s.issue.state, state("Blocked"));
    assert_eq!(
        s.comments
            .iter()
            .filter(|c| c.body.contains("access to PR revoked"))
            .count(),
        1
    );
    assert!(s.reviews.is_empty());
}

#[tokio::test]
async fn fresh_claim_accepts_an_authoritative_move_between_actionable_states() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    engine.route(f.issue_event()).await.unwrap();
    f.scenario().issue.state = state("In Review");
    let task = engine
        .signals
        .lock()
        .unwrap()
        .pending
        .values()
        .next()
        .unwrap()
        .task
        .clone();
    engine.advance(&task, false).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::Publishing);
    assert_eq!(f.scenario().developers.len(), 1);
}

#[tokio::test]
async fn slow_first_reconciliation_cannot_starve_next_job_in_daemon() {
    let mut f = Fixture::new().await;
    f.cfg.service.max_concurrent_issues = 1;
    f.cfg.service.poll_interval_seconds = 1;
    let engine = f.start().await;
    let mut slow = f.scenario().issue.clone();
    slow.id = "slow".into();
    slow.priority = 1;
    engine
        .event_sender()
        .send(issue_event(&slow))
        .await
        .unwrap();
    let events = engine.event_sender();
    let stop = CancellationToken::new();
    let cancel = stop.clone();
    let daemon = tokio::spawn(async move { engine.run(cancel).await });
    wait_for(&f, |scenario| scenario.slow_calls == 1).await;
    events.send(f.issue_event()).await.unwrap();
    let progress = timeout(Duration::from_secs(5), async {
        while f.scenario().developers.is_empty() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    stop.cancel();
    daemon.await.unwrap().unwrap();
    progress.expect("the first slow job starved all other work");
}

#[tokio::test]
async fn human_commit_waits_for_ci_and_duplicate_events_do_not_repeat_review() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let first = f.until(&engine, Phase::ReadyForHuman).await;
    let other = tempfile::tempdir().unwrap();
    let workspace = other.path();
    git(
        workspace,
        &[
            "clone",
            "-b",
            &first.work.branch,
            &f.cfg.repositories[0].clone_url,
            ".",
        ],
    );
    fs::write(workspace.join("operator"), "human commit").unwrap();
    git(workspace, &["add", "operator"]);
    git(workspace, &["commit", "-m", "operator update"]);
    let operator = git(workspace, &["rev-parse", "HEAD"]);
    git(workspace, &["push", "origin", &first.work.branch]);
    f.scenario().pending_ci = true;
    for _ in 0..2 {
        engine.route_github(f.github(Event::Pull(7))).await.unwrap();
    }
    let waiting = f.until(&engine, Phase::AwaitingCI).await;
    assert_eq!(waiting.head.as_deref(), Some(operator.as_str()));
    assert!(waiting.approved_spec.is_none() && waiting.pr.as_ref().unwrap().draft);
    assert_eq!(git(&waiting.work.path, &["rev-parse", "HEAD"]), operator);
    assert_eq!(f.scenario().reviews.len(), 1);

    f.scenario().pending_ci = false;
    for _ in 0..3 {
        engine
            .route_github(f.github(Event::Checks(operator.clone())))
            .await
            .unwrap();
    }
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    engine.route_github(f.github(Event::Pull(7))).await.unwrap();
    f.tick(&engine).await.unwrap();
    let s = f.scenario();
    assert_eq!(s.creates, 1);
    assert_eq!(s.developers.len(), 1);
    assert_eq!(s.reviews.len(), 2);
    assert_eq!(s.reviews[1].0, operator);
    assert!(ready.approved(s.pr.as_ref().unwrap()));
}

#[tokio::test]
async fn failed_rerun_after_readiness_triggers_reviewed_rework() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.until(&engine, Phase::ReadyForHuman).await;
    f.scenario().pending_ci = true;
    f.tick(&engine).await.unwrap();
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
    f.scenario().lose_reply = Some("review publication");
    f.until(&engine, Phase::Reviewing).await;
    f.tick(&engine).await.unwrap();
    let j = f.job().await;
    assert!(j.pending_review.is_some());
    f.store.save(&j).await.unwrap();
    {
        let mut s = f.scenario();
        s.issue.description = "New requirement".into();
        s.issue.blockers.push(Blocker {
            id: "dep".into(),
            completed: false,
        });
    }
    f.tick(&engine).await.unwrap();
    f.scenario().issue.blockers.clear();
    f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(f.scenario().reviews.len(), 2);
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
    f.tick(&engine).await.unwrap();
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
        f.tick(&engine).await.unwrap();
    }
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
    j.published_attempt = true;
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
        f.tick(&engine).await.unwrap();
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
    f.scenario().fail_activity = Some("\"type\":\"error\"");
    let blocked = f.until(&engine, Phase::Blocked).await;
    assert_eq!(blocked.session.as_deref(), Some(SESSION));
    assert!(blocked.work.path.join("change").is_file());
    assert_eq!(f.scenario().creates, 0);

    assert!(f.scenario().fail_activity.is_none());
    assert_eq!(
        f.scenario()
            .comments
            .iter()
            .filter(|c| c.body.contains("Human input required"))
            .count(),
        1
    );
    let activity: serde_json::Value =
        serde_json::from_str(f.scenario().activities.last().unwrap()).unwrap();
    assert_eq!(activity["content"]["type"], "error");
    assert_eq!(activity["ephemeral"], false);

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
            parent_id: Some(parent.into()),
            author_id: Some(user.into()),
            ..Default::default()
        },
    ));
}

#[tokio::test]
async fn resumes_developer_questions_across_restarts() {
    let f = Fixture::new().await;
    f.scenario().developer_questions = 2;
    let engine = f.start().await;
    let first = f
        .until(&engine, Phase::WaitingForHuman)
        .await
        .clarification
        .unwrap();
    let first_id = first.comment_id.unwrap();
    assert_eq!(first.session, SESSION);
    reply(&f, "different-thread", "human", false, "unrelated");
    reply(&f, &first_id, "different-user", false, "unauthorized");
    reply(&f, &first_id, "human", true, "automation");
    let engine = f.start().await;
    f.tick(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::WaitingForHuman);
    assert_eq!(f.scenario().developers.len(), 1);

    reply(&f, &first_id, "human", false, "First answer");
    f.tick(&engine).await.unwrap();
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
    f.tick(&engine).await.unwrap();
    assert_eq!(f.scenario().developers.len(), 2);

    reply(&f, &second_id, "human", false, "Second answer");
    f.tick(&engine).await.unwrap();
    let ready = f.until(&engine, Phase::ReadyForHuman).await;
    assert!(ready.clarification.is_none());
    assert_eq!(ready.round, 1);
    assert_eq!(ready.reviewer_thread.as_deref(), Some(REVIEW_SESSION));
    let s = f.scenario();
    assert_eq!(s.creates, 1);
    assert!(s.reviewer_prompts[0].contains("First answer"));
    assert!(s.reviewer_prompts[0].contains("Second answer"));
}

#[tokio::test]
async fn an_edited_clarification_supersedes_the_old_answer_for_both_threads() {
    let f = Fixture::new().await;
    f.scenario().developer_questions = 1;
    let engine = f.start().await;
    let waiting = f.until(&engine, Phase::WaitingForHuman).await;
    let parent = waiting.clarification.unwrap().comment_id.unwrap();
    engine
        .route(f.sidebar("clarification-followup", "human"))
        .await
        .unwrap();
    f.tick(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::WaitingForHuman);
    reply(&f, &parent, "human", false, "Use ascending order.");
    let initial = f.until(&engine, Phase::ReadyForHuman).await;

    f.scenario().replies[0].2.body = "Use descending order.".into();
    // Model an edited comment arriving after the original answer was checkpointed.
    let engine = f.start().await;
    engine
        .route(comment_event(&initial.issue.id, Some(&parent), "human"))
        .await
        .unwrap();
    let revised = f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(revised.session, initial.session);
    assert_eq!(revised.reviewer_thread, initial.reviewer_thread);
    let scenario = f.scenario();
    for prompt in [
        scenario.developer_prompts.last().unwrap(),
        scenario.reviewer_prompts.last().unwrap(),
    ] {
        let context: serde_json::Value =
            serde_json::from_str(prompt.split_once('\n').unwrap().1).unwrap();
        assert_eq!(
            context["clarifications"][0]["answer"],
            "Use descending order."
        );
        assert!(!prompt.contains("Use ascending order."));
    }
}

#[tokio::test]
async fn todo_requeue_preserves_pending_review_link_and_findings() {
    let f = Fixture::new().await;
    f.scenario().request_change = true;
    f.scenario().lose_reply = Some("Independent review requested changes");
    let engine = f.start().await;
    for _ in 0..8 {
        f.tick(&engine).await.unwrap();
        if f.scenario().lose_reply.is_none() {
            break;
        }
    }
    let job = f.job().await;
    assert_eq!(job.phase, Phase::Developing);
    assert_eq!(
        job.feedback.as_deref(),
        job.pending.as_ref().map(|notice| notice.body.as_str())
    );
    f.store.save(&job).await.unwrap();
    f.scenario().issue.state = state("Todo");
    let engine = f.start().await;
    f.until(&engine, Phase::ReadyForHuman).await;
    let scenario = f.scenario();
    assert_eq!(scenario.developers.len(), 2);
    assert_eq!(scenario.reviews.len(), 2);
    assert_eq!(
        scenario.posted_reviews[0].1.findings[0].evidence,
        "drops the second record"
    );
    assert_eq!(
        scenario
            .comments
            .iter()
            .filter(|comment| comment
                .body
                .contains("Independent review requested changes"))
            .count(),
        1
    );
}

async fn wait_for(f: &Fixture, predicate: impl Fn(&Scenario) -> bool) {
    timeout(Duration::from_secs(12), async {
        while !predicate(&f.scenario()) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("dispatch did not reach the expected state");
}

#[tokio::test]
async fn apalis_retries_failed_delivery_and_enforces_worker_capacity() {
    let mut f = Fixture::new().await;
    f.cfg.service.max_concurrent_issues = 2;
    let engine = f.start().await;
    for issue in ["probe-retry", "probe-first", "probe-second", "probe-third"] {
        enqueue(&f, issue).await;
    }
    let stop = CancellationToken::new();
    let shutdown = stop.clone();
    let daemon = tokio::spawn(async move { engine.run(shutdown).await });
    wait_for(&f, |s| {
        s.probe_calls.len() == 4
            && s.probe_calls.get("probe-retry") == Some(&2)
            && s.probe_active == 0
    })
    .await;
    stop.cancel();
    daemon.await.unwrap().unwrap();
    assert_eq!(f.scenario().probe_peak, 2);
}

#[tokio::test]
async fn apalis_recovers_orphaned_delivery_after_controller_restart() {
    let f = Fixture::new().await;
    let first = f.start().await;
    let issue = "probe-orphan";
    enqueue(&f, issue).await;

    let crashed = tokio::spawn(async move { first.run(CancellationToken::new()).await });
    wait_for(&f, |s| s.probe_calls.get(issue) == Some(&1)).await;
    crashed.abort();
    assert!(crashed.await.unwrap_err().is_cancelled());
    f.scenario().probe_active = 0;

    let engine = f.start().await;
    let stop = CancellationToken::new();
    let shutdown = stop.clone();
    let daemon = tokio::spawn(async move { engine.run(shutdown).await });
    wait_for(&f, |s| {
        s.probe_calls.get(issue) == Some(&2) && s.probe_active == 0
    })
    .await;
    stop.cancel();
    daemon.await.unwrap().unwrap();
}

#[tokio::test]
async fn clarification_wait_releases_the_worker_and_only_a_matching_event_resumes_the_thread() {
    let mut f = Fixture::new().await;
    f.cfg.service.max_concurrent_issues = 1;
    f.cfg.service.poll_interval_seconds = 1;
    f.scenario().developer_questions = 1;
    f.scenario().fail_reaction = true;
    let engine = f.start().await;
    let events = engine.event_sender();
    events.send(f.issue_event()).await.unwrap();
    let stop = CancellationToken::new();
    let daemon = tokio::spawn({
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    wait_for(&f, |scenario| {
        scenario
            .comments
            .iter()
            .any(|comment| comment.body.contains("Clarification required"))
    })
    .await;
    enqueue(&f, "probe-while-waiting").await;
    wait_for(&f, |scenario| {
        scenario.probe_calls.get("probe-while-waiting") == Some(&1)
    })
    .await;
    assert_eq!(f.job().await.phase, Phase::WaitingForHuman);
    assert!(f.scenario().pr.is_none());
    let waiting = f.job().await;
    let parent = waiting.clarification.unwrap().comment_id.unwrap();
    let issue = waiting.issue.id;
    let reads = f.scenario().issue_reads;
    sleep(Duration::from_millis(1100)).await;
    assert_eq!(f.scenario().issue_reads, reads);
    assert_eq!(f.scenario().reply_reads, 0);

    f.scenario().replies.push((
        parent.clone(),
        "human".into(),
        Comment {
            id: "answer".into(),
            body: "Use stable ordering.".into(),
            ours: false,
            ..Default::default()
        },
    ));
    events
        .send(comment_event(&issue, Some(&parent), "teammate"))
        .await
        .unwrap();
    events
        .send(comment_event(&issue, Some("another-thread"), "human"))
        .await
        .unwrap();
    sleep(Duration::from_millis(350)).await;
    assert_eq!(f.job().await.phase, Phase::WaitingForHuman);
    assert_eq!(f.scenario().reply_reads, 0);
    assert!(f.scenario().reactions.is_empty());
    assert!(
        f.scenario()
            .activities
            .last()
            .unwrap()
            .contains("elicitation")
    );

    events
        .send(comment_event(&issue, Some(&parent), "human"))
        .await
        .unwrap();
    wait_for(&f, |s| {
        s.comments
            .iter()
            .any(|c| c.body.contains("PR ready for human review"))
    })
    .await;
    assert_eq!(f.job().await.session, waiting.session);
    assert!(f.scenario().developer_prompts[1].contains("Use stable ordering."));
    assert_eq!(f.scenario().reply_reads, 1);
    assert_eq!(f.scenario().reactions, ["answer"]);
    assert!(
        f.scenario()
            .activities
            .iter()
            .any(|a| a.contains("Resuming development"))
    );
    stop.cancel();
    daemon.await.unwrap().unwrap();
}

async fn enqueue(f: &Fixture, issue: &str) {
    use super::store::Dispatch;
    f.store
        .enqueue(
            &[Dispatch {
                issue: issue.into(),
            }],
            4,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn repeated_scheduling_keeps_one_active_apalis_delivery() {
    let mut f = Fixture::new().await;
    f.cfg.service.poll_interval_seconds = 1;
    let engine = f.start().await;
    enqueue(&f, "probe-orphan").await;
    let stop = CancellationToken::new();
    let daemon = tokio::spawn({
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    wait_for(&f, |s| s.probe_calls.get("probe-orphan") == Some(&1)).await;
    enqueue(&f, "probe-orphan").await;
    enqueue(&f, "probe-orphan").await;
    sleep(Duration::from_millis(500)).await;
    assert_eq!(f.scenario().probe_calls["probe-orphan"], 1);
    daemon.abort();
    let _ = daemon.await;
}

#[tokio::test]
async fn restoring_delegation_resumes_the_retained_issue() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let reviewing = f.until(&engine, Phase::Reviewing).await;
    f.scenario().issue.delegate = None;
    f.until(&engine, Phase::Cancelled).await;
    assert!(f.scenario().reviews.is_empty());
    assert!(f.scenario().pr.as_ref().unwrap().draft);
    f.scenario().issue.delegate = Some("looma-actor".into());
    let resumed = f.until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(resumed.work.path, reviewing.work.path);
    assert_eq!(resumed.work.branch, reviewing.work.branch);
    assert_eq!(resumed.session, reviewing.session);
    assert_eq!(f.scenario().creates, 1);
}

#[tokio::test]
async fn crash_during_development_redelivers_the_saved_turn() {
    restart_during_development(false).await;
}

#[tokio::test]
async fn controller_shutdown_preserves_the_saved_turn_for_reattachment() {
    restart_during_development(true).await;
}

async fn restart_during_development(graceful: bool) {
    let mut f = Fixture::new().await;
    f.cfg.service.poll_interval_seconds = 1;
    let entered = Arc::new(tokio::sync::Notify::new());
    f.scenario().pause_turn = Some(entered.clone());
    let engine = f.start().await;
    let events = engine.event_sender();
    events.send(f.issue_event()).await.unwrap();
    let shutdown = CancellationToken::new();
    let first = tokio::spawn({
        let shutdown = shutdown.clone();
        async move { engine.run(shutdown).await }
    });
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let active = f.job().await;
    assert_eq!(active.phase, Phase::Developing);
    assert_eq!(active.session.as_deref(), Some(SESSION));
    if graceful {
        shutdown.cancel();
        first.await.unwrap().unwrap();
        assert_eq!(f.job().await.attempt, active.attempt);
    } else {
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
    }

    let engine = f.start().await;
    let stop = CancellationToken::new();
    let second = tokio::spawn({
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    wait_for(&f, |s| {
        s.comments
            .iter()
            .any(|c| c.body.contains("PR ready for human review"))
    })
    .await;
    stop.cancel();
    second.await.unwrap().unwrap();
    let ready = f.job().await;
    assert_eq!(ready.work.path, active.work.path);
    assert_eq!(
        fs::read_to_string(ready.work.path.join("retained")).unwrap(),
        "partial work"
    );
    let scenario = f.scenario();
    assert_eq!(scenario.attempt_ids[0], scenario.attempt_ids[1]);
    assert_eq!(scenario.creates, 1);
}

#[tokio::test]
async fn migrates_latest_active_checkpoint_with_sandbox_and_session() {
    use sqlx::sqlite::SqliteConnectOptions;
    let fixture = Fixture::new().await;
    let engine = fixture.start().await;
    let job = fixture.until(&engine, Phase::ReadyForHuman).await;
    let migrations = tempfile::tempdir().unwrap();
    for file in fs::read_dir("migrations").unwrap() {
        let file = file.unwrap();
        if !file.file_name().to_string_lossy().starts_with("0008") {
            fs::copy(file.path(), migrations.path().join(file.file_name())).unwrap();
        }
    }
    let db = fixture._dir.path().join("old.sqlite");
    let pool = sqlx::SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::migrate::Migrator::new(migrations.path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let mut data = serde_json::to_value(&job).unwrap();
    data["session"] = json!(["codex", SESSION]);
    let (head, base) = (job.head.as_deref().unwrap(), job.base.as_deref().unwrap());
    data["evidence"] = json!({"specification": job.approved_spec,
        "review":{"verdict":"approved","head_sha":head,"base_sha":base}});
    data["ready"] = json!([format!("{head}:{base}")]);

    for generation in [1, 2] {
        data["work"]["sandbox"] = json!(format!("worker-{generation}"));
        sqlx::query("INSERT INTO issue_jobs VALUES(?,?,?)")
            .bind(&job.issue.id)
            .bind(generation)
            .bind(data.to_string())
            .execute(&pool)
            .await
            .unwrap();
    }
    let store = Store::open(&db).await.unwrap();
    let migrated = store.checkpoint(&job.issue.id).await.unwrap().unwrap();
    assert_eq!(migrated.work.sandbox.as_deref(), Some("worker-2"));
    assert_eq!(migrated.session.as_deref(), Some(SESSION));
    assert_eq!(migrated.work.branch, job.work.branch);
    assert!(migrated.approved(migrated.pr.as_ref().unwrap()));
    assert_eq!(migrated.last_ready, Some((head.into(), base.into())));
    assert_eq!(migrated.pr.unwrap().number, job.pr.unwrap().number);
}

#[tokio::test]
async fn removing_delegation_interrupts_an_active_turn() {
    let mut f = Fixture::new().await;
    f.cfg.service.poll_interval_seconds = 1;
    let entered = Arc::new(tokio::sync::Notify::new());
    f.scenario().pause_turn = Some(entered.clone());
    let engine = f.start().await;
    let events = engine.event_sender();
    events.send(f.issue_event()).await.unwrap();
    let stop = CancellationToken::new();
    let daemon = tokio::spawn({
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    f.scenario().issue.delegate = None;
    events.send(f.issue_event()).await.unwrap();
    timeout(Duration::from_secs(5), async {
        while f.job().await.phase != Phase::Cancelled {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(f.scenario().developers.is_empty());
    wait_for(&f, |s| {
        s.activities
            .iter()
            .any(|a| a.contains("Work stopped because"))
    })
    .await;
    assert!(f.scenario().pr.is_none());
    f.scenario().issue.delegate = Some("looma-actor".into());
    events.send(f.issue_event()).await.unwrap();
    wait_for(&f, |s| {
        s.comments
            .iter()
            .any(|c| c.body.contains("PR ready for human review"))
    })
    .await;
    stop.cancel();
    daemon.await.unwrap().unwrap();
    assert_eq!(f.scenario().creates, 1);
}

fn issue_event(issue: &Issue) -> IssueNotification {
    IssueNotification::IssueChanged {
        issue: serde_json::from_value(json!({
            "id":issue.id,"identifier":issue.identifier,"title":issue.title,
            "description":issue.description,"stateId":issue.state,"teamId":issue.team,
            "projectId":issue.project,"delegateId":issue.delegate,
            "assigneeId":issue.assignee,"priority":issue.priority,
            "createdAt":issue.created,"updatedAt":"2026-01-08T16:33:12.000Z"
        }))
        .unwrap(),
        removed: false,
        state_changed: false,
        human_routing_change: false,
    }
}

fn comment_event(issue: &str, parent: Option<&str>, author: &str) -> IssueNotification {
    IssueNotification::CommentChanged {
        issue_id: issue.into(),
        author_id: author.into(),
        parent_id: parent.map(str::to_owned),
        comment_id: "issue-discussion".into(),
    }
}

#[tokio::test]
async fn delegated_backlog_waits_for_todo_and_related_events_schedule_one_job() {
    let f = Fixture::new().await;
    f.scenario().issue.state = state("Backlog");
    let mut unrelated = f.scenario().issue.clone();
    unrelated.id = "unrelated".into();
    unrelated.state = state("Todo");
    unrelated.team = "other-team".into();
    let engine = f.start().await;
    let events = engine.event_sender();
    let stop = CancellationToken::new();
    let daemon = tokio::spawn({
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    events.send(issue_event(&unrelated)).await.unwrap();
    events.send(f.issue_event()).await.unwrap();
    sleep(Duration::from_millis(350)).await;
    assert!(f.store.jobs().await.unwrap().is_empty());
    assert_eq!(f.scenario().issue_reads, 0);

    let issue_id = f.scenario().issue.id.clone();
    events
        .send(IssueNotification::SessionCreated { issue_id })
        .await
        .unwrap();
    wait_for(&f, |s| {
        s.activities
            .iter()
            .any(|a| a.contains("configured active workflow state"))
    })
    .await;
    assert!(f.store.jobs().await.unwrap().is_empty());

    f.scenario().issue.state = state("Todo");
    for _ in 0..5 {
        events.send(f.issue_event()).await.unwrap();
    }
    wait_for(&f, |s| {
        s.activities
            .iter()
            .any(|activity| activity.contains("ready for human review"))
    })
    .await;
    stop.cancel();
    daemon.await.unwrap().unwrap();
    let scenario = f.scenario();
    assert_eq!(scenario.developers.len(), 1);
    assert_eq!(scenario.reviews.len(), 1);
    assert_eq!(scenario.creates, 1);
    assert!(
        scenario
            .activities
            .iter()
            .any(|activity| activity.contains("Editing files"))
    );
    assert!(
        scenario
            .activities
            .iter()
            .any(|activity| activity.contains("Running independent review"))
    );
}

#[tokio::test]
async fn delegation_after_an_actionable_status_queues_from_either_webhook() {
    for from_session in [false, true] {
        let mut f = Fixture::new().await;
        f.cfg.linear.development_state = "Rework".into();
        f.scenario().issue.state = state("Rework");
        f.scenario().issue.delegate = None;
        let engine = f.start().await;
        engine.route(f.issue_event()).await.unwrap();
        assert!(engine.signals.lock().unwrap().pending.is_empty());

        f.scenario().issue.delegate = Some("looma-actor".into());
        let issue_id = f.scenario().issue.id.clone();
        let event = if from_session {
            IssueNotification::SessionCreated {
                issue_id: issue_id.clone(),
            }
        } else {
            f.issue_event()
        };
        engine.route(event).await.unwrap();
        let task = engine.signals.lock().unwrap().pending[&issue_id]
            .task
            .clone();
        engine.advance(&task, true).await.unwrap();
        assert_eq!(f.job().await.phase, Phase::ReadyForHuman);
        assert_eq!(f.scenario().developers.len(), 1);
    }
}

#[tokio::test]
async fn agent_session_stop_interrupts_the_active_codex_turn_and_holds_the_issue() {
    let mut f = Fixture::new().await;
    f.cfg.service.poll_interval_seconds = 1;
    let entered = Arc::new(tokio::sync::Notify::new());
    f.scenario().pause_turn = Some(entered.clone());
    let issue = f.scenario().issue.id.clone();
    let engine = f.start().await;
    let events = engine.event_sender();
    let stop = CancellationToken::new();
    let daemon = tokio::spawn({
        let stop = stop.clone();
        async move { engine.run(stop).await }
    });
    events.send(f.issue_event()).await.unwrap();
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    f.scenario().fail_activity = Some("Stopped.");
    events
        .send(IssueNotification::StopRequested { issue_id: issue })
        .await
        .unwrap();
    wait_for(&f, |s| {
        s.activities
            .iter()
            .any(|activity| activity.contains("Stopped."))
    })
    .await;
    let stopped = f.job().await;
    assert!(f.scenario().fail_activity.is_none());
    assert_eq!(stopped.phase, Phase::Cancelled);
    assert!(stopped.session.is_some());
    assert!(stopped.work.path.is_dir());
    events.send(f.issue_event()).await.unwrap();
    sleep(Duration::from_millis(1100)).await;
    assert!(f.scenario().developers.is_empty());
    assert!(f.scenario().pr.is_none());
    assert_eq!(f.scenario().attempt_ids.len(), 1);
    let activity: serde_json::Value =
        serde_json::from_str(f.scenario().activities.last().unwrap()).unwrap();
    assert_eq!(activity["content"]["type"], "response");
    assert_eq!(activity["ephemeral"], false);
    stop.cancel();
    daemon.await.unwrap().unwrap();
}

fn github_message(id: &str, thread: Thread, body: &str) -> Message {
    Message {
        authorized: false,
        id: id.into(),
        thread,
        author: "alice".into(),
        body: body.into(),
        path: None,
        line: None,
        diff_hunk: None,
        parent: None,
    }
}

#[tokio::test]
async fn github_question_replies_and_thanks_preserves_ready_review() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let original = f.until(&engine, Phase::ReadyForHuman).await;
    f.scenario().no_edit = true;
    let question = github_message(
        "inline-12",
        Thread::Inline {
            id: 12,
            parent: Some(11),
            review: Some(8),
        },
        "Why this approach?",
    );
    for _ in 0..2 {
        engine
            .route_github(f.github(Event::Discussion(7, Box::new(question.clone()))))
            .await
            .unwrap();
    }
    f.tick(&engine).await.unwrap();
    engine
        .route_github(f.github(Event::Discussion(7, Box::new(question))))
        .await
        .unwrap();
    let thanks = github_message(
        "comment-13",
        Thread::Comment(13),
        "Thanks, that makes sense.",
    );
    engine
        .route_github(f.github(Event::Discussion(7, Box::new(thanks))))
        .await
        .unwrap();
    let mut outsider = github_message("comment-14", Thread::Comment(14), "Replace the index.");
    outsider.author = "outsider".into();
    engine
        .route_github(f.github(Event::Discussion(7, Box::new(outsider))))
        .await
        .unwrap();
    f.tick(&engine).await.unwrap();
    let current = f.job().await;
    let s = f.scenario();
    assert_eq!(current.phase, Phase::ReadyForHuman);
    assert_eq!(current.head, original.head);
    assert_eq!(current.approved_spec, original.approved_spec);
    assert_eq!(current.reviewer_thread, original.reviewer_thread);
    assert_eq!(s.reviews.len(), 1);
    assert_eq!(s.publishes, 1);
    assert_eq!(s.developers.len(), 3);
    assert!(!s.pr.as_ref().unwrap().draft);
    assert!(s.developer_prompts[1].contains("looma[bot]: preserve record order"));
    let (question, response, actionable) = &s.github_replies[0];
    assert!(matches!(
        question.thread,
        Thread::Inline {
            parent: Some(11),
            ..
        }
    ));
    assert_eq!(response.as_deref(), Some("Verified record ordering."));
    assert!(!actionable);
    assert_eq!(s.github_replies[1].1, None);
}

#[tokio::test]
async fn github_change_request_publishes_and_reviews_the_new_head() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let first = f.until(&engine, Phase::ReadyForHuman).await;
    let message = github_message(
        "review-18",
        Thread::Review(18),
        "Replace the index implementation.",
    );
    engine
        .route_github(f.github(Event::Discussion(7, Box::new(message))))
        .await
        .unwrap();
    let next = f.until(&engine, Phase::ReadyForHuman).await;
    let s = f.scenario();
    assert_eq!(s.creates, 1);
    assert_eq!(s.publishes, 2);
    assert_eq!(s.reviews.len(), 2);
    assert_ne!(first.head, next.head);
    assert_eq!(next.head.as_ref(), Some(&s.reviews[1].0));
    assert!(s.github_replies[0].2);
}

#[tokio::test]
async fn github_close_notification_completes_session_and_cleans_merged_workspace() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let first = f.until(&engine, Phase::ReadyForHuman).await;
    {
        let mut s = f.scenario();
        git(
            Path::new(&f.cfg.repositories[0].clone_url),
            &["merge", "--ff-only", &first.work.branch],
        );
        let pr = s.pr.as_mut().unwrap();
        pr.closed = true;
        pr.merged = true;
        pr.merge_sha = Some(pr.head.clone());
    }
    engine.route_github(f.github(Event::Pull(7))).await.unwrap();
    f.tick(&engine).await.unwrap();
    let merged = f.job().await;
    assert_eq!(merged.phase, Phase::Merged);
    assert!(merged.cleaned && !first.work.path.exists());
    let s = f.scenario();
    assert_eq!(s.issue.state, state("Done"));
    assert!(
        s.activities
            .last()
            .unwrap()
            .contains("The pull request was merged.")
    );
}
