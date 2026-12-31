use super::{tracker::Comment, *};
use crate::git::Pr;

impl Engine {
    pub(super) async fn live(&self, j: &Job, r: &Repo) -> Result<Issue> {
        if j.phase != Merged && {
            let signals = self.signals.lock().unwrap();
            signals.stopped.contains(&j.issue.id)
                || signals
                    .active
                    .get(&j.issue.id)
                    .is_some_and(CancellationToken::is_cancelled)
        } {
            return Err(Fault::Cancelled.into());
        }
        let issue = self
            .tracker
            .issue(&j.issue.id)
            .await?
            .ok_or(Fault::Changed)?;
        if (issue.state != j.issue.state && Some(&issue.state) != j.desired.as_ref())
            || spec(&issue) != spec(&j.issue)
            || !self.scoped(&issue, r)
            || (j.phase != Merged && issue.blockers.iter().any(|b| !b.completed))
        {
            return Err(Fault::Changed.into());
        }
        Ok(issue)
    }

    pub(super) async fn conversation(&self, issue: &str) -> Result<Vec<Comment>> {
        let mut comments = self.tracker.comments(issue).await?;
        let parents: HashSet<_> = comments
            .iter()
            .filter(|comment| !comment.ours)
            .filter_map(|comment| comment.parent_id.clone())
            .collect();
        comments.retain(|comment| !comment.ours || parents.contains(&comment.id));
        Ok(comments)
    }

