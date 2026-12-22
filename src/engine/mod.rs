use crate::{
    agent::{
        Request, Role, Run, RunEvent, Runner,
        codex::{DynamicToolCall, DynamicToolCallResponse, DynamicToolOutput},
    },
    config::{Config, Repo, States},
    git::{
        Candidate, Git,
        github::{Checks, Forge, Pr},
    },
    linear::{ActivityContent, IssueNotification},
};
use anyhow::{Context, Result};
use apalis::prelude::{BackendExt, WorkerBuilder, WorkerBuilderExt};
use events::Signals;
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
    forge: Arc<dyn Forge>,
    runner: Arc<dyn Runner>,
    secrets: Arc<Vec<String>>,
    git: Git,
    deployment: String,
    states: Arc<HashMap<String, States>>,
    signals: Arc<Mutex<Signals>>,
    events: mpsc::Sender<IssueNotification>,
    deliveries: Arc<Mutex<Option<mpsc::Receiver<IssueNotification>>>>,
}
impl Engine {
    #[cfg(test)]
    async fn new(
        cfg: Config,
        store: Store,
        tracker: Arc<dyn Tracker>,
        forge: Arc<dyn Forge>,
        runner: Arc<dyn Runner>,
        secrets: Vec<String>,
    ) -> Result<Self> {
        let service = &cfg.service;
        let git = Git::new(
            service.workspace_root.clone(),
            service.git_name.clone(),
            service.git_email.clone(),
            Duration::from_secs(service.command_timeout_seconds),
        );
        Self::with_git(cfg, store, tracker, forge, runner, secrets, git).await
    }

    pub async fn with_git(
        cfg: Config,
        store: Store,
        tracker: Arc<dyn Tracker>,
        forge: Arc<dyn Forge>,
        runner: Arc<dyn Runner>,
        secrets: Vec<String>,
        git: Git,
    ) -> Result<Self> {
        let deployment = store.deployment().await?;
        let mut states = HashMap::new();
        for r in &cfg.repositories {
            git.doctor(r)
                .await
                .with_context(|| format!("checking Git remote for {}", r.key))?;
            forge.doctor(r).await?;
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
        Ok(Self {
            cfg: Arc::new(cfg),
            store,
            tracker,
            forge,
            runner,
            git,
            deployment,
            states: Arc::new(states),
            secrets: Arc::new(secrets),
            signals: Arc::default(),
            events,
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
                if j.remote == r.github_repo && !self.git.contains(r, sha).await? {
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
    async fn defer(&self, source: &str, after: Option<u64>) -> Result<()> {
        let delay = after
            .unwrap_or(self.cfg.service.poll_interval_seconds)
            .max(1);
        let until = now().saturating_add(i64::try_from(delay).unwrap_or(i64::MAX));
        warn!(source, until, "rate limited");
        self.store.defer(source, until).await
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
        // The next controller reconciles interrupted deliveries using persisted threads.
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Ok(()),
            _ = self.dispatch_events(events) => Ok(()),
            result = worker => Ok(result?),
        }
    }

    async fn advance(&self, task: &Dispatch, continuous: bool) -> Result<()> {
        self.signals
            .lock()
            .unwrap()
            .active
            .insert(task.issue.clone(), CancellationToken::new());
        let result = self.advance_job(task, continuous).await;
        let mut signals = self.signals.lock().unwrap();
        signals.active.remove(&task.issue);
        signals.steering.remove(&task.issue);
        result
    }

    async fn advance_job(&self, task: &Dispatch, continuous: bool) -> Result<()> {
        if self.store.cooldown("control").await?.is_some() {
            return Ok(());
        }
        let mut next_wake = self.signals.lock().unwrap().pending.remove(&task.issue);
        let session_created = next_wake.as_ref().is_some_and(|wake| wake.session_created);
        let (mut job, repo) = match self.store.checkpoint(&task.issue).await? {
            Some(job) => {
                let Some(repo) = self
                    .cfg
                    .repositories
                    .iter()
                    .find(|r| r.key == job.repository)
                else {
                    return Ok(());
                };
                if job.cleaned {
                    if session_created {
                        self.report_session(&job).await?;
                    }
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
                    return Ok(());
                };
                if session_created {
                    self.report_thought(&issue.id, "Issue accepted and queued.", false)
                        .await;
                }
                if next_wake
                    .as_ref()
                    .is_none_or(|wake| wake.prompts.is_empty())
                {
                    next_wake = None;
                }
                let work = self.git.work(repo, &issue.id, &issue.identifier);
                let job = Job::new(issue, repo, work);
                self.store.save(&job).await?;
                info!(issue = %job.issue.identifier, repository = %repo.key, "Issue delivery started");
                (job, repo)
            }
        };
        let states = &self.states[&repo.linear_team_id];
        loop {
            let phase = job.phase;
            let wake = next_wake.take();
            if let Err(error) = self.step(&mut job, repo, states, wake.as_ref()).await {
                if matches!(
                    error.downcast_ref::<Fault>(),
                    Some(Fault::Retry(..) | Fault::RateLimited(_))
                ) && let Some(wake) = wake
                {
                    self.signals.lock().unwrap().restore(wake);
                }
                return match error.downcast::<Fault>() {
                    Ok(Fault::Changed | Fault::Cancelled) => Ok(()),
                    Ok(Fault::RateLimited(after)) => self.defer("control", after).await,
                    Ok(Fault::Block(reason)) if job.phase != Merged => {
                        self.block_job(&mut job, repo, states, reason).await
                    }
                    Ok(fault) => Err(fault.into()),
                    Err(error) => Err(error),
                };
            }
            self.store.save(&job).await?;
            if job.phase != phase {
                info!(issue = %job.issue.identifier, from = ?phase, to = ?job.phase, "Workflow progressed");
            }
            if !continuous
                || !matches!(job.phase, Developing | Reviewing | Publishing | AwaitingCI)
                || job.phase == phase
            {
                return Ok(());
            }
            next_wake = self.signals.lock().unwrap().pending.remove(&task.issue);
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
        self.park(job).await?;
        self.flush(job, repo).await
    }
}

async fn run_issue(task: Dispatch, engine: apalis::prelude::Data<Engine>) -> std::io::Result<()> {
    engine.advance(&task, true).await.map_err(|error| {
        warn!(issue_id = task.issue, error = %engine.clean(&error.to_string()), "Issue delivery failed");
        std::io::Error::other(error)
    })
}
