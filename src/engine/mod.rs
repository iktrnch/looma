use crate::{
    agent::{
        Request, Role, Run, RunEvent, Runner,
        codex::{DynamicToolCall, DynamicToolCallResponse, DynamicToolOutput},
    },
    config::{Config, Repo, States},
    git::{Candidate, Checks, Git, GithubNotification},
    linear::{ActivityContent, IssueNotification},
    scheduling::{Dispatch, Outcome, Signals, Store, Wake, now},
};
use anyhow::{Context, Result};
pub(crate) use job::Job;
use job::{Clarification, Phase::*, spec};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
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
#[cfg(test)]
mod tests;
pub mod tracker;
pub mod types;
mod workflow;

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
                    cfg.linear
                        .resolve_team(&r.linear_team_id, &pairs)
                        .with_context(|| {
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
        i.delegate.as_deref() == Some(self.tracker.actor_id())
            && self
                .cfg
                .destination(&i.team, &i.project)
                .is_some_and(|dest| dest.key == r.key)
    }

    async fn clarify_destination(&self, issue: &Issue) -> Result<()> {
        if issue.delegate.as_deref() == Some(self.tracker.actor_id())
            && self.states.contains_key(&issue.team)
            && self.cfg.destination(&issue.team, &issue.project).is_none()
        {
            let marker = "Looma needs a repository";
            let body = format!(
                "{marker}\n\nWhich repository should I use? Select a mapped project or ask the operator to configure a unique mapping for this team."
            );
            self.tracker.comment(&issue.id, marker, &body).await?;
        }
        Ok(())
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
        let controller = async {
            self.store.recover_deliveries().await?;
            // Reconcile before the worker can spend a newly queued delivery's budget.
            if let Err(error) = self.schedule(true).await {
                warn!(%error, "Could not schedule startup reconciliation");
            }
            let engine = self.clone();
            let worker = self.store.run_worker(self.cfg.service.max_concurrent_issues, move |task| async move {
                engine.advance(&task, true).await.inspect_err(|error| {
                    warn!(issue_id = task.issue, error = %engine.clean(&error.to_string()), "Issue delivery failed");
                })
            });
            tokio::select! {
                biased;
                _ = self.dispatch_events(events, github) => Ok(()),
                result = worker => result,
            }
        };
        // The next controller reconciles interrupted deliveries using persisted threads.
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Ok(()),
            result = controller => result,
        }
    }

    async fn advance(&self, task: &Dispatch, continuous: bool) -> Result<Outcome> {
        let Some(mut active) = Signals::start(&self.signals, task) else {
            return Ok(Outcome::Completed);
        };
        // Another delivery can set a cooldown between the worker check and this turn.
        if self.store.cooldown("control").await?.is_some() {
            return Ok(Outcome::Deferred);
        }
        self.advance_job(task, continuous, &mut active.wake).await?;
        Ok(Outcome::Completed)
    }

    async fn advance_job(
        &self,
        task: &Dispatch,
        continuous: bool,
        wake: &mut Option<Wake>,
    ) -> Result<()> {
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
                if !stopped && let Some(issue) = &issue {
                    self.clarify_destination(issue).await?;
                }
                let repo = issue.as_ref().and_then(|issue| {
                    self.cfg
                        .destination(&issue.team, &issue.project)
                        .filter(|r| {
                            issue.delegate.as_deref() == Some(self.tracker.actor_id())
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
