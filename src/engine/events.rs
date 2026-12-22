use super::*;
use crate::{agent::Steering, linear::SessionPrompt};

#[derive(Default)]
pub(super) struct Signals {
    pub pending: HashMap<String, Wake>,
    pub active: HashMap<String, CancellationToken>,
    pub steering: HashMap<String, mpsc::Sender<Steering>>,
    pub stopped: HashSet<String>,
}

// Coalesce changes while Apalis owns the issue's delivery. Comment bodies
// come from Linear at the turn boundary.
pub(super) struct Wake {
    pub task: Dispatch,
    order: (u32, bool, String, String),
    pub session_created: bool,
    pub comments: HashSet<(Option<String>, String, String)>,
    pub prompts: Vec<SessionPrompt>,
}

impl Signals {
    fn wake(&mut self, issue: &Issue, known: bool) -> &mut Wake {
        self.pending.entry(issue.id.clone()).or_insert_with(|| {
            info!(issue = %issue.identifier, issue_id = %issue.id, "Issue queued for delivery");
            Wake {
                task: Dispatch {
                    issue: issue.id.clone(),
                },
                order: order(issue, known),
                session_created: false,
                comments: HashSet::new(),
                prompts: Vec::new(),
            }
        })
    }

    fn interrupt(&self, issue: &str) {
        if let Some(turn) = self.active.get(issue) {
            turn.cancel();
        }
    }

    pub fn restore(&mut self, wake: Wake) {
        if let Some(pending) = self.pending.get_mut(&wake.task.issue) {
            pending.comments.extend(wake.comments);
            pending.prompts.splice(..0, wake.prompts);
            pending.session_created |= wake.session_created;
        } else {
            self.pending.insert(wake.task.issue.clone(), wake);
        }
    }
}

