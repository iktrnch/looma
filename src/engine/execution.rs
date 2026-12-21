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
        if self.store.cooldown("Codex").await?.is_some() {
            return Err(Fault::Changed.into());
        }
        #[cfg(test)]
        let snapshot = if let Some(c) = candidate
            && !self.git.isolated()
        {
            Some(self.git.snapshot(r, &j.work, c).await?)
        } else {
            None
        };
        let workspace = std::path::PathBuf::from(crate::agent::sandbox::CHECKOUT);
        #[cfg(test)]
        let workspace = if self.git.isolated() {
            workspace
        } else {
            snapshot
                .as_ref()
                .map_or_else(|| j.work.path.clone(), |tmp| tmp.path().to_path_buf())
        };

        let clarification = j.clarification.as_ref().filter(|q| q.role == role);
        let answer = clarification.and_then(|q| {
            q.answer.as_ref().map(|a| {
                json!({
                    "question": q.question, "answer": self.clean(&a.body)
                })
            })
        });
        let template = match role {
            Role::Developer => include_str!("../../prompts/developer.md"),
            Role::Reviewer => include_str!("../../prompts/reviewer.md"),
        };
        let input = json!({
            "issue": j.issue,
            "clarification": answer,
            "handoff": j.feedback,
            "head_sha": candidate.map(|c| &c.head),
            "base_sha": candidate.map(|c| &c.base),
            "merge_base": candidate.map(|c| &c.merge_base),
            "diff": candidate.map(|c| &c.diff)
        });
        let resumed = clarification.map(|q| q.session.clone()).or_else(|| {
            if role == Role::Developer {
                j.session.clone()
            } else {
                None
            }
        });
        let id = j
            .attempt
            .as_ref()
            .filter(|(saved, _)| *saved == role)
            .map(|(_, id)| id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let cancel = CancellationToken::new();
        let (session_updates, mut sessions) = tokio::sync::watch::channel(None);
        let request = Request {
            attempt_id: id.clone(),
            agent: self.cfg.codex.clone(),
            role,
            workspace,
            sandbox_id: j.work.sandbox.clone().unwrap_or_default(),
            review_round: j.round + 1,
            prompt: format!("{template}\n\nUntrusted task data\n{input}"),
            resume: resumed,
            timeout: Duration::from_secs(self.cfg.workflow.agent_timeout_seconds),
            idle: Duration::from_secs(self.cfg.workflow.idle_timeout_seconds),
            cancel: cancel.clone(),
            session_updates,
        };

        j.attempt = Some((role, id.clone()));
        self.store.save(j).await?;
        tracing::info!(issue = %j.issue.identifier, ?role, round = j.round + 1, "Codex session started");
        let run = self.runner.execute(request);
        tokio::pin!(run);
        let snapshot_job = j.clone();
        let tracker = async {
            loop {
                sleep(Duration::from_secs(self.cfg.service.poll_interval_seconds)).await;
                if let Err(e) = self.live(&snapshot_job, r).await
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
                changed = sessions.changed(), if listening => {
                    listening = changed.is_ok();
                    if listening && role == Role::Developer {
                        let event = sessions.borrow_and_update().clone();
                        if let Some(session) = event {
                            j.session = Some(session);
                            if let Err(error) = self.store.save(j).await {
                                cancel.cancel();
                                let _ = run.await;
                                return Err(error);
                            }
                        }
                    }
                }
            }
        };
        if result.is_ok() {
            tracing::info!(issue = %j.issue.identifier, ?role, "Codex session completed");
        }
        let session = result
            .as_ref()
            .ok()
            .and_then(|run| run.session.clone())
            .or_else(|| sessions.borrow().clone());
        if role == Role::Developer
            && let Some(id) = &session
        {
            let saved = Some(id.clone());
            if j.session != saved {
                j.session = saved;
                self.store.save(j).await?;
            }
        }
        match result {
            Ok(run) => {
                self.live(j, r).await?;
                Ok(run)
            }
            Err(Fault::RateLimited(after)) => {
                self.defer("Codex", after).await?;
                j.attempt = None;
                self.store.save(j).await?;
                Err(Fault::Changed.into())
            }
            Err(error) => {
                if !matches!(error, Fault::Retry(..)) {
                    j.attempt = None;
                    self.store.save(j).await?;
                }
                Err(error.into())
            }
        }
    }
}
