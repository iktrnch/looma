use super::*;
use crate::output;
fn block(reason: impl Into<String>) -> anyhow::Error {
    Fault::Block(reason.into()).into()
}

impl Engine {
    async fn observe(&self, j: &Job, r: &Repo) -> Result<Pr> {
        let pr = j.pr.as_ref().ok_or_else(|| block("missing PR identity"))?;
        let p = self
            .forge
            .discover(r, &j.work.branch, Some(pr.number))
            .await?
            .ok_or_else(|| block("PR unavailable"))?;
        if p.number != pr.number {
            return Err(block("PR number changed"));
        }
        Ok(p)
    }
    // The serialized job is the outbox for status, Git and PR operations.
    // A checkpoint always precedes the write, including on replay.
    async fn flush(&self, j: &mut Job, s: &States, r: &Repo) -> Result<()> {
        self.store.save(j).await?;
        if j.pending.is_none() && j.desired.is_none() {
            return Ok(());
        }
        if self.store.interrupt(&j.issue.id).await? || self.stop.is_cancelled() {
            return Err(Fault::Cancelled.into());
        }
        if j.desired.as_ref() == Some(&s.human) {
            self.fresh(j, r).await?;
            if !j.approved(&self.observe(j, r).await?) {
                j.pending = None;
                j.desired = None;
                j.phase = AwaitingCI;
                self.store.save(j).await?;
                return Err(Fault::Changed.into());
            }
        }
        if let Some(n) = &j.pending {
            let id = self
                .tracker
                .comment(&j.issue.id, &n.marker, &self.clean(&n.body))
                .await?;
            self.store.delivered(&n.marker, &id).await?;
            if j.desired.as_ref() == Some(&s.human)
                && let Some(head) = &j.head
            {
                j.ready.push(head.clone());
            }
            j.pending = None;
            self.store.save(j).await?;
        }
        if let Some(target) = j.desired.clone() {
            if target != j.issue.state {
                if target == s.human {
                    self.fresh(j, r).await?;
                    if !j.approved(&self.observe(j, r).await?) {
                        return Err(Fault::Changed.into());
                    }
                }
                self.tracker
                    .transition(&j.issue.id, &j.issue.state, &target)
                    .await?;
                j.issue.state = target;
            }
            j.desired = None;
            self.store.save(j).await?;
        }
        Ok(())
    }
    pub(super) async fn step(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        let Some(i) = self.tracker.issue(&j.issue.id).await? else {
            j.phase = Cancelled;
            j.desired = None;
            j.pending = None;
            j.completed = None;
            j.reason = Some("issue visibility lost".into());
            return Ok(());
        };
        if !self.scoped(&i, r) {
            j.phase = Cancelled;
            j.desired = None;
            j.pending = None;
            j.completed = None;
            j.reason = Some("issue no longer in scope".into());
            return Ok(());
        }
        if j.target != r.base_branch || j.remote != r.github_repo {
            return Err(block("repository mapping changed"));
        }
        if j.stage == "reserve" && j.phase == Claimed && i.state != j.issue.state {
            return Err(Fault::Changed.into());
        }
        let moved = i.state != j.issue.state && Some(&i.state) != j.desired.as_ref();
        let material = spec(&j.issue) != spec(&i) || j.digest != self.cfg.digest;
        let requeue = i.state == s.todo || i.state == s.rework;
        let terminal = s.terminal.contains(&i.state);
        let inactive = terminal
            || ![&s.todo, &s.dev, &s.review, &s.human, &s.rework, &s.blocked].contains(&&i.state);
        if j.phase != Merged {
            if inactive || moved && [&s.blocked, &s.human].contains(&&i.state) {
                j.pending = None;
                j.desired = None;
                j.completed = None;
                if !terminal || (j.pr.is_none() && j.stage != "publish PR") {
                    j.phase = if i.state == s.blocked {
                        Blocked
                    } else {
                        Cancelled
                    };
                    j.issue = i;
                    return Ok(());
                }
                // Reconcile native merge automation before recording manual closure.
            }
            if j.phase == Blocked && !moved && (j.pending.is_some() || j.desired.is_some()) {
                j.issue = i;
                return self.flush(j, s, r).await;
            }
        }
        if j.pr.is_none()
            && j.stage == "publish PR"
            && let Some(p) = self.forge.discover(r, &j.work.branch, None).await?
        {
            if Some(&p.head) != j.head.as_ref() {
                return Err(block("unexpected candidate during PR discovery"));
            }
            j.pr = Some(p);
            self.store.save(j).await?;
        }
        if j.pr.is_some() && j.phase != Merged {
            let p = match self.observe(j, r).await {
                Err(e) if inactive => {
                    j.phase = Cancelled;
                    j.issue = i;
                    warn!(error=%e,"terminal PR verification unavailable");
                    return Ok(());
                }
                other => other?,
            };
            if p.merged {
                if j.phase != ReadyForHuman
                    || j.desired.is_some()
                    || j.head.as_ref() != Some(&p.head)
                    || j.base.as_ref() != Some(&p.base)
                    || !j.approved(j.pr.as_ref().unwrap())
                    || material
                {
                    error!(
                        pr = p.number,
                        "human merge without current automated approval"
                    );
                    j.reason = Some("human merge without current automated approval".into());
                }
                j.phase = Merged;
                j.merged_at = Some(now());
                j.pending = None;
                j.desired = (!terminal
                    && [&s.dev, &s.rework, &s.review, &s.human].contains(&&i.state))
                .then(|| s.terminal[0].clone());
                j.pr = Some(p);
                j.issue = i;
                return self.flush(j, s, r).await;
            }
            if p.closed && (!j.pr.as_ref().unwrap().closed || j.phase == Publishing) && !terminal {
                j.pr = Some(p);
                j.issue = i;
                return Err(block("PR closed without merge"));
            }
            j.pr = Some(p);
        }
        if j.phase == Merged || j.pr.as_ref().is_some_and(|p| p.closed) && requeue && moved {
            if requeue && moved {
                let generation = j.generation + 1;
                let work = self.git.work(r, &i.id, &i.identifier, generation);
                *j = Job::new(i.clone(), r, generation, work, self.cfg.digest.clone());
            } else {
                if moved || terminal {
                    j.desired = None
                }
                j.issue = i;
                self.flush(j, s, r).await?;
                if !j.cleaned
                    && let (Some(days), Some(at)) = (self.cfg.service.retention_days, j.merged_at)
                    && now() >= at + 86400 * i64::from(days)
                {
                    j.stage = "retention cleanup".into();
                    self.store.save(j).await?;
                    self.git.cleanup(r, &j.work).await?;
                    j.cleaned = true;
                }
                return Ok(());
            }
        }
        if moved {
            j.desired = None;
            j.pending = None;
            j.completed = None;
        }
        if inactive {
            j.issue = i;
            j.phase = Cancelled;
            j.pending = None;
            j.desired = None;
            return Ok(());
        }
        if i.state == s.blocked && j.desired.is_none() {
            j.issue = i;
            j.phase = Blocked;
            return Ok(());
        }
        if (j.phase == Blocked || j.phase == Cancelled) && moved && requeue {
            j.issue = i.clone();
            j.epoch += 1;
            j.round = 0;
            j.ci_rounds = 0;
            j.retries = 0;
            j.next = 0;
            j.reason = None;
            j.phase = Claimed;
            j.interrupted = false;
            j.dev = None;
            if let Some(pr) = &j.pr
                && Some(&pr.head) != j.head.as_ref()
            {
                let c = self.git.candidate(r, &j.work, false).await?;
                if c.head != pr.head || c.base != pr.base {
                    return Err(block(
                        "synchronize the local and remote branch before requeue",
                    ));
                }
                j.head = Some(c.head);
                j.base = Some(c.base);
                j.merge_base = Some(c.merge_base);
                j.phase = AwaitingCI;
                j.evidence = None;
                j.desired = Some(s.review.clone());
                j.since = now();
                j.stage = "verify operator-synchronized branch".into();
                self.store.save(j).await?;
                self.git.accept_remote(r, &j.work, &pr.head).await?;
            }
        } else if moved && requeue {
            j.rework();
            j.evidence = None;
        } else if moved && i.state == s.human && j.phase != ReadyForHuman {
            j.phase = Cancelled;
            j.issue = i;
            return Ok(());
        }
        j.issue = i;
        if matches!(j.phase, Blocked | Cancelled) {
            return self.flush(j, s, r).await;
        }
        if material {
            j.digest = self.cfg.digest.clone();
            j.evidence = None;
            j.completed = None;
            if j.desired.as_ref() == Some(&s.human) {
                j.pending = None;
                j.desired = None;
            }
            if matches!(j.phase, ReadyForHuman | Reviewing | AwaitingCI) {
                j.phase = AwaitingCI;
                j.desired = Some(s.review.clone());
                j.since = now()
            }
            if j.phase == Publishing {
                j.rework()
            }
        }
        if !self.eligible(&j.issue, r).await? {
            return Ok(());
        }
        if j.interrupted {
            j.interrupted = false;
            if j.phase == Developing {
                return Err(block(
                    "interrupted developer, inspect retained workspace and requeue",
                ));
            }
        }
        self.flush(j, s, r).await?;
        if j.phase == Claimed {
            j.phase = Developing;
            j.notice(format!("**Developer kickoff** · {}\n\nBranch `{}`. Inspect scope and repository rules, implement acceptance criteria and run regression checks before publication.",self.clean(&j.issue.title),j.work.branch));
            j.desired = Some(s.dev.clone());
            self.flush(j, s, r).await?;
        }
        match j.phase {
            Developing => self.develop(j, r, s).await,
            Publishing => self.publish(j, r, s).await,
            AwaitingCI | Reviewing | ReadyForHuman => self.gate(j, r, s).await,
            _ => Ok(()),
        }
    }
    async fn develop(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        if j.round >= self.cfg.workflow.max_review_rounds {
            return Err(block("review budget exhausted"));
        }
        if (j.session.is_some() || j.head.is_some()) && !j.work.path.is_dir() {
            return Err(block("existing workspace missing"));
        }
        j.stage = "prepare development".into();
        self.store.save(j).await?;
        self.git.prepare(r, &j.work).await?;
        if let Some(p) = &j.pr
            && Some(&p.head) != j.head.as_ref()
        {
            return Err(block("unexpected remote update"));
        }
        if j.completed.is_none()
            && let Some(script) = &r.hooks.before
        {
            self.git.hook(&j.work, script).await?
        }
        let run = self.execute(j, r, None).await;
        if let Some(script) = &r.hooks.after {
            self.git.hook(&j.work, script).await?
        }
        let run = run?;
        j.session = run
            .session
            .map(|id| (self.cfg.agents.developer.provider, id));
        let dev = output::development(run.output)?;
        if dev.status != Status::Candidate {
            info!(status=?dev.status,"developer needs attention");
            return Err(block(format!(
                "{} {}",
                dev.summary,
                dev.human_questions.join(", ")
            )));
        }
        if let Some(e) = &mut j.evidence {
            for (id, state) in &mut e.findings {
                if state == "open" {
                    *state = match (dev.addressed.contains(id), dev.disputed.contains(id)) {
                        (true, false) => "addressed",
                        (false, true) => "disputed",
                        _ => return Err(block("missing or contradictory finding disposition")),
                    }
                    .into();
                }
            }
            self.store.save(j).await?;
        }
        j.completed = None;
        j.dev = Some(dev);
        j.phase = Publishing;
        j.stage = "commit verified developer output".into();
        self.store.save(j).await?;
        self.publish(j, r, s).await
    }
    async fn publish(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        self.fresh(j, r).await?;
        let c = self.git.candidate(r, &j.work, true).await?;
        if j.pr.as_ref().is_some_and(|p| p.head == c.head)
            && j.stage != "push"
            && j.stage != "publish PR"
        {
            return Err(block("no new commit for rework"));
        }
        if matches!(j.stage.as_str(), "push" | "publish PR") && j.head.as_ref() != Some(&c.head) {
            return Err(block("candidate changed during publication"));
        }
        j.head = Some(c.head.clone());
        j.base = Some(c.base.clone());
        j.merge_base = Some(c.merge_base);
        j.stage = "push".into();
        self.store.save(j).await?;
        self.fresh(j, r).await?;
        if let Some(recorded) = &j.pr {
            let current = self.observe(j, r).await?;
            if current.closed || current.merged {
                return Err(Fault::Changed.into());
            }
            if current.base != c.base || (current.head != recorded.head && current.head != c.head) {
                return Err(block("PR changed before publication"));
            }
            if let Checks::Behind(reason) = current.checks {
                return Err(block(reason));
            }
        }
        self.fresh(j, r).await?;
        self.git.push(r, &j.work, &c.head).await?;
        j.stage = "publish PR".into();
        self.store.save(j).await?;
        let d = j
            .dev
            .as_ref()
            .ok_or_else(|| block("missing developer evidence"))?;
        let title = self
            .clean(&format!("{} {}", j.issue.identifier, j.issue.title))
            .chars()
            .take(240)
            .collect::<String>();
        let body = format!(
            "{} · generation {}\n\n{}\n\nVerification\n{}",
            j.issue.identifier, j.generation, d.summary, d.tests
        );
        self.fresh(j, r).await?;
        let p = self
            .forge
            .publish(r, &j.work.branch, &title, &self.clean(&body))
            .await?;
        if j.pr.as_ref().is_some_and(|old| old.number != p.number) || p.head != c.head {
            return Err(block("PR identity or candidate mismatch"));
        }
        if p.closed || p.merged {
            j.pr = Some(p);
            self.store.save(j).await?;
            return Err(Fault::Changed.into());
        }
        let msg = format!(
            "**Developer candidate** · {} · `{}`\n\n{}\n\nVerification · {}\n\nLimitations · {:?}\n\nAddressed {:?} · disputed {:?}",
            p.url, c.head, d.summary, d.tests, d.limitations, d.addressed, d.disputed
        );
        j.pr = Some(p);
        j.phase = AwaitingCI;
        j.since = now();
        j.stage = "required checks".into();
        j.notice(msg);
        j.desired = Some(s.review.clone());
        self.flush(j, s, r).await
    }
    async fn gate(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        let p = j.pr.clone().ok_or_else(|| block("no recorded PR"))?;
        if p.closed || p.merged {
            return Err(block("PR unavailable"));
        }
        if j.head.as_ref() != Some(&p.head) {
            return Err(block("remote head changed, inspect retained workspace"));
        }
        if j.base.as_ref() != Some(&p.base) {
            j.completed = None;
            j.base = Some(p.base.clone());
            j.evidence = None;
            j.since = now();
            j.phase = AwaitingCI;
            j.desired = Some(s.review.clone());
            self.flush(j, s, r).await?;
        }
        if let Checks::Behind(reason) = &p.checks {
            return Err(block(reason.clone()));
        }
        if p.mergeable == Some(false) {
            return Err(block("resolve merge conflicts manually"));
        }
        if j.phase == ReadyForHuman {
            if j.approved(&p) {
                return Ok(());
            }
            j.phase = AwaitingCI;
            j.desired = Some(s.review.clone());
            j.since = now();
            self.flush(j, s, r).await?;
        }
        if let Checks::Failed(names) = &p.checks {
            if j.ready.contains(&p.head) {
                return Err(block(format!(
                    "CI regressed after human handoff · {names:?}. Request rework explicitly."
                )));
            }
            if j.ci_rounds >= self.cfg.workflow.max_ci_rework_rounds {
                return Err(block(format!("CI rework exhausted · {names:?}")));
            }
            j.ci_rounds += 1;
            j.rework();
            j.feedback = Some(j.notice(format!(
                "**CI failure** · {} · `{}`\n\nReproduce and fix {}. See {}/checks",
                p.url,
                p.head,
                names.join(", "),
                p.url
            )));
            j.desired = Some(s.rework.clone());
            return self.flush(j, s, r).await;
        }
        if p.checks != Checks::Passed || p.mergeable != Some(true) {
            if now() - j.since >= self.cfg.workflow.ci_timeout_seconds as i64 {
                return Err(block("required checks or mergeability unavailable"));
            }
            return Ok(());
        }
        if !j.approved(&p) {
            if j.round >= self.cfg.workflow.max_review_rounds {
                return Err(block("review budget exhausted"));
            }
            j.phase = Reviewing;
            j.stage = "review snapshot".into();
            self.store.save(j).await?;
            let c = self.git.candidate(r, &j.work, false).await?;
            if c.head != p.head || c.base != p.base {
                return Err(Fault::Retry("comparison changed".into(), None).into());
            }
            let run = self.execute(j, r, Some(&c)).await?;
            let review = output::review(run.output, &c.head, &c.base)?;
            let latest = self.observe(j, r).await?;
            if latest.head != c.head
                || latest.base != c.base
                || latest.closed
                || latest.checks != Checks::Passed
                || latest.mergeable != Some(true)
            {
                return Err(Fault::Changed.into());
            }
            j.completed = None;
            j.round += 1;
            let mut findings = Vec::new();
            let mut details = String::new();
            for (index, f) in review.findings.iter().enumerate() {
                let id = if j.epoch == 0 {
                    format!("F{}-{}", j.round, index + 1)
                } else {
                    format!("E{}-F{}-{}", j.epoch, j.round, index + 1)
                };
                details.push_str(&format!(
                    "\n\n{id} · {:?} · {} · {} {}–{}\n\n{} · {}\n\nRequested change · {}",
                    f.severity,
                    f.title,
                    f.path,
                    f.line_start,
                    f.line_end,
                    f.evidence,
                    f.impact,
                    f.requested_change
                ));
                findings.push((
                    id,
                    if f.severity == Severity::Advisory {
                        "advisory"
                    } else {
                        "open"
                    }
                    .into(),
                ))
            }
            let provider = self.cfg.agents.reviewer.provider;
            let msg = format!(
                "**Review {} · {provider:?} · {:?}**\n\nBase `{}` · head `{}`\n\n{}{}\n\nLimitations · {:?}",
                j.round,
                review.verdict,
                c.base,
                c.head,
                review.summary,
                details,
                review.limitations
            );
            let verdict = review.verdict.clone();
            j.evidence = Some(Evidence {
                id: Uuid::new_v4().to_string(),
                round: j.round,
                at: now(),
                provider,
                review,
                findings,
                specification: spec(&j.issue),
            });
            let marker = j.notice(msg);
            match verdict {
                Verdict::ChangesRequested
                    if j.round < self.cfg.workflow.max_review_rounds
                        && !j.ready.contains(&p.head) =>
                {
                    j.feedback = Some(marker);
                    j.rework();
                    j.desired = Some(s.rework.clone());
                }
                Verdict::Blocked | Verdict::ChangesRequested => {
                    j.phase = Blocked;
                    j.reason = Some("review blocked or budget exhausted".into());
                    j.desired = Some(s.blocked.clone());
                }
                Verdict::Approved => {}
            }
            self.flush(j, s, r).await?;
            if verdict != Verdict::Approved {
                return Ok(());
            }
        }
        if !j.ready.contains(&p.head) {
            let advisory = &j.evidence.as_ref().unwrap().review.findings;
            j.notice(format!("**Ready for human review** · {}\n\nReviewed `{}` against `{}`. Required checks passed · {}. Verification · {}. Advisory findings · {}",p.url,p.head,p.base,r.required_checks.join(", "),j.dev.as_ref().map_or("",|d|d.tests.as_str()),advisory.iter().map(|f|f.title.as_str()).collect::<Vec<_>>().join(", ")));
        }
        j.phase = ReadyForHuman;
        j.desired = Some(s.human.clone());
        j.stage = "human decision".into();
        self.flush(j, s, r).await
    }
}