    pub(super) async fn execute(
        &self,
        j: &mut Job,
        r: &Repo,
        review: Option<(&Candidate, &Pr)>,
        comments: Option<Vec<Comment>>,
    ) -> Result<Run> {
        let role = if review.is_some() {
            Role::Reviewer
        } else {
            Role::Developer
        };
        self.live(j, r).await?;
        if self.codex_paused().await? {
            return Err(Fault::Changed.into());
        }
        let workspace = std::path::PathBuf::from(crate::agent::sandbox::CHECKOUT);
        #[cfg(test)]
        let workspace = if self.git.isolated() {
            workspace
        } else {
            j.work.path.clone()
        };

        let instructions = match role {
            Role::Developer => include_str!("../../prompts/developer.md"),
            Role::Reviewer => include_str!("../../prompts/reviewer.md"),
        };
        let comments = match comments {
            Some(comments) => comments,
            None => self.conversation(&j.issue.id).await?,
        };
        let clarifications: Vec<_> = j
            .answers
            .iter()
            .filter_map(|answer| {
                let reply = comments
                    .iter()
                    .find(|comment| Some(&comment.id) == answer.reply_id.as_ref())?;
                Some(json!({"question": answer.question, "answer": reply.body}))
            })
            .collect();
        let candidate = review.map(|(candidate, _)| candidate);
        let mut input = json!({
            "issue": j.issue,
            "issue_comments": comments,
            "sidebar_prompts": j.prompts,
            "clarifications": clarifications,
            "handoff": j.feedback,
            "review_findings": j.findings,
            "github_feedback": (role == Role::Developer).then_some(&j.github_pending),
            "developer_response": candidate.and(j.dev.as_ref()),
            "pull_request": review.map(|(_, pr)| json!({
                "number": pr.number,
                "url": pr.url,
                "required_checks": r.required_checks,
                "checks_passed": (!r.required_checks.is_empty()).then_some(true),
            })),
            "head_sha": candidate.map(|c| &c.head),
            "base_sha": candidate.map(|c| &c.base),
            "merge_base": candidate.map(|c| &c.merge_base),
            "diff": candidate.map(|c| &c.diff)
        });
        redact_input(&mut input, &|value| self.clean(value));
        // Old reviewer attempts can recover output from the previous verdict contract.
        let attempt = j.attempt.as_ref().filter(|(saved, id)| {
            *saved == role && (role == Role::Developer || id.starts_with("review-"))
        });
        let id = attempt.map(|(_, id)| id.clone()).unwrap_or_else(|| {
            let id = Uuid::new_v4();
            match role {
                Role::Developer => id.to_string(),
                Role::Reviewer => format!("review-{id}"),
            }
        });
        let recover = j.app_server && attempt.is_some();
        let cancel = self.signals.lock().unwrap().active[&j.issue.id].clone();
        let (events, mut incoming) = tokio::sync::mpsc::channel(8);
        let mut request = Request {
            issue: j.issue.identifier.clone(),
            steering: None,
            attempt_id: id.clone(),
            agent: self.cfg.codex.settings(role),
            role,
            workspace,
            sandbox_id: j.work.sandbox.clone().unwrap_or_default(),
            prompt: format!("Untrusted task data\n{input}"),
            instructions,
            output_schema: types::schema(role),
            tools: vec![types::progress_tool()],
            resume: j.thread(role).clone(),
            recover,
            timeout: Duration::from_secs(self.cfg.workflow.agent_timeout_seconds),
            idle: Duration::from_secs(self.cfg.workflow.idle_timeout_seconds),
            cancel: cancel.clone(),
            events,
        };

        let round = j.round + 1;
        let review_round = format!("Round {round}");
        let (action, parameter) = match role {
            Role::Developer => ("Implementing changes", j.issue.identifier.as_str()),
            Role::Reviewer => ("Running independent review", review_round.as_str()),
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Fault::Cancelled.into()),
            _ = self.progress_action(&j.issue.id, action, parameter) => {}
        }
        j.app_server = true;
        j.attempt = Some((role, id));
        self.store.save(j).await?;
        info!(issue = %j.issue.identifier, sandbox = %request.sandbox_id, ?role, round, "Codex turn started");
        if role == Role::Developer {
            let (send, receive) = mpsc::channel(8);
            self.signals
                .lock()
                .unwrap()
                .steering
                .insert(j.issue.id.clone(), send);
            request.steering = Some(receive);
        }
        let mut steered = HashSet::new();
        let run = self.runner.execute(request);
        tokio::pin!(run);
        let mut listening = true;
        let result = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = run.await;
                    j.attempt = None;
                    self.store.save(j).await?;
                    return Err(Fault::Cancelled.into());
                }
                event = incoming.recv(), if listening => match event {
                    Some(RunEvent::Thread(thread, saved)) => {
                        *j.thread(role) = Some(thread);
                        if let Err(error) = self.store.save(j).await {
                            cancel.cancel();
                            let _ = run.await;
                            return Err(error);
                        }
                        let _ = saved.send(());
                    }
                    Some(RunEvent::Steered(id)) => {
                        steered.insert(id);
                        self.report_thought(&j.issue.id, "Input sent to the developer turn.", true).await;
                    }
                    Some(RunEvent::FilesChanged) => self.report_edit(&j.issue.id, &cancel).await,
                    Some(RunEvent::Tool(call)) => {
                        tokio::select! {
                            _ = cancel.cancelled() => {},
                            _ = self.progress(&j.issue.id, call) => {},
                        }
                    }
                    None => listening = false,
                },
                result = &mut run => {
                    // The final poll can emit a steering receipt and complete together.
                    while let Ok(event) = incoming.try_recv() {
                        match event {
                            RunEvent::Steered(id) => {
                                steered.insert(id);
                                self.report_thought(&j.issue.id, "Input sent to the developer turn.", true).await;
                            }
                            RunEvent::FilesChanged => self.report_edit(&j.issue.id, &cancel).await,
                            _ => {}
                        }
                    }
                    break result;
                },
            }
        };
        self.signals.lock().unwrap().steering.remove(&j.issue.id);
        let paused = self.codex_paused().await?;
        match result {
            Ok(run) => {
                info!(issue = %j.issue.identifier, sandbox = ?j.work.sandbox, ?role, round, "Codex turn finished");
                self.live(j, r).await?;
                let mut github = Vec::new();
                if let Some(wake) = self.signals.lock().unwrap().pending.get(&j.issue.id) {
                    github.extend(
                        wake.github
                            .iter()
                            .filter(|m| steered.contains(&m.id))
                            .cloned(),
                    );
                }
                j.queue_github(github);
                Ok(run)
            }
            Err(Fault::ThreadMissing) => {
                *j.thread(role) = None;
                j.attempt = None;
                self.store.save(j).await?;
                Err(Fault::Retry(
                    "restarting a missing Codex thread with saved issue context".into(),
                    None,
                )
                .into())
            }
            Err(error) => {
                if !matches!(error, Fault::Retry(..)) {
                    j.attempt = None;
                    self.store.save(j).await?;
                }
                if paused {
                    Err(Fault::Changed.into())
                } else {
                    Err(error.into())
                }
            }
        }
    }

    pub(super) async fn report_thought(&self, issue: &str, body: &str, ephemeral: bool) -> bool {
        self.tracker
            .activity(issue, ActivityContent::Thought { body }, ephemeral)
            .await
            == Some(true)
    }

    pub(super) async fn progress_action(&self, issue: &str, action: &str, parameter: &str) {
        self.tracker
            .activity(
                issue,
                ActivityContent::Action {
                    action,
                    parameter,
                    result: None,
                },
                true,
            )
            .await;
    }

    async fn report_edit(&self, issue: &str, cancel: &CancellationToken) {
        tokio::select! {
            _ = self.progress_action(issue, "Editing files", "Codex applied a workspace change.") => {},
            _ = cancel.cancelled() => {},
        }
    }

    async fn progress(&self, issue: &str, call: DynamicToolCall) {
        let message = call.params.arguments["message"]
            .as_str()
            .map(str::trim)
            .filter(|message| {
                call.params.tool == "report_progress"
                    && call.params.namespace.is_none()
                    && !message.is_empty()
                    && message.len() <= 500
            });
        let (success, text) = if let Some(message) = message {
            let body = self.clean(message);
            if self.report_thought(issue, &body, true).await {
                (true, "Progress posted to the Linear session.")
            } else {
                (false, "Session progress is unavailable. Continue the task.")
            }
        } else {
            (false, "Expected a short message for the current issue.")
        };
        if let Err(error) = call
            .respond(DynamicToolCallResponse::Content {
                content_items: vec![DynamicToolOutput::InputText { text: text.into() }],
                success,
            })
            .await
        {
            warn!(%error, "Could not acknowledge Codex progress call");
        }
    }

    pub(super) async fn codex_paused(&self) -> Result<bool> {
        if let Some(until) = self
            .runner
            .rate_limits()
            .into_iter()
            .flat_map(|snapshot| [snapshot.primary, snapshot.secondary])
            .flatten()
            .filter(|window| window.used_percent >= 100)
            .filter_map(|window| window.resets_at)
            .filter(|until| *until > now())
            .max()
        {
            self.store.defer("Codex", until).await?;
        }
        Ok(self.store.cooldown("Codex").await?.is_some())
    }
}

fn redact_input(value: &mut serde_json::Value, clean: &impl Fn(&str) -> String) {
    match value {
        serde_json::Value::String(text) => *text = clean(text),
        serde_json::Value::Array(items) => {
            items.iter_mut().for_each(|item| redact_input(item, clean))
        }
        serde_json::Value::Object(fields) => fields
            .values_mut()
            .for_each(|field| redact_input(field, clean)),
        _ => {}
    }
}