pub(super) const STOPPED: &str =
    "Stopped. Move the delegated issue to the configured queue state to start again.";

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
                let removed = removed || issue.archived_at.is_some();
                let repo = self.cfg.repositories.iter().find(|r| {
                    !removed
                        && issue.delegate_id.as_deref() == Some(self.tracker.actor_id())
                        && issue.team_id == r.linear_team_id
                        && (r.linear_project_id.is_empty()
                            || issue.project_id.as_ref() == Some(&r.linear_project_id))
                });
                let active =
                    repo.filter(|r| self.states[&r.linear_team_id].actionable(&issue.state_id));
                let queued = {
                    let mut signals = self.signals.lock().unwrap();
                    if active.is_none_or(|r| job.as_ref().is_some_and(|j| j.repository != r.key)) {
                        signals.interrupt(&issue.id);
                    }
                    if human_routing_change
                        && active
                            .is_some_and(|r| self.states[&r.linear_team_id].todo == issue.state_id)
                    {
                        signals.stopped.remove(&issue.id);
                    }
                    if let Some(job) = job {
                        if !job.cleaned {
                            signals.wake(&job.issue, true);
                        }
                        false
                    } else if (active.is_some() && !signals.stopped.contains(&issue.id)
                        || signals.active.contains_key(&issue.id))
                        && !signals.pending.contains_key(&issue.id)
                    {
                        signals.wake(
                            &Issue {
                                id: issue.id.clone(),
                                identifier: issue.identifier,
                                priority: issue.priority as u32,
                                created: issue.created_at,
                                ..Default::default()
                            },
                            false,
                        );
                        active.is_some() && !signals.active.contains_key(&issue.id)
                    } else {
                        false
                    }
                };
                if queued {
                    self.report_thought(&issue.id, "Issue accepted and queued.", false)
                        .await;
                }
                if removed || state_changed {
                    self.wake_dependents(&issue.id).await?;
                }
            }
            IssueNotification::SessionCreated { issue_id } => {
                let job = self.store.checkpoint(&issue_id).await?;
                let fallback = Issue {
                    id: issue_id,
                    ..Default::default()
                };
                let issue = job.as_ref().map_or(&fallback, |j| &j.issue);
                self.signals
                    .lock()
                    .unwrap()
                    .wake(issue, job.is_some())
                    .session_created = true;
            }
            IssueNotification::SessionPrompted { issue_id, prompt } => {
                info!(%issue_id, session_id = %prompt.session_id, message_id = %prompt.id, author_id = %prompt.author_id, origin = "sidebar", "Human input received");
                let result: Result<Option<&str>> = async {
                let job = self.store.checkpoint(&issue_id).await?;
                let issue = self.tracker.issue(&issue_id).await?;
                let valid = issue.as_ref().filter(|issue| {
                    issue.assignee.as_deref() == Some(&prompt.author_id)
                        && self.cfg.repositories.iter().any(|r| {
                            self.scoped(issue, r)
                                && self.states[&r.linear_team_id].actionable(&issue.state)
                                && job.as_ref().is_none_or(|job| job.repository == r.key)
                        })
                });
                let Some(issue) = valid.filter(|_| {
                    !self.signals.lock().unwrap().stopped.contains(&issue_id)
                        && job.as_ref().is_none_or(|job| !job.cleaned && job.phase != Merged)
                }) else {
                    return Ok(Some("I can take input from the assignee of an active issue delegated to Looma. Requeue a stopped issue to continue."));
                };
                if !self.tracker.recover_session(&issue_id, &prompt.session_id).await? {
                    return Ok(Some("This session is no longer current. Use the latest Looma session on the issue."));
                }
                let turn = {
                    let mut signals = self.signals.lock().unwrap();
                    let wake = signals.wake(issue, job.is_some());
                    if wake.prompts.iter().any(|p| p.id == prompt.id)
                        || job.as_ref().is_some_and(|job| job.prompts.iter().any(|p| p.id == prompt.id))
                    {
                        return Ok(None);
                    }
                    wake.prompts.push(prompt.clone());
                    signals.steering.get(&issue_id).cloned()
                };
                info!(issue = %issue.identifier, session_id = %prompt.session_id, message_id = %prompt.id, origin = "sidebar", "Human input queued");
                self.report_thought(&issue_id, "Input received and queued.", true).await;
                if issue.blockers.iter().all(|b| b.completed) && let Some(turn) = turn {
                    let _ = turn.try_send(Steering { id: prompt.id.clone(), input: self.clean(&prompt.body) });
                }
                Ok(None)
                }.await;
                let body = match &result {
                    Ok(None) => return Ok(()),
                    Ok(Some(message)) => message,
                    Err(_) => "I couldn't check or queue this request. Please try again.",
                };
                info!(%issue_id, session_id = %prompt.session_id, message_id = %prompt.id, origin = "sidebar", "Human input could not be queued");
                self.tracker
                    .respond_to_prompt(&prompt.session_id, body)
                    .await;
                result?;
            }
            IssueNotification::CommentChanged {
                issue_id,
                author_id,
                parent_id,
                comment_id,
            } => {
                info!(%issue_id, message_id = %comment_id, %author_id, origin = "issue_comment", "Human input received");
                if let Some(job) = self.store.checkpoint(&issue_id).await?
                    && !job.cleaned
                    && job.phase != Merged
                {
                    let mut signals = self.signals.lock().unwrap();
                    if !signals.stopped.contains(&issue_id) {
                        signals.wake(&job.issue, true).comments.insert((
                            parent_id,
                            author_id,
                            comment_id.clone(),
                        ));
                        info!(%issue_id, message_id = %comment_id, origin = "issue_comment", "Human input queued");
                        return Ok(());
                    }
                }
                info!(%issue_id, message_id = %comment_id, origin = "issue_comment", "Human input rejected for inactive issue");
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
                        signals.wake(&job.issue, true);
                        false
                    } else {
                        true
                    }
                };
                info!(%issue_id, "Stop requested in Linear");
                if acknowledge {
                    self.tracker
                        .activity(
                            &issue_id,
                            ActivityContent::Response { body: STOPPED },
                            false,
                        )
                        .await;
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
            signals.wake(&job.issue, true);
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
