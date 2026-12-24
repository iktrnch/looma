use crate::{
    agent::{
        Request, Role, Run, RunEvent, Runner,
        codex::{DynamicToolCall, DynamicToolCallResponse, DynamicToolOutput},
    },
    config::{Config, Repo, States},
    git::{Candidate, Checks, Git, GithubNotification},
    linear::{ActivityContent, IssueNotification},
};
use anyhow::{Context, Result};
use apalis::prelude::{BackendExt, WorkerBuilder, WorkerBuilderExt};
use events::{Signals, Wake};
use job::{Clarification, Job, Phase::*, spec};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use store::{Dispatch, Store, now};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracker::{Issue, Tracker};
use types::{Fault, Status, Verdict};
use uuid::Uuid;

mod events;
mod execution;
pub mod guard;
mod job;
pub mod store;
#[cfg(test)]
mod tests;
pub mod tracker;
pub mod types;
mod workflow;

pub fn order(i: &Issue, resume: bool) -> (u32, bool, String, String) {
    (
        if i.priority == 0 {
            u32::MAX
        } else {
            i.priority
        },
        !resume,
        i.created.clone(),
        i.id.clone(),
    )
}
#[derive(Clone)]
pub struct Engine {
    cfg: Arc<Config>,
    store: Store,
    tracker: Arc<dyn Tracker>,
    runner: Arc<dyn Runner>,
    secrets: Arc<Vec<String>>,
    git: Git,
    deployment: String,
    states: Arc<HashMap<String, States>>,
    signals: Arc<Mutex<Signals>>,
    events: mpsc::Sender<IssueNotification>,
    deliveries: Arc<Mutex<Option<mpsc::Receiver<IssueNotification>>>>,
    github_events: mpsc::Sender<GithubNotification>,
    github_deliveries: Arc<Mutex<Option<mpsc::Receiver<GithubNotification>>>>,
}
impl Engine {
    pub async fn with_git(
        cfg: Config,
        store: Store,
        tracker: Arc<dyn Tracker>,
        runner: Arc<dyn Runner>,
        secrets: Vec<String>,
        git: Git,
    ) -> Result<Self> {
        let deployment = store.deployment().await?;
        let mut states = HashMap::new();
        for r in &cfg.repositories {
            git.doctor(r).await?;
            if !states.contains_key(&r.linear_team_id) {
                let pairs = tracker.states(&r.linear_team_id).await?;
                states.insert(
                    r.linear_team_id.clone(),
                    cfg.linear.resolve(&pairs).with_context(|| {
                        format!("mapping Linear statuses for {}", r.linear_team_id)
                    })?,
                );
            }
        }
        let (events, deliveries) = mpsc::channel(128);
        let (github_events, github_deliveries) = mpsc::channel(128);
        Ok(Self {
            cfg: Arc::new(cfg),
            store,
            tracker,
            runner,
            git,
            deployment,
            states: Arc::new(states),
            secrets: Arc::new(secrets),
            signals: Arc::default(),
            events,
            github_events,
            github_deliveries: Arc::new(Mutex::new(Some(github_deliveries))),
            deliveries: Arc::new(Mutex::new(Some(deliveries))),
        })
    }
    fn scoped(&self, i: &Issue, r: &Repo) -> bool {
        i.team == r.linear_team_id
            && (r.linear_project_id.is_empty() || i.project == r.linear_project_id)
            && i.delegate.as_deref() == Some(self.tracker.actor_id())
    }
    async fn eligible(&self, i: &Issue, r: &Repo) -> Result<bool> {
        if !self.scoped(i, r) {
            return Ok(false);
        }
        for b in &i.blockers {
            if !b.completed {
                return Ok(false);
            }
            if let Some(j) = self.store.checkpoint(&b.id).await? {
                let Some(sha) =
                    j.pr.as_ref()
                        .filter(|p| p.merged)
                        .and_then(|p| p.merge_sha.as_ref())
                else {
                    return Ok(false);
                };
                if j.remote == r.github_repo && !self.git.base_contains(r, sha).await? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
    fn clean(&self, text: &str) -> String {
        let mut out = text.to_string();
        for secret in self.secrets.iter().filter(|s| !s.is_empty()) {
            out = out.replace(secret, "[REDACTED]")
        }
        let mut bearer = false;
        out.split_inclusive(char::is_whitespace)
            .map(|word| {
                let hide = bearer && !word.trim().is_empty();
                if !word.trim().is_empty() {
                    bearer = word.trim().eq_ignore_ascii_case("bearer");
                }
                if hide
                    || ["ghp_", "github_pat_", "ghs_", "sk-", "lin_api_", "AKIA"]
                        .iter()
                        .any(|prefix| word.contains(prefix))
                {
                    "[REDACTED] "
                } else {
                    word
                }
            })
            .collect()
    }
    fn control_deadline(&self, after: Option<u64>) -> i64 {
        let delay = after
            .unwrap_or(self.cfg.service.poll_interval_seconds)
            .max(1);
        // Round up so a whole-second deadline never shortens Retry-After.
        now()
            .saturating_add(i64::try_from(delay).unwrap_or(i64::MAX))
            .saturating_add(1)
    }

    async fn defer_control(&self, until: i64) -> Result<()> {
        warn!(until, "Control API rate limited");
        self.store.defer("control", until).await
    }
    pub async fn run(&self, shutdown: CancellationToken) -> Result<()> {
        let worker = WorkerBuilder::new(format!("looma-{}", Uuid::new_v4()))
            .backend(
                self.store
                    .queue()
                    .poll_with_interval(Duration::from_millis(250)),
            )
            .concurrency(self.cfg.service.max_concurrent_issues)
            .data(self.clone())
            .build(run_issue)
            .run();
        let events = self
            .deliveries
            .lock()
            .unwrap()
            .take()
            .context("engine already running")?;
        let github = self
            .github_deliveries
            .lock()
            .unwrap()
            .take()
            .context("engine already running")?;
        // The next controller reconciles interrupted deliveries using persisted threads.
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Ok(()),
            _ = self.dispatch_events(events, github) => Ok(()),
            result = worker => Ok(result?),
        }
    }

    async fn advance(&self, task: &Dispatch, continuous: bool) -> Result<()> {
        {
            let mut signals = self.signals.lock().unwrap();
            let std::collections::hash_map::Entry::Vacant(active) =
                signals.active.entry(task.issue.clone())
            else {
                return Ok(());
            };
            active.insert(CancellationToken::new());
        }
        let mut wake = None;
        let result = self.advance_job(task, continuous, &mut wake).await;
        let mut signals = self.signals.lock().unwrap();
        signals.active.remove(&task.issue);
        signals.steering.remove(&task.issue);
        if let Some(mut wake) = wake {
            // Apalis spent this delivery's budget on the wake it took.
            wake.task = task.clone();
            signals.restore(wake);
        }
        result
    }

    async fn advance_job(
        &self,
        task: &Dispatch,
        continuous: bool,
        wake: &mut Option<Wake>,
    ) -> Result<()> {
        if self.store.cooldown("control").await?.is_some() {
            return Ok(());
        }
        *wake = self.signals.lock().unwrap().pending.remove(&task.issue);
        let session_created = wake.as_ref().is_some_and(|wake| wake.session_created);
        let (mut job, repo) = match self.store.checkpoint(&task.issue).await? {
            Some(job) => {
                let Some(repo) = self
                    .cfg
                    .repositories
                    .iter()
                    .find(|r| r.key == job.repository)
                else {
                    *wake = None;
                    return Ok(());
                };
                if job.cleaned {
                    if session_created {
                        self.report_session(&job).await?;
                    }
                    *wake = None;
                    return Ok(());
                }
                (job, repo)
            }
            None => {
                let issue = self.tracker.issue(&task.issue).await?;
                let stopped = self.signals.lock().unwrap().stopped.contains(&task.issue);
                let repo = issue.as_ref().and_then(|issue| {
                    self.cfg.repositories.iter().find(|r| {
                        self.scoped(issue, r)
                            && self.states[&r.linear_team_id].actionable(&issue.state)
                    })
                });
                let (Some(issue), Some(repo), false) = (issue, repo, stopped) else {
                    if session_created && stopped {
                        self.tracker
                            .activity(
                                &task.issue,
                                ActivityContent::Response {
                                    body: events::STOPPED,
                                },
                                false,
                            )
                            .await;
                    } else if session_created {
                        self.report_thought(
                            &task.issue,
                            "Waiting for delegation in a configured active workflow state.",
                            true,
                        )
                        .await;
                    }
                    *wake = None;
                    return Ok(());
                };
                let work = self.git.work(repo, &issue.id, &issue.identifier);
                let job = Job::new(issue, repo, work);
                self.store.save(&job).await?;
                *wake = None;
                if session_created {
                    self.report_thought(&job.issue.id, "Issue accepted and queued.", false)
                        .await;
                }
                info!(issue = %job.issue.identifier, repository = %repo.key, "Issue delivery started");
                (job, repo)
            }
        };
        let states = &self.states[&repo.linear_team_id];
        loop {
            let phase = job.phase;
            if let Err(error) = self.step(&mut job, repo, states, wake.as_mut()).await {
                match error.downcast::<Fault>() {
                    Ok(Fault::Changed | Fault::Cancelled) => {}
                    Ok(Fault::RateLimited(after)) => {
                        return self.defer_control(self.control_deadline(after)).await;
                    }
                    Ok(Fault::Block(reason))
                        if !matches!(job.phase, Cancelled | Merged)
                            && (job.phase != Blocked
                                || job.pending.is_none() && job.desired.is_none()) =>
                    {
                        self.block_job(&mut job, repo, states, reason).await?;
                    }
                    Ok(fault) => return Err(fault.into()),
                    Err(error) => return Err(error),
                }
                *wake = None;
                return Ok(());
            }
            self.store.save(&job).await?;
            *wake = None;
            if job.phase != phase {
                info!(issue = %job.issue.identifier, from = ?phase, to = ?job.phase, "Workflow progressed");
            }
            if !continuous
                || !matches!(job.phase, Developing | Reviewing | Publishing | AwaitingCI)
                || job.phase == phase
            {
                return Ok(());
            }
            *wake = self.signals.lock().unwrap().pending.remove(&task.issue);
        }
    }

    async fn block_job(
        &self,
        job: &mut Job,
        repo: &Repo,
        states: &States,
        reason: String,
    ) -> Result<()> {
        let reason = self.clean(&reason);
        warn!(issue = %job.issue.identifier, sandbox = ?job.work.sandbox, %reason, "Issue blocked");
        job.phase = Blocked;
        job.reason = Some(reason.clone());
        job.notice(format!("**Human input required**\n\n{reason}"));
        job.desired = Some(states.blocked.clone());
        self.flush(job, repo).await
    }
}

async fn run_issue(task: Dispatch, engine: apalis::prelude::Data<Engine>) -> std::io::Result<()> {
    engine.advance(&task, true).await.map_err(|error| {
        warn!(issue_id = task.issue, error = %engine.clean(&error.to_string()), "Issue delivery failed");
        std::io::Error::other(error)
    })
}
