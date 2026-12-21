use crate::{
    agent::{Request, Role, Run, Runner},
    config::{Config, Repo, States},
    git::{
        Candidate, Git,
        github::{Checks, Forge, Pr},
    },
    linear::{Issue, Tracker},
};
use anyhow::{Context, Result};
use apalis::prelude::{BackendExt, WorkerBuilder, WorkerBuilderExt};
use job::{Clarification, Job, Phase::*, spec};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use store::{Dispatch, Store, now};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use types::{Fault, Status, Verdict};
use uuid::Uuid;

mod execution;
pub mod guard;
mod job;
pub mod store;
#[cfg(test)]
mod tests;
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
    async fn discover(&self) -> Result<Vec<Dispatch>> {
        if self.store.cooldown("control").await?.is_some() {
            return Ok(vec![]);
        }
        let jobs = self.store.jobs().await?;
        let mut known: HashSet<_> = jobs.iter().map(|j| j.issue.id.clone()).collect();
        let mut pending = Vec::new();
        for r in &self.cfg.repositories {
            let states = &self.states[&r.linear_team_id];
            pending.extend(
                jobs.iter()
                    .filter(|j| j.repository == r.key && !j.cleaned)
                    .map(|j| (&r.key, j.issue.clone(), true)),
            );
            match self.tracker.issues(r, &states.todo).await {
                Ok(issues) => {
                    for issue in issues {
                        if issue.state == states.todo
                            && self.scoped(&issue, r)
                            && issue.blockers.iter().all(|b| b.completed)
                            && known.insert(issue.id.clone())
                        {
                            pending.push((&r.key, issue, false));
                        }
                    }
                }
                Err(Fault::RateLimited(after)) => {
                    self.defer("control", after).await?;
                    break;
                }
                Err(error) => warn!(repo = r.key, %error, "Linear discovery deferred"),
            }
        }
        pending.sort_by_key(|(_, issue, resume)| order(issue, *resume));
        Ok(pending
            .into_iter()
            .map(|(repository, issue, _)| Dispatch {
                issue: issue.id,
                repository: repository.clone(),
            })
            .collect())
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
        let discovery = async {
            loop {
                let result = async {
                    let tasks = self.discover().await?;
                    self.store
                        .enqueue(&tasks, self.cfg.workflow.max_transient_retries as usize + 1)
                        .await
                }
                .await;
                if let Err(error) = result {
                    warn!(%error, "issue discovery deferred");
                }
                sleep(Duration::from_secs(self.cfg.service.poll_interval_seconds)).await;
            }
        };
        // Dropping the worker leaves active guest turns available for the
        // next controller to reattach using their saved process tags.
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Ok(()),
            _ = discovery => Ok(()),
            result = worker => Ok(result?),
        }
    }

    #[cfg(test)]
    async fn tick(&self) -> Result<()> {
        for task in self.discover().await? {
            if let Err(error) = self.advance(&task, false).await
                && !matches!(
                    error.downcast_ref::<Fault>(),
                    Some(Fault::Retry(..) | Fault::TurnRetry(..))
                )
            {
                return Err(error);
            }
        }
        Ok(())
    }

    async fn advance(&self, task: &Dispatch, continuous: bool) -> Result<()> {
        let Some(repo) = self
            .cfg
            .repositories
            .iter()
            .find(|r| r.key == task.repository)
        else {
            return Ok(());
        };
        if self.store.cooldown("control").await?.is_some() {
            return Ok(());
        }
        let states = &self.states[&repo.linear_team_id];
        let mut job = match self.store.checkpoint(&task.issue).await? {
            Some(job) if !job.cleaned && job.repository == repo.key => job,
            Some(_) => return Ok(()),
            None => {
                let Some(issue) = self.tracker.issue(&task.issue).await? else {
                    return Ok(());
                };
                if issue.state != states.todo || !self.eligible(&issue, repo).await? {
                    return Ok(());
                }
                let work = self.git.work(repo, &issue.id, &issue.identifier);
                let job = Job::new(issue, repo, work);
                self.store.save(&job).await?;
                info!(issue = %job.issue.identifier, repository = %repo.key, "Issue picked up");
                job
            }
        };
        loop {
            let phase = job.phase;
            if let Err(error) = self.step(&mut job, repo, states).await {
                return match error.downcast::<Fault>() {
                    Ok(Fault::Changed | Fault::Cancelled) => Ok(()),
                    Ok(Fault::RateLimited(after)) => self.defer("control", after).await,
                    Ok(Fault::Resume) => {
                        job.session = None;
                        job.attempt = None;
                        self.block_job(&mut job, repo, states, "Codex session unavailable".into())
                            .await
                    }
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
                || job.phase == phase
                || !matches!(job.phase, Developing | Reviewing | Publishing)
            {
                return Ok(());
            }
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
        warn!(issue = job.issue.id, %reason, "issue blocked");
        job.phase = Blocked;
        job.reason = Some(reason.clone());
        job.notice(format!("**Human input required**\n\n{reason}"));
        job.desired = Some(states.blocked.clone());
        self.flush(job, repo).await
    }
}

async fn run_issue(task: Dispatch, engine: apalis::prelude::Data<Engine>) -> std::io::Result<()> {
    engine.advance(&task, true).await.map_err(|error| {
        warn!(issue = task.issue, %error, "issue delivery failed");
        std::io::Error::other(error)
    })
}
