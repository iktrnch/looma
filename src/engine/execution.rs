use super::*;
use crate::output;

impl Engine {
    pub(super) async fn fresh(&self, j: &Job, r: &Repo) -> Result<()> {
        if self.stop.is_cancelled() || self.store.interrupt(&j.issue.id).await? {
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
            || (j.phase != Merged && !self.eligible(&issue, r).await?)
        {
            return Err(Fault::Changed.into());
        }
        Ok(())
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
        self.fresh(j, r).await?;
        if let Some((cached_role, run)) = &j.completed {
            ensure!(
                *cached_role == role,
                Fault::Block("invalid saved attempt role".into())
            );
            return Ok(run.clone());
        }
        if let Some(until) = self.store.cooldown("Codex").await? {
            j.next = until;
            self.store.save(j).await?;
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
        let workspace = std::path::PathBuf::from(crate::workspace::CHECKOUT);
        #[cfg(test)]
        let workspace = if self.git.isolated() {
            workspace
        } else {
            snapshot
                .as_ref()
                .map_or_else(|| j.work.path.clone(), |tmp| tmp.path().to_path_buf())
        };

        let comments = self.tracker.comments(&j.issue.id).await?;
        let handoff = if role == Role::Developer {
            match &j.feedback {
                Some(marker) => Some(
                    comments
                        .iter()
                        .find(|c| c.ours && c.body.lines().next() == Some(marker))
                        .map(|c| c.body.as_str())
                        .ok_or_else(|| Fault::Retry("Linear handoff missing".into(), None))?,
                ),
                None => None,
            }
        } else {
            None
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
        let guidance = self.git.guidance(&j.work, &workspace).await?;
        let input = json!({
            "issue": j.issue,
            "clarification": answer,
            "handoff": handoff,
            "guidance": guidance,
            "previous_review": j.evidence,
            "head_sha": candidate.map(|c| &c.head),
            "base_sha": candidate.map(|c| &c.base),
            "merge_base": candidate.map(|c| &c.merge_base),
            "diff": candidate.map(|c| &c.diff)
        });
        let resumed = clarification.map(|q| q.session.clone()).or_else(|| {
            if role == Role::Developer {
                j.session.as_ref().map(|(_, id)| id.clone())
            } else {
                None
            }
        });
        let id = match &j.attempt {
            Some((saved_role, id)) if *saved_role == role => id.clone(),
            Some(_) => {
                return Err(
                    Fault::Block("different role still owns an unfinished attempt".into()).into(),
                );
            }
            None => Uuid::new_v4().to_string(),
        };
        let cancel = self.stop.child_token();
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
        j.stage = format!("{role:?} Codex");
        self.store.save(j).await?;
        self.store.begin(j, role, &self.cfg.codex, &id).await?;
        let run = self.runner.execute(request);
        tokio::pin!(run);
        let snapshot_job = j.clone();
        let tracker = async {
            loop {
                sleep(Duration::from_secs(self.cfg.service.poll_interval_seconds)).await;
                if let Err(e) = self.fresh(&snapshot_job, r).await
                    && !matches!(
                        e.downcast_ref::<Fault>(),
                        Some(Fault::Retry(..) | Fault::RateLimited(_))
                    )
                {
                    return e;
                }
            }
        };
        let controls = async {
            loop {
                sleep(Duration::from_millis(500)).await;
                if self.store.interrupt(&snapshot_job.issue.id).await? {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        };
        let monitor = async {
            tokio::select! { _ = tracker => Ok(()), result = controls => result }
        };
        tokio::pin!(monitor);
        let mut listening = true;
        let result = loop {
            tokio::select! {
                result = &mut run => break result,
                reason = &mut monitor => {
                    cancel.cancel();
                    let stopped = run.await;
                    reason?;
                    break match stopped {
                        Err(Fault::Cancelled | Fault::TurnRetry(..)) | Ok(_) => Err(Fault::Cancelled),
                        Err(error) => Err(error),
                    };
                }
                changed = sessions.changed(), if listening => {
                    listening = changed.is_ok();
                    if listening && role == Role::Developer {
                        let event = sessions.borrow_and_update().clone();
                        if let Some(session) = event {
                            j.session = Some((Provider::Codex, session));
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
        let session = result
            .as_ref()
            .ok()
            .and_then(|run| run.session.clone())
            .or_else(|| sessions.borrow().clone());
        if role == Role::Developer
            && let Some(id) = &session
        {
            j.session = Some((Provider::Codex, id.clone()));
        }
        let preserve_attempt = matches!(result, Err(Fault::Retry(..)));
        if !preserve_attempt {
            j.attempt = None;
        }
        let result = result.and_then(|mut run| {
            self.redact(&mut run.output);
            if let Some(c) = candidate {
                output::review(run.output.clone(), &c.head, &c.base)?;
            } else {
                output::development(run.output.clone())?;
            }
            Ok(run)
        });
        let result = match result {
            Err(Fault::RateLimited(after)) => {
                self.defer("Codex", after).await?;
                Err(Fault::Retry("Codex usage unavailable".into(), after))
            }
            other => other,
        };
        if let Ok(run) = &result {
            j.completed = Some((role, run.clone()));
        }
        self.store
            .finish(
                j,
                &id,
                session.as_deref(),
                result.as_ref().err().map(ToString::to_string).as_deref(),
            )
            .await?;
        let result = result?;
        self.fresh(j, r).await?;
        Ok(result)
    }
}
