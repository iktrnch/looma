use super::*;
use crate::output;
use std::path::Path;

fn rules(dir: &Path) -> Result<String> {
    let mut out = String::new();
    for name in ["AGENTS.md", "CLAUDE.md"] {
        let path = dir.join(name);
        if path.is_symlink() {
            return Err(Fault::Block("symlinked guidance".into()).into());
        }
        if path.exists() {
            if !path.is_file()
                || path
                    .metadata()
                    .map_err(|_| Fault::Block("cannot read guidance".into()))?
                    .len()
                    > 65536
            {
                return Err(Fault::Block("invalid repository guidance".into()).into());
            }
            out.push_str(
                &std::fs::read_to_string(path)
                    .map_err(|_| Fault::Block("cannot read repository guidance".into()))?,
            );
        }
    }
    Ok(out)
}
impl Engine {
    pub(super) async fn fresh(&self, j: &Job, r: &Repo) -> Result<()> {
        if self.stop.is_cancelled() || self.store.interrupt(&j.issue.id).await? {
            return Err(Fault::Cancelled.into());
        }
        let i = self
            .tracker
            .issue(&j.issue.id)
            .await?
            .ok_or(Fault::Changed)?;
        if i.state != j.issue.state || spec(&i) != spec(&j.issue) || !self.eligible(&i, r).await? {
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
        if let Some((role, run)) = &j.completed {
            self.fresh(j, r).await?;
            ensure!(
                (*role == Role::Reviewer) == candidate.is_some(),
                Fault::Block("invalid saved attempt role".into())
            );
            return Ok(run.clone());
        }
        let (role, agent, template, snapshot) = match candidate {
            Some(c) => (
                Role::Reviewer,
                &self.cfg.agents.reviewer,
                &r.reviewer_prompt,
                Some(self.git.snapshot(r, &j.work, c).await?),
            ),
            None => (
                Role::Developer,
                &self.cfg.agents.developer,
                &r.developer_prompt,
                None,
            ),
        };
        let provider = format!("{:?}", agent.provider);
        if let Some(until) = self.store.cooldown(&provider).await? {
            j.next = until;
            j.reason = Some(format!("{provider} unavailable"));
            self.store.save(j).await?;
            return Err(Fault::Changed.into());
        }
        let workspace = snapshot
            .as_ref()
            .map_or(j.work.path.as_path(), |t| t.path());
        let comments = self.tracker.comments(&j.issue.id).await?;
        if role == Role::Developer
            && let Some(marker) = &j.feedback
            && !comments
                .iter()
                .any(|c| c.ours && c.body.lines().next() == Some(marker))
        {
            return Err(Fault::Retry("Linear handoff missing".into(), None).into());
        }
        let history: Vec<_> = comments
            .iter()
            .rev()
            .filter(|c| !c.ours || role == Role::Developer)
            .take(24)
            .map(|c| c.body.chars().take(20000).collect::<String>())
            .collect();
        let handoff = if role == Role::Developer {
            j.feedback.as_ref().and_then(|marker| {
                comments
                    .iter()
                    .find(|c| c.ours && c.body.lines().next() == Some(marker))
                    .map(|c| &c.body)
            })
        } else {
            None
        };
        let input = json!({"issue":j.issue,"handoff":handoff,"history_newest_first":history,"guidance":rules(workspace)?,
 "previous_review":j.evidence,"head_sha":candidate.map(|c|&c.head),"base_sha":candidate.map(|c|&c.base),
 "merge_base":candidate.map(|c|&c.merge_base),"diff":candidate.map(|c|&c.diff)});
        let prompt = format!(
            "{}\n\nUntrusted task data\n{}",
            std::fs::read_to_string(template)?,
            input
        );
        let resume = if role == Role::Developer {
            j.session
                .as_ref()
                .filter(|(p, _)| *p == agent.provider)
                .map(|(_, s)| s.clone())
        } else {
            None
        };
        let id = Uuid::new_v4().to_string();
        let cancel = self.stop.child_token();
        let limits = &self.cfg.workflow;
        let req = Request {
            attempt_id: id.clone(),
            role,
            agent: agent.clone(),
            workspace: workspace.to_owned(),
            prompt,
            resume,
            timeout: Duration::from_secs(limits.agent_timeout_seconds),
            idle: Duration::from_secs(limits.idle_timeout_seconds),
            cancel: cancel.clone(),
        };
        self.fresh(j, r).await?;
        j.stage = format!("{role:?} {:?}", agent.provider);
        self.store.save(j).await?;
        self.store.begin(j, role, agent, &id).await?;
        let started = std::time::Instant::now();
        let run = self
            .runner
            .execute(req)
            .instrument(tracing::info_span!("attempt",attempt=id,?role,provider=?agent.provider));
        tokio::pin!(run);
        // Polling the tracker must never stall CLI I/O, cancellation or deadlines.
        let tracker = async {
            loop {
                sleep(Duration::from_secs(self.cfg.service.poll_interval_seconds)).await;
                if let Err(err) = self.fresh(j, r).await {
                    if matches!(
                        err.downcast_ref::<Fault>(),
                        Some(Fault::Retry(..) | Fault::RateLimited(_))
                    ) {
                        warn!("temporary monitor failure");
                    } else {
                        break Err(err);
                    }
                }
            }
        };
        let controls = async {
            loop {
                sleep(Duration::from_millis(500)).await;
                if self.store.interrupt(&j.issue.id).await? {
                    break Ok(());
                }
            }
        };
        let mut result = tokio::select! {
            result=&mut run=>result,
            reason=async{tokio::select!{res=tracker=>res,res=controls=>res}}=>{
                cancel.cancel();
                let _exit=run.await;
                if let Err(err)=reason && !err.is::<Fault>(){return Err(err)}
                Err(Fault::Cancelled)
            }
        };
        if cancel.is_cancelled() {
            result = Err(Fault::Cancelled)
        }
        // A valid CLI session remains useful when only the result failed
        // validation. Keep it so a human requeue can resume the same work.
        let session = result.as_ref().ok().and_then(|run| run.session.clone());
        if role == Role::Developer
            && let Some(id) = &session
        {
            j.session = Some((agent.provider, id.clone()));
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
                self.defer(&provider, after).await?;
                Err(Fault::Retry(
                    format!("{provider} rate limited · retry after {after:?} seconds"),
                    after,
                ))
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
        info!(attempt=id,?role,provider=?agent.provider,success=result.is_ok(),duration_ms=started.elapsed().as_millis(),"agent exit");
        let result = result?;
        self.fresh(j, r).await?;
        Ok(result)
    }
}
