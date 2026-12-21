use super::*;

impl Engine {
    pub(super) async fn live(&self, j: &Job, r: &Repo) -> Result<Issue> {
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

    pub(super) async fn execute(
        &self,
        j: &mut Job,
        r: &Repo,
        candidate: Option<&Candidate>,
    ) -> Result<Run> {
        let role = if candidate.is_some() {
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
        let comments: Vec<_> = self
            .tracker
            .comments(&j.issue.id)
            .await?
            .into_iter()
            .filter(|comment| !comment.ours)
            .collect();
        let mut input = json!({
            "issue": j.issue,
            "issue_comments": comments,
            "clarifications": j.answers,
            "handoff": j.feedback,
            "pr_feedback": j.pr_feedback,
            "review_findings": j.findings,
            "developer_response": candidate.and(j.dev.as_ref()),
            "head_sha": candidate.map(|c| &c.head),
            "base_sha": candidate.map(|c| &c.base),
            "merge_base": candidate.map(|c| &c.merge_base),
            "diff": candidate.map(|c| &c.diff)
        });
        redact_input(&mut input, &|value| self.clean(value));
        let attempt = j.attempt.as_ref().filter(|(saved, _)| *saved == role);
        let id = attempt
            .map(|(_, id)| id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let recover = j.app_server && attempt.is_some();
        let cancel = CancellationToken::new();
        let (events, mut incoming) = tokio::sync::mpsc::channel(8);
        let request = Request {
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

        j.app_server = true;
        j.attempt = Some((role, id.clone()));
        self.store.save(j).await?;
        tracing::info!(issue = %j.issue.identifier, ?role, round = j.round + 1, "Codex turn started");
        let run = self.runner.execute(request);
        tokio::pin!(run);
        let snapshot = j.clone();
        let tracker = async {
            loop {
                sleep(Duration::from_secs(self.cfg.service.poll_interval_seconds)).await;
                if let Err(e) = self.live(&snapshot, r).await
                    && !matches!(
                        e.downcast_ref::<Fault>(),
                        Some(Fault::Retry(..) | Fault::RateLimited(_))
                    )
                {
                    return e;
                }
            }
        };
        tokio::pin!(tracker);
        let mut listening = true;
        let result = loop {
            tokio::select! {
                result = &mut run => break result,
                reason = &mut tracker => {
                    cancel.cancel();
                    let _ = run.await;
                    j.attempt = None;
                    self.store.save(j).await?;
                    return Err(reason);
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
                    Some(RunEvent::Tool(call)) => {
                        if let Err(error) = self.progress(j, r, role, call).await {
                            cancel.cancel();
                            let _ = run.await;
                            return Err(error);
                        }
                    }
                    None => listening = false,
                }
            }
        };
        let paused = self.codex_paused().await?;
        match result {
            Ok(run) => {
                self.live(j, r).await?;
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

    async fn progress(&self, j: &Job, r: &Repo, role: Role, call: DynamicToolCall) -> Result<()> {
        let mut success = false;
        if call.params.tool == "report_progress"
            && call.params.namespace.is_none()
            && let Some(message) = call.params.arguments["message"].as_str().map(str::trim)
            && !message.is_empty()
            && message.len() <= 2000
        {
            self.live(j, r).await?;
            let message = self.clean(message);
            // A replacement turn can repeat a tool call with a different call ID.
            let marker = format!(
                "looma-{}",
                crate::config::hash(format!("{role:?}\n{message}"))
            );
            let body = format!(
                "{marker}\n\n**Looma · {}**\n\n{message}",
                j.issue.identifier
            );
            self.tracker.comment(&j.issue.id, &marker, &body).await?;
            success = true;
        }
        let text = if success {
            "Progress posted to Linear."
        } else {
            "Expected a short message for the current issue."
        };
        call.respond(DynamicToolCallResponse::Content {
            content_items: vec![DynamicToolOutput::InputText { text: text.into() }],
            success,
        })
        .await
        .map_err(|error| Fault::Retry(error.to_string(), None))?;
        Ok(())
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
