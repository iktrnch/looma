use super::*;

#[derive(Default)]
pub(super) struct Signals {
    pub pending: HashMap<String, Wake>,
    pub active: HashMap<String, CancellationToken>,
    pub stopped: HashSet<String>,
}

// Coalesce changes while Apalis owns the issue's delivery. Comment bodies
// come from Linear at the turn boundary, so only reply routing is kept here.
pub(super) struct Wake {
    pub task: Dispatch,
    order: (u32, bool, String, String),
    pub comments: HashSet<(Option<String>, String)>,
}

impl Signals {
    fn wake(&mut self, issue: &Issue, repo: &str, known: bool) -> &mut Wake {
        let wake = self
            .pending
            .entry(issue.id.clone())
            .or_insert_with(|| Wake {
                task: Dispatch {
                    issue: issue.id.clone(),
                    repository: repo.into(),
                },
                order: order(issue, known),
                comments: HashSet::new(),
            });
        if wake.task.repository != repo {
            wake.task.repository = repo.into();
        }
        wake
    }

    fn interrupt(&self, issue: &str) {
        if let Some(turn) = self.active.get(issue) {
            turn.cancel();
        }
    }

    pub fn restore(&mut self, wake: Wake) {
        if let Some(pending) = self.pending.get_mut(&wake.task.issue) {
            pending.comments.extend(wake.comments);
        } else {
            self.pending.insert(wake.task.issue.clone(), wake);
        }
    }
}

pub(super) const STOPPED: ActivityContent<'static> = ActivityContent::Response {
    body: "Stopped. Move the delegated issue to Todo to start again.",
};

impl Engine {
    pub fn event_sender(&self) -> mpsc::Sender<IssueNotification> {
        self.events.clone()
    }

    pub(super) async fn route(&self, event: IssueNotification) -> Result<()> {
        match event {
            IssueNotification::IssueChanged {
                issue,
                removed,
                state_changed,
                human_routing_change,
            } => {
                let job = self.store.checkpoint(&issue.id).await?;
                let repo = self.cfg.repositories.iter().find(|repo| {
                    issue.team_id == repo.linear_team_id
                        && (repo.linear_project_id.is_empty()
                            || issue.project_id.as_ref() == Some(&repo.linear_project_id))
                });
                let delegated =
                    !removed && issue.delegate_id.as_deref() == Some(self.tracker.actor_id());
                let todo_repo = repo
                    .filter(|r| delegated && issue.state_id == self.states[&r.linear_team_id].todo);
                {
                    let mut signals = self.signals.lock().unwrap();
                    if !delegated
                        || repo.is_none_or(|r| {
                            let states = &self.states[&r.linear_team_id];
                            ![&states.todo, &states.dev, &states.review].contains(&&issue.state_id)
                                || job.as_ref().is_some_and(|job| job.repository != r.key)
                        })
                    {
                        signals.interrupt(&issue.id);
                    }
                    if todo_repo.is_some() && human_routing_change {
                        signals.stopped.remove(&issue.id);
                    }
                    if let Some(ref job) = job {
                        if !job.cleaned {
                            signals.wake(&job.issue, &job.repository, true);
                        }
                    } else if let Some(repo) = todo_repo
                        && !signals.stopped.contains(&issue.id)
                    {
                        let candidate = Issue {
                            id: issue.id.clone(),
                            priority: issue.priority as u32,
                            created: issue.created_at,
                            ..Default::default()
                        };
                        signals.wake(&candidate, &repo.key, false);
                    }
                }
                if removed || state_changed {
                    self.wake_dependents(&issue.id).await?;
                }
            }
            IssueNotification::CommentChanged {
                issue_id,
                author_id,
                parent_id,
            } => {
                if let Some(job) = self.store.checkpoint(&issue_id).await?
                    && !job.cleaned
                    && job.phase != Merged
                {
                    let mut signals = self.signals.lock().unwrap();
                    if !signals.stopped.contains(&issue_id) {
                        signals
                            .wake(&job.issue, &job.repository, true)
                            .comments
                            .insert((parent_id, author_id));
                    }
                }
            }
            IssueNotification::StopRequested { issue_id } => {
                let job = self.store.checkpoint(&issue_id).await?;
                let acknowledge = {
                    let mut signals = self.signals.lock().unwrap();
                    if !signals.stopped.insert(issue_id.clone()) {
                        return Ok(());
                    }
                    signals.interrupt(&issue_id);
                    if let Some(job) =
                        job.filter(|j| !j.cleaned && !matches!(j.phase, Merged | Cancelled))
                    {
                        signals.wake(&job.issue, &job.repository, true);
                        false
                    } else {
                        true
                    }
                };
                if acknowledge {
                    let tracker = self.tracker.clone();
                    tokio::spawn(async move { tracker.activity(&issue_id, STOPPED).await });
                }
            }
        }
        Ok(())
    }

    pub(super) async fn wake_dependents(&self, issue: &str) -> Result<()> {
        let jobs = self.store.jobs().await?;
        let mut signals = self.signals.lock().unwrap();
        for job in jobs
            .iter()
            .filter(|j| !j.cleaned && j.issue.blockers.iter().any(|b| b.id == issue))
        {
            signals.wake(&job.issue, &job.repository, true);
        }
        Ok(())
    }

    pub(super) async fn dispatch_events(&self, mut events: mpsc::Receiver<IssueNotification>) {
        // A wake can arrive before Apalis releases the previous delivery key.
        let mut retry = tokio::time::interval(Duration::from_millis(250));
        let mut maintenance =
            tokio::time::interval(Duration::from_secs(self.cfg.service.poll_interval_seconds));
        loop {
            let maintenance = tokio::select! {
                _ = retry.tick() => false,
                _ = maintenance.tick() => true,
                Some(event) = events.recv() => {
                    if let Err(error) = self.route(event).await {
                        warn!(%error, "Could not route Linear webhook");
                    }
                    false
                }
            };
            if let Err(error) = self.schedule(maintenance).await {
                warn!(%error, "Could not schedule issue work");
            }
        }
    }

    async fn schedule(&self, maintenance: bool) -> Result<()> {
        let mut due: HashMap<_, _> = {
            let signals = self.signals.lock().unwrap();
            signals
                .pending
                .iter()
                .filter(|(id, _)| !signals.active.contains_key(*id))
                .map(|(id, wake)| (id.clone(), (wake.order.clone(), wake.task.clone())))
                .collect()
        };
        if maintenance {
            for job in self.store.jobs().await? {
                if !job.cleaned
                    && (job.pr.is_some()
                        || job.published_attempt
                        || matches!(
                            job.phase,
                            Claimed | Developing | Reviewing | Publishing | Merged
                        )
                        || job.pending.is_some()
                        || job.desired.is_some())
                {
                    due.entry(job.issue.id.clone()).or_insert_with(|| {
                        (
                            order(&job.issue, true),
                            Dispatch {
                                issue: job.issue.id,
                                repository: job.repository,
                            },
                        )
                    });
                }
            }
        }
        if due.is_empty() || self.store.cooldown("control").await?.is_some() {
            return Ok(());
        }
        let mut due: Vec<_> = due.into_values().collect();
        due.sort_by(|(rank, _), (other, _)| rank.cmp(other));
        let tasks: Vec<_> = due.into_iter().map(|(_, task)| task).collect();
        self.store
            .enqueue(&tasks, self.cfg.workflow.max_transient_retries as usize + 1)
            .await
    }
}
