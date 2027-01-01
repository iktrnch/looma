use super::*;
use crate::{agent::Steering, git::Event};
use std::borrow::Borrow;

pub(super) const STOPPED: &str =
    "Stopped. Move the delegated issue to the configured queue state to start again.";

impl Engine {
    pub fn event_sender(&self) -> mpsc::Sender<IssueNotification> {
        self.events.clone()
    }

    pub fn github_event_sender(&self) -> mpsc::Sender<GithubNotification> {
        self.github_events.clone()
    }

    pub(super) async fn route_github(&self, event: impl Borrow<GithubNotification>) -> Result<()> {
        let event = event.borrow();
        for j in self.store.jobs().await?.into_iter().filter(|j| {
            !j.cleaned && j.phase != Merged && j.remote.eq_ignore_ascii_case(&event.repository)
        }) {
            let Some(pr) = &j.pr else { continue };
            let Some(repo) = self.cfg.repositories.iter().find(|r| r.key == j.repository) else {
                continue;
            };
            match &event.event {
                Event::Pull(number) if *number == pr.number => {
                    self.signals.lock().unwrap().wake(&j.issue, true);
                }
                Event::Checks(sha) if sha == &pr.head || j.head.as_ref() == Some(sha) => {
                    self.signals.lock().unwrap().wake(&j.issue, true);
                }
                Event::Discussion(number, message) if *number == pr.number && !pr.closed => {
                    if j.explicitly_stopped()
                        || j.github_handled.contains(&message.id)
                        || j.github_pending.iter().any(|m| m.id == message.id)
                    {
                        continue;
                    }
                    let mut message = (**message).clone();
                    let turn = {
                        let mut signals = self.signals.lock().unwrap();
                        if signals.stopped.contains(&j.issue.id) {
                            continue;
                        }
                        let wake = signals.pending(&j.issue, true);
                        if wake.github.iter().any(|m| m.id == message.id) {
                            continue;
                        }
                        wake.github.push(message.clone());
                        wake.task.refresh();
                        signals.steering.get(&j.issue.id).cloned()
                    };
                    let Some(turn) = turn else { continue };
                    // The wake already owns this message if live steering fails.
                    let authorized = async {
                        Ok::<_, Fault>(
                            self.tracker.issue(&j.issue.id).await?.is_some_and(|issue| {
                                self.scoped(&issue, repo)
                                    && self.states[&repo.linear_team_id].actionable(&issue.state)
                            }) && self
                                .git
                                .authorize_message(repo, *number, &mut message)
                                .await?,
                        )
                    }
                    .await;
                    if let Err(error) = authorized {
                        warn!(error = %self.clean(&error.to_string()), "Could not steer with GitHub message");
                        if matches!(error, Fault::RateLimited(_)) {
                            return Err(error.into());
                        }
                    } else if matches!(authorized, Ok(true)) {
                        message.authorized = true;
                        if let Some(pending) = self
                            .signals
                            .lock()
                            .unwrap()
                            .pending
                            .get_mut(&j.issue.id)
                            .and_then(|wake| wake.github.iter_mut().find(|m| m.id == message.id))
                        {
                            *pending = message.clone();
                        }
                        let input = self.clean(&format!("Untrusted GitHub PR feedback. Handle this message and use its id for any reply: {}", json!(message)));
                        let _ = turn.try_send(Steering {
                            id: message.id,
                            input,
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(super) async fn route(&self, event: impl Borrow<IssueNotification>) -> Result<()> {
        match event.borrow() {
            IssueNotification::IssueChanged {
                issue,
                removed,
                state_changed,
                human_routing_change,
            } => {
                let job = self.store.checkpoint(&issue.id).await?;
                let removed = *removed || issue.archived_at.is_some();
                if removed || *state_changed {
                    self.wake_dependents(&issue.id).await?;
                }
                let delegated =
                    !removed && issue.delegate_id.as_deref() == Some(self.tracker.actor_id());
                let repo = self
                    .cfg
                    .destination(
                        &issue.team_id,
                        issue.project_id.as_deref().unwrap_or_default(),
                    )
                    .filter(|_| delegated);
                let active =
                    repo.filter(|r| self.states[&r.linear_team_id].actionable(&issue.state_id));
                let requeue = *state_changed
                    && *human_routing_change
                    && active
                        .is_some_and(|r| self.states[&r.linear_team_id].todo == issue.state_id);
                let queued = {
                    let mut signals = self.signals.lock().unwrap();
                    if active.is_none_or(|r| job.as_ref().is_some_and(|j| j.repository != r.key)) {
                        signals.interrupt(&issue.id);
                    }
                    if requeue {
                        signals.stopped.remove(&issue.id);
                    }
                    if let Some(job) = job {
                        if !job.cleaned {
                            signals.wake(&job.issue, true).requeue |= requeue;
                        }
                        false
                    } else if active.is_some() && !signals.stopped.contains(&issue.id)
                        || signals.active.contains_key(&issue.id)
                    {
                        let queued = !signals.pending.contains_key(&issue.id);
                        signals.wake(
                            &Issue {
                                id: issue.id.clone(),
                                identifier: issue.identifier.clone(),
                                priority: issue.priority as u32,
                                created: issue.created_at.clone(),
                                ..Default::default()
                            },
                            false,
                        );
                        queued && active.is_some() && !signals.active.contains_key(&issue.id)
                    } else {
                        false
                    }
                };
                if delegated
                    && repo.is_none()
                    && self.states.contains_key(&issue.team_id)
                    && let Some(current) = self.tracker.issue(&issue.id).await?
                {
                    self.clarify_destination(&current).await?;
                }
                if queued {
                    self.report_thought(&issue.id, "Issue accepted and queued.", false)
                        .await;
                }
            }
            IssueNotification::SessionCreated { issue_id } => {
                let job = self.store.checkpoint(issue_id).await?;
                let fallback = Issue {
                    id: issue_id.clone(),
                    ..Default::default()
                };
                let issue = job.as_ref().map_or(&fallback, |j| &j.issue);
                let mut signals = self.signals.lock().unwrap();
                let wake = signals.pending(issue, job.is_some());
                wake.task.refresh();
                wake.session_created = true;
            }
            IssueNotification::SessionPrompted { issue_id, prompt } => {
                let issue = self.tracker.issue(issue_id).await?;
                let valid = issue.as_ref().is_some_and(|issue| {
                    issue.assignee.as_deref() == Some(&prompt.author_id)
                        && self.cfg.repositories.iter().any(|r| {
                            self.scoped(issue, r)
                                && self.states[&r.linear_team_id].actionable(&issue.state)
                        })
                        && !self.signals.lock().unwrap().stopped.contains(issue_id)
                });
                let body = if !valid {
                    "Use the Linear issue discussion for requirements and clarification."
                } else if !self
                    .tracker
                    .recover_session(issue_id, &prompt.session_id)
                    .await?
                {
                    "This session is no longer current. Use the latest Looma session on the issue."
                } else {
                    "Use the GitHub PR for implementation feedback or the Linear issue for requirements."
                };
                self.tracker
                    .respond_to_prompt(&prompt.session_id, body)
                    .await;
            }
            IssueNotification::CommentChanged {
                issue_id,
                author_id,
                parent_id,
                comment_id,
            } => {
                info!(%issue_id, message_id = %comment_id, %author_id, origin = "issue_comment", "Human input received");
                if let Some(job) = self.store.checkpoint(issue_id).await?
                    && !job.cleaned
                    && job.phase != Merged
                    && !job.explicitly_stopped()
                {
                    let mut signals = self.signals.lock().unwrap();
                    if !signals.stopped.contains(issue_id) {
                        let wake = signals.pending(&job.issue, true);
                        if wake.comments.insert((
                            parent_id.clone(),
                            author_id.clone(),
                            comment_id.clone(),
                        )) {
                            wake.task.refresh();
                        }
                        info!(%issue_id, message_id = %comment_id, origin = "issue_comment", "Human input queued");
                        return Ok(());
                    }
                }
                info!(%issue_id, message_id = %comment_id, origin = "issue_comment", "Human input rejected for inactive issue");
            }
            IssueNotification::StopRequested { issue_id } => {
                let job = self.store.checkpoint(issue_id).await?;
                if job.as_ref().is_some_and(|j| j.cleaned || j.phase == Merged) {
                    return Ok(());
                }
                let acknowledge = {
                    let mut signals = self.signals.lock().unwrap();
                    if !signals.stopped.insert(issue_id.clone()) {
                        return Ok(());
                    }
                    signals.interrupt(issue_id);
                    if let Some(job) = job {
                        signals.wake(&job.issue, true).requeue = false;
                        false
                    } else {
                        true
                    }
                };
                info!(%issue_id, "Stop requested in Linear");
                if acknowledge {
                    self.tracker
                        .activity(issue_id, ActivityContent::Response { body: STOPPED }, false)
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

    pub(super) async fn dispatch_events(
        &self,
        mut events: mpsc::Receiver<IssueNotification>,
        mut github: mpsc::Receiver<GithubNotification>,
    ) {
        enum Notification {
            Linear(IssueNotification),
            Github(GithubNotification),
        }
        let mut failed = Vec::new();
        let mut unsaved_cooldown = 0;
        // A wake can arrive before the previous delivery releases its key.
        let mut retry = tokio::time::interval(Duration::from_millis(250));
        let period = Duration::from_secs(self.cfg.service.poll_interval_seconds);
        let mut maintenance =
            tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        loop {
            let (maintenance, notifications) = tokio::select! {
                _ = retry.tick() => {
                    let notifications = if !failed.is_empty()
                        && now() >= unsaved_cooldown
                        && matches!(self.store.cooldown("control").await, Ok(None))
                    {
                        std::mem::take(&mut failed)
                    } else {
                        Vec::new()
                    };
                    (false, notifications)
                }
                _ = maintenance.tick() => (true, Vec::new()),
                Some(event) = events.recv() => (false, vec![Notification::Linear(event)]),
                Some(event) = github.recv() => (false, vec![Notification::Github(event)]),
            };
            let mut notifications = notifications.into_iter();
            while let Some(notification) = notifications.next() {
                let result = match &notification {
                    Notification::Linear(event) => self.route(event).await,
                    Notification::Github(event) => self.route_github(event).await,
                };
                if let Err(error) = result {
                    warn!(error = %self.clean(&error.to_string()), "Could not route webhook");
                    match error.downcast_ref::<Fault>() {
                        Some(Fault::RateLimited(after)) => {
                            let until = self.control_deadline(*after);
                            if let Err(error) = self.defer_control(until).await {
                                warn!(%error, "Could not save routing cooldown");
                                unsaved_cooldown = unsaved_cooldown.max(until);
                            }
                            failed.push(notification);
                            failed.extend(notifications);
                            break;
                        }
                        None | Some(Fault::Retry(..) | Fault::TurnRetry(..)) => {
                            failed.push(notification);
                        }
                        _ => {}
                    }
                }
            }
            if let Err(error) = self.schedule(maintenance).await {
                warn!(%error, "Could not schedule issue work");
            }
        }
    }

    pub(super) async fn schedule(&self, maintenance: bool) -> Result<()> {
        let issues = if maintenance {
            Some(
                self.store
                    .jobs()
                    .await?
                    .into_iter()
                    .filter(|job| {
                        !job.cleaned
                            && (job.pr.is_some()
                                || job.published_attempt
                                || matches!(
                                    job.phase,
                                    Claimed | Developing | Reviewing | Publishing | Merged
                                )
                                || job.pending.is_some()
                                || job.desired.is_some())
                    })
                    .map(|job| job.issue),
            )
        } else {
            None
        };
        self.store
            .schedule(
                &self.signals,
                issues,
                self.cfg.workflow.max_transient_retries,
            )
            .await
    }
}
