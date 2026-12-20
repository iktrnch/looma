//! One process owns reservations. Each worker advances a single durable job
//! through at most one model invocation before returning it to the queue.
use crate::{
    config::*,
    domain::*,
    job::*,
    output::*,
    store::{Store, now},
    workspace::Git,
};
use Phase::*;
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use tokio::{
    task::JoinSet,
    time::{interval, sleep},
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, error, info, warn};
use uuid::Uuid;
mod execution;
#[cfg(test)]
mod tests;
mod workflow;

#[derive(Debug, thiserror::Error)]
#[error("{}", .0.iter().map(|(team, missing)| format!("team {team} has {missing}")).collect::<Vec<_>>().join("\n"))]
pub struct WorkflowSetupRequired(pub BTreeMap<String, MissingStatuses>);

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
    stop: CancellationToken,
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
        let mut missing = BTreeMap::new();
        runner
            .doctor(&cfg.codex)
            .await
            .context("checking Codex runtime")?;
        for r in &cfg.repositories {
            git.doctor(r).await.with_context(|| {
                format!(
                    "checking Git remote {} and base branch {}",
                    r.clone_url, r.base_branch
                )
            })?;
            forge.doctor(r).await.with_context(|| {
                format!(
                    "checking GitHub repository {} and base branch {}",
                    r.github_repo, r.base_branch
                )
            })?;
            if missing.contains_key(&r.linear_team_id) {
                continue;
            }
            let pairs = tracker.states(&r.linear_team_id).await.with_context(|| {
                format!(
                    "reading Linear workflow states for team {}",
                    r.linear_team_id
                )
            })?;
            match cfg.linear.resolve(&pairs) {
                Ok(resolved) => {
                    states.insert(r.key.clone(), resolved);
                }
                Err(error) => match error.downcast::<MissingStatuses>() {
                    Ok(statuses) => {
                        missing.insert(r.linear_team_id.clone(), statuses);
                    }
                    Err(error) => {
                        return Err(error.context(format!(
                            "mapping Linear workflow states for repository {} and team {}",
                            r.key, r.linear_team_id
                        )));
                    }
                },
            }
        }
        if !missing.is_empty() {
            return Err(WorkflowSetupRequired(missing).into());
        }
        let engine = Self {
            cfg: Arc::new(cfg),
            store,
            tracker,
            forge,
            runner,
            git,
            deployment,
            states: Arc::new(states),
            secrets: Arc::new(secrets),
            stop: CancellationToken::new(),
        };
        engine.disk()?;
        Ok(engine)
    }
    fn disk(&self) -> Result<()> {
        let root = &self.cfg.service.workspace_root;
        let stat = nix::sys::statvfs::statvfs(root)
            .with_context(|| format!("checking available disk space at {}", root.display()))?;
        let free_mb = stat.blocks_available().saturating_mul(stat.fragment_size()) / 1048576;
        ensure!(
            free_mb >= self.cfg.service.min_free_mb,
            "low disk space at {} ({} MiB available, {} MiB required)",
            root.display(),
            free_mb,
            self.cfg.service.min_free_mb
        );
        Ok(())
    }
    fn scoped(&self, i: &Issue, r: &Repo) -> bool {
        i.team == r.linear_team_id
            && (r.linear_project_id.is_empty() || i.project == r.linear_project_id)
            && self
                .tracker
                .actor_id()
                .is_some_and(|actor| i.delegate.as_deref() == Some(actor))
    }
    async fn eligible(&self, i: &Issue, r: &Repo) -> Result<bool> {
        if !self.scoped(i, r) {
            return Ok(false);
        }
        if i.blockers.is_empty() {
            return Ok(true);
        }
        let jobs = self.store.jobs().await?;
        for b in &i.blockers {
            if !b.completed {
                return Ok(false);
            }
            if let Some(j) = jobs.iter().find(|j| j.issue.id == b.id) {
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
    fn redact(&self, v: &mut serde_json::Value) {
        use serde_json::Value;
        match v {
            Value::String(s) => *s = self.clean(s),
            Value::Object(m) => m.values_mut().for_each(|x| self.redact(x)),
            Value::Array(a) => a.iter_mut().for_each(|x| self.redact(x)),
            _ => (),
        }
    }
    async fn defer(&self, source: &str, after: Option<u64>) -> Result<()> {
        let delay = after
            .unwrap_or(self.cfg.service.poll_interval_seconds)
            .max(1);
        let until = now().saturating_add(i64::try_from(delay).unwrap_or(i64::MAX));
        warn!(source, until, "rate limited");
        self.store.defer(source, until).await
    }
    async fn queue(&self) -> Result<Vec<Job>> {
        self.disk()?;
        if self.store.cooldown("control").await?.is_some() {
            return Ok(vec![]);
        }
        let busy = self.store.active().await?;
        let mut jobs = self.store.jobs().await?;
        let mut known: HashSet<_> = jobs.iter().map(|j| j.issue.id.clone()).collect();
        let mut q = vec![];
        for r in &self.cfg.repositories {
            let s = &self.states[&r.key];
            let issues = match self.tracker.issues(r, &s.todo).await {
                Ok(v) => v,
                Err(Fault::RateLimited(after)) => {
                    self.defer("control", after).await?;
                    return Ok(vec![]);
                }
                Err(e) => {
                    warn!(repo=r.key,error=%e,"discovery unavailable");
                    continue;
                }
            };
            for i in issues {
                if let Some(j) = jobs.iter_mut().find(|j| j.issue.id == i.id) {
                    j.issue.priority = i.priority;
                }
                if i.state == s.todo
                    && self.scoped(&i, r)
                    && known.insert(i.id.clone())
                    && i.blockers.iter().all(|b| b.completed)
                {
                    let w = self.git.work(r, &i.id, &i.identifier, 1);
                    q.push(Job::new(i, r, 1, w, self.cfg.digest.clone()))
                }
            }
        }
        jobs.retain(|j| self.states.contains_key(&j.repository));
        let n = jobs.len();
        jobs.extend(q);
        jobs.retain(|j| !(busy.contains(&j.issue.id) || j.phase == Merged && j.cleaned));
        jobs.sort_by_key(|j| order(&j.issue, j.stage != "reserve"));
        info!(existing = n, queue = jobs.len(), "poll");
        Ok(jobs)
    }
    pub async fn reconcile(&self) -> Result<()> {
        for mut j in self.store.jobs().await? {
            if !j.cleaned && !j.legacy {
                match self
                    .git
                    .reconcile_worker(&mut j.work, &self.deployment)
                    .await
                {
                    Ok(true) => self.store.save(&j).await?,
                    Ok(false) => (),
                    Err(error) => {
                        warn!(issue = j.issue.id, %error, "sandbox reconciliation deferred")
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn tick(&self) -> Result<()> {
        let mut tasks = JoinSet::new();
        let result = self.dispatch(&mut tasks).await;
        if result.is_err() {
            self.stop.cancel();
        }
        while let Some(done) = tasks.join_next().await {
            done??;
        }
        result
    }

    async fn dispatch(&self, tasks: &mut JoinSet<Result<()>>) -> Result<()> {
        if self.store.paused().await? {
            return Ok(());
        }
        let max = self.cfg.service.max_concurrent_issues;
        for j in self.queue().await? {
            if tasks.len() >= max
                && let Some(done) = tasks.join_next().await
            {
                done??;
            }
            if self.stop.is_cancelled() || self.store.paused().await? {
                break;
            }
            if self.store.cancelled(&j.issue.id).await? {
                if !matches!(j.phase, Merged | Cancelled) {
                    let mut cancelled = j;
                    if let Err(error) = self.git.stop(&cancelled.work).await {
                        warn!(issue = cancelled.issue.id, %error, "retrying sandbox stop after operator cancellation");
                    } else {
                        cancelled.phase = Cancelled;
                        cancelled.reason = Some("operator cancellation".into());
                        cancelled.attempt = None;
                        cancelled.clarification = None;
                        self.store.save(&cancelled).await?;
                    }
                }
                continue;
            }
            let id = j.issue.id.clone();
            if !self
                .store
                .reserve(&id, max, self.cfg.workflow.lease_seconds)
                .await?
            {
                continue;
            }
            let e = self.clone();
            let span = tracing::info_span!(
                "job",
                issue = id,
                repo = j.repository,
                generation = j.generation
            );
            tasks.spawn(
                async move {
                    e.worker(j).await?;
                    e.store.release(&id).await
                }
                .instrument(span),
            );
        }
        Ok(())
    }
    pub async fn run(&self, shutdown: CancellationToken) -> Result<()> {
        let mut timer = interval(Duration::from_secs(self.cfg.service.poll_interval_seconds));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut heartbeat = interval(Duration::from_secs(self.cfg.workflow.lease_seconds / 3));
        let mut tasks = JoinSet::new();
        let cycle = async {
            loop {
                tokio::select! {
                    _=timer.tick()=>self.dispatch(&mut tasks).await?,
                    Some(done)=tasks.join_next(), if !tasks.is_empty()=>done??,
                }
            }
        };
        let result: Result<()> = tokio::select! {
            _=shutdown.cancelled()=>Ok(()),
            result=cycle=>result,
            result=async{loop{heartbeat.tick().await;self.store.beat(self.cfg.workflow.lease_seconds).await?;}}=>result,
        };
        self.stop.cancel();
        while let Some(done) = tasks.join_next().await {
            done??;
        }
        result
    }
    async fn worker(&self, mut j: Job) -> Result<()> {
        let Some(r) = self.cfg.repositories.iter().find(|r| r.key == j.repository) else {
            return Ok(());
        };
        let s = &self.states[&r.key];
        if j.next > now() || self.store.cooldown("control").await?.is_some() {
            return Ok(());
        }
        let start = std::time::Instant::now();
        let result = self.step(&mut j, r, s).await;
        if let Err(err) = result {
            let fault = err.downcast::<Fault>()?;
            warn!(phase=?j.phase,stage=j.stage,kind=?std::mem::discriminant(&fault),"step interrupted");
            if let Fault::RateLimited(after) = fault {
                self.defer("control", after).await?;
            }
            match fault {
                Fault::Changed | Fault::Cancelled => return Ok(()),
                Fault::Resume => {
                    if j.clarification.is_some() {
                        j.phase = Blocked;
                        j.notice("**Clarification session expired**\n\nMove this issue to Todo to resume work from the retained checkout.".into());
                        j.desired = Some(s.blocked.clone());
                    }
                    j.attempt = None;
                    j.session = None;
                    j.reason = Some("resume unavailable, reconstructing".into());
                }
                Fault::Retry(_, after) | Fault::TurnRetry(_, after) | Fault::RateLimited(after)
                    if j.retries < self.cfg.workflow.max_transient_retries =>
                {
                    j.retries += 1;
                    let max = self.cfg.workflow.max_retry_backoff_seconds;
                    let backoff = (1u64 << j.retries.min(30)).min(max);
                    let jitter = Uuid::new_v4().as_u128() as u64 % (backoff / 4 + 1);
                    let delay = (backoff + jitter).min(max).max(after.unwrap_or(0));
                    j.next = now().saturating_add(i64::try_from(delay).unwrap_or(i64::MAX));
                    j.reason = Some(format!("{} · {fault}", j.stage));
                }
                _ => {
                    let reason = self.clean(&fault.to_string());
                    if j.phase == Merged || j.phase == Blocked && j.reason.is_some() {
                        error!(%reason,"external reconciliation needs operator intervention");
                        j.reason = Some(reason);
                        j.next = now() + self.cfg.workflow.max_retry_backoff_seconds as i64;
                    } else {
                        let already_ready = j.phase == ReadyForHuman;
                        j.phase = Blocked;
                        j.reason = Some(reason.clone());
                        if already_ready || j.pending.is_none() {
                            j.notice(format!("**Human input required**\n\n{reason}"));
                        }
                        j.desired = Some(s.blocked.clone());
                    }
                }
            }
        } else {
            j.retries = 0;
            j.next = 0;
            if !matches!(j.phase, Blocked | Cancelled | Merged) {
                j.reason = None
            }
        }
        info!(phase=?j.phase,stage=j.stage,round=j.round,elapsed_ms=start.elapsed().as_millis(),"checkpoint");
        self.store.save(&j).await
    }
}
