use super::*;
use crate::output;

fn block(reason: impl Into<String>) -> anyhow::Error {
    Fault::Block(reason.into()).into()
}

impl Engine {
    async fn observe(&self, j: &Job, r: &Repo) -> Result<Option<Pr>> {
        if j.pr.is_none() && j.stage != "publish PR" {
            return Ok(None);
        }
        let known = j.pr.as_ref().map(|p| p.number);
        let current = self.forge.discover(r, &j.work.branch, known).await?;
        if let Some(known) = known
            && current.as_ref().is_none_or(|p| p.number != known)
        {
            return Err(block("recorded PR unavailable"));
        }
        Ok(current)
    }

    async fn flush(&self, j: &mut Job, r: &Repo) -> Result<()> {
        self.store.save(j).await?;
        if j.pending.is_none() && j.desired.is_none() {
            return Ok(());
        }
        self.fresh(j, r).await?;
        if j.phase == ReadyForHuman
            && j.pending.is_some()
            && !self.observe(j, r).await?.is_some_and(|pr| j.approved(&pr))
        {
            if let (Some(head), Some(base)) = (&j.head, &j.base) {
                j.ready.retain(|key| key != &format!("{head}:{base}"));
            }
            j.pending = None;
            j.phase = AwaitingCI;
            j.since = now();
            self.store.save(j).await?;
            return Ok(());
        }
        if let Some(notice) = &j.pending {
            let id = self
                .tracker
                .comment(&j.issue.id, &notice.marker, &self.clean(&notice.body))
                .await?;
            self.store.delivered(&notice.marker, &id).await?;
            if let Some(question) = &mut j.clarification
                && question.marker == notice.marker
            {
                question.comment_id = Some(id);
            }
            j.pending = None;
            self.store.save(j).await?;
        }
        if let Some(target) = j.desired.clone() {
            if target != j.issue.state {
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
        if !j.legacy
            && j.stage != "reserve"
            && j.work.sandbox.is_none()
            && self
                .git
                .reconcile_worker(&mut j.work, &self.deployment)
                .await?
        {
            self.store.save(j).await?;
        }
        let Some(issue) = self.tracker.issue(&j.issue.id).await? else {
            self.abandon_attempt(j).await?;
            self.git.stop(&j.work).await?;
            return Ok(());
        };
        let previous_state = j.issue.state.clone();
        let changed = issue.state != previous_state && j.desired.as_ref() != Some(&issue.state);
        let material = spec(&j.issue) != spec(&issue) || j.digest != self.cfg.digest;
        if j.target != r.base_branch || j.remote != r.github_repo {
            return Err(block("repository mapping changed"));
        }
        let delegated = self.scoped(&issue, r);
        if j.phase == Claimed && j.stage == "reserve" && (!delegated || issue.state != s.todo) {
            return Err(Fault::Changed.into());
        }
        j.issue = issue;

        let terminated = !delegated || s.terminal.contains(&j.issue.state);
        let paused =
            j.issue.state == s.blocked || ![&s.todo, &s.dev, &s.review].contains(&&j.issue.state);
        if j.phase != Merged && (terminated || paused) {
            self.abandon_attempt(j).await?;
            self.git.stop(&j.work).await?;
        }

        if delegated
            && j.phase == Blocked
            && !changed
            && (j.pending.is_some() || j.desired.is_some())
        {
            return self.flush(j, r).await;
        }
        let observation = if j.phase != Merged {
            self.observe(j, r).await
        } else {
            Ok(None)
        };
        let observed = match observation {
            Err(_) if terminated || j.phase == Blocked && !changed => None,
            other => other?,
        };
        if let Some(pr) = observed {
            if pr.merged {
                if j.phase != ReadyForHuman
                    || !j.pr.as_ref().is_some_and(|previous| j.approved(previous))
                    || j.head.as_ref() != Some(&pr.head)
                    || j.base.as_ref() != Some(&pr.base)
                    || material
                {
                    warn!(
                        pr = pr.number,
                        "merged before current automated gates were confirmed"
                    );
                    j.reason = Some("merged before current automated gates were confirmed".into());
                }
                j.phase = Merged;
                j.merged_at = Some(now());
                j.desired = None;
                j.pending = None;
                j.clarification = None;
            } else if pr.closed
                && !s.terminal.contains(&j.issue.state)
                && j.phase != Blocked
                && delegated
            {
                j.pr = Some(pr);
                return Err(block(
                    "PR closed without merge; reopen the recorded PR to resume",
                ));
            }
            if j.stage == "publish PR" && !pr.closed && j.head.as_ref() == Some(&pr.head) {
                j.published_head = Some(pr.head.clone());
            }
            j.pr = Some(pr);
        }

        if j.phase == Merged {
            if j.issue.state == s.terminal[0] {
                if !j.cleaned {
                    j.stage = "cleanup merged sandbox".into();
                    self.store.save(j).await?;
                    self.git.cleanup(r, &j.work).await?;
                    j.cleaned = true;
                }
            } else if delegated && j.issue.state != s.terminal[1] {
                j.desired = Some(s.terminal[0].clone());
                self.flush(j, r).await?;
            }
            return Ok(());
        }

        if terminated {
            j.phase = Cancelled;
            j.desired = None;
            j.pending = None;
            j.clarification = None;
            j.completed = None;
            return Ok(());
        }
        if ![&s.todo, &s.dev, &s.review, &s.blocked].contains(&&j.issue.state) {
            return Ok(());
        }

        if changed
            && (j.issue.state == s.todo && j.phase != Claimed
                || j.issue.state == s.dev && matches!(j.phase, Blocked | Cancelled))
        {
            self.abandon_attempt(j).await?;
            j.rework();
            j.epoch += 1;
            j.round = 0;
            j.ci_rounds = 0;
            j.retries = 0;
            if j.pending
                .as_ref()
                .is_some_and(|notice| j.feedback.as_ref() != Some(&notice.marker))
            {
                j.pending = None;
            }
            j.desired = Some(s.dev.clone());
            j.interrupted = false;
        } else if changed
            && j.issue.state == s.dev
            && matches!(j.phase, ReadyForHuman | AwaitingCI | Reviewing)
        {
            self.abandon_attempt(j).await?;
            j.rework();
            j.pending = None;
            j.desired = None;
        } else if changed && j.issue.state == s.blocked {
            j.phase = Blocked;
            j.pending = None;
            j.desired = None;
        }

        if j.legacy && self.git.isolated() {
            if j.phase != Blocked {
                return Err(block(
                    "legacy native execution retained; reconcile the existing branch and PR before a sandbox cutover",
                ));
            }
            return self.flush(j, r).await;
        }
        if material {
            self.abandon_attempt(j).await?;
            j.digest = self.cfg.digest.clone();
            j.evidence = None;
            j.completed = None;
            j.attempt = None;
            j.clarification = None;
            j.pending = None;
            if matches!(
                j.phase,
                WaitingForHuman | Publishing | Reviewing | AwaitingCI | ReadyForHuman
            ) {
                j.rework();
                j.desired = Some(s.dev.clone());
            }
        }
        if !self.eligible(&j.issue, r).await? {
            self.abandon_attempt(j).await?;
            self.git.stop(&j.work).await?;
            return Ok(());
        }

        self.flush(j, r).await?;

        if j.phase == WaitingForHuman {
            self.git.stop(&j.work).await?;
            self.poll_reply(j, r, s).await?;
            return Ok(());
        }
        if j.phase == Claimed {
            j.phase = Developing;
            j.notice(format!(
                "**Implementation started**\n\nWorking branch `{}`.",
                j.work.branch
            ));
            j.desired = Some(s.dev.clone());
            self.flush(j, r).await?;
        }
        match j.phase {
            Developing => self.develop(j, r, s).await,
            Reviewing => self.review(j, r, s).await,
            Publishing => self.publish(j, r).await,
            AwaitingCI | ReadyForHuman => self.gate(j, r, s).await,
            Blocked => {
                self.git.stop(&j.work).await?;
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub(super) async fn abandon_attempt(&self, j: &mut Job) -> Result<()> {
        if let (Some(id), Some((_, attempt))) = (&j.work.sandbox, &j.attempt) {
            self.runner.cancel_attempt(id, attempt).await?;
        }
        j.attempt = None;
        Ok(())
    }

    async fn provision(&self, j: &mut Job) -> Result<()> {
        self.git.provision(&mut j.work, &self.deployment).await?;
        self.store.save(j).await?;
        Ok(())
    }

    async fn ask(
        &self,
        j: &mut Job,
        r: &Repo,
        role: Role,
        session: Option<String>,
        question: &str,
    ) -> Result<()> {
        let session = session
            .ok_or_else(|| block("Codex did not return a resumable clarification session"))?;
        let marker = j.notice(format!("**Clarification required**\n\n{}\n\nPlease reply in this thread as the issue assignee.", self.clean(question)));
        j.clarification = Some(Clarification {
            role,
            session,
            author: j.issue.assignee.clone(),
            marker,
            question: self.clean(question),
            comment_id: None,
            answer: None,
        });
        j.completed = None;
        j.attempt = None;
        j.phase = WaitingForHuman;
        j.stage = "waiting for threaded reply".into();
        self.flush(j, r).await?;
        self.git.stop(&j.work).await?;
        Ok(())
    }

    async fn poll_reply(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        let question = j
            .clarification
            .as_mut()
            .ok_or_else(|| block("missing pending clarification"))?;
        if question.author.as_ref() != j.issue.assignee.as_ref() {
            question.author.clone_from(&j.issue.assignee);
        }
        let (Some(parent), Some(author)) = (&question.comment_id, &question.author) else {
            return Ok(());
        };
        if let Some(answer) = self.tracker.reply(&j.issue.id, parent, author).await? {
            let current = self
                .tracker
                .issue(&j.issue.id)
                .await?
                .ok_or(Fault::Changed)?;
            if current.assignee.as_ref() != Some(author)
                || !self.scoped(&current, r)
                || current.state != j.issue.state
                || spec(&current) != spec(&j.issue)
            {
                return Err(Fault::Changed.into());
            }
            question.answer = Some(answer);
            j.phase = match question.role {
                Role::Developer => Developing,
                Role::Reviewer => Reviewing,
            };
            j.desired = Some(
                if question.role == Role::Developer {
                    &s.dev
                } else {
                    &s.review
                }
                .clone(),
            );
            j.stage = "clarification answered".into();
            self.flush(j, r).await?;
        }
        Ok(())
    }

    async fn develop(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        if j.round >= self.cfg.workflow.max_review_rounds {
            return Err(block("review limit reached"));
        }
        if j.interrupted && !self.git.isolated() {
            return Err(block(
                "interrupted developer; retained workspace requires inspection",
            ));
        }
        if let Some(pr) = j.pr.clone()
            && Some(&pr.head) != j.published_head.as_ref()
        {
            if j.epoch == 0 || j.published_head.is_none() {
                return Err(block("unexpected edit to the published branch"));
            }
            self.provision(j).await?;
            let current = self.git.candidate(r, &j.work, false).await?;
            if current.head != pr.head || current.base != pr.base {
                return Err(block(
                    "synchronize the worker branch with the recorded PR before requeue",
                ));
            }
            self.git.accept_remote(r, &j.work, &current.head).await?;
            j.published_head = Some(current.head.clone());
            j.head = Some(current.head);
            j.base = Some(current.base);
            j.merge_base = Some(current.merge_base);
            j.evidence = None;
            j.phase = Reviewing;
            j.desired = Some(s.review.clone());
            return self.flush(j, r).await;
        }
        self.provision(j).await?;
        self.git.prepare(r, &j.work).await?;
        let run = self.execute(j, r, None).await?;
        let dev = output::development(run.output)?;
        match dev.status {
            Status::NeedsInput => {
                return self
                    .ask(j, r, Role::Developer, run.session, &dev.human_questions[0])
                    .await;
            }
            Status::Failed => return Err(block(self.clean(&dev.summary))),
            Status::Candidate => {}
        }
        let candidate = self.git.candidate(r, &j.work, true).await?;
        if j.pr.as_ref().is_some_and(|pr| pr.head == candidate.head) {
            return Err(block("rework produced no new commit"));
        }
        if let Some(evidence) = &mut j.evidence {
            for (id, status) in &mut evidence.findings {
                if status == "open" {
                    *status = match (dev.addressed.contains(id), dev.disputed.contains(id)) {
                        (true, false) => "addressed",
                        (false, true) => "disputed",
                        _ => return Err(block("missing or contradictory finding disposition")),
                    }
                    .into();
                }
            }
        }
        if j.feedback.is_some() {
            j.notice(format!(
                "**Rework completed**\n\n{}\n\nVerification: {}",
                dev.summary, dev.tests
            ));
        }
        j.dev = Some(dev);
        j.completed = None;
        j.attempt = None;
        j.clarification = None;
        j.head = Some(candidate.head);
        j.base = Some(candidate.base);
        j.merge_base = Some(candidate.merge_base);
        j.phase = Reviewing;
        j.stage = "candidate prepared".into();
        j.desired = Some(s.review.clone());
        self.flush(j, r).await
    }

    async fn review(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        if j.round >= self.cfg.workflow.max_review_rounds {
            return Err(block("review limit reached"));
        }
        self.provision(j).await?;
        let candidate = self.git.candidate(r, &j.work, false).await?;
        if j.head.as_ref() != Some(&candidate.head) {
            return Err(block("candidate changed before independent review"));
        }
        if j.base.as_ref() != Some(&candidate.base) {
            self.abandon_attempt(j).await?;
            j.completed = None;
            j.clarification = None;
            j.base = Some(candidate.base.clone());
            j.merge_base = Some(candidate.merge_base.clone());
        }
        let run = self.execute(j, r, Some(&candidate)).await?;
        let review = output::review(run.output, &candidate.head, &candidate.base)?;
        let after = self.git.candidate(r, &j.work, false).await?;
        if after.head != candidate.head {
            return Err(block("candidate changed during independent review"));
        }
        if after.base != candidate.base {
            j.completed = None;
            j.attempt = None;
            j.clarification = None;
            j.base = Some(after.base);
            j.merge_base = Some(after.merge_base);
            return Ok(());
        }
        if review.verdict == Verdict::NeedsInput {
            return self
                .ask(j, r, Role::Reviewer, run.session, &review.summary)
                .await;
        }
        j.completed = None;
        j.attempt = None;
        j.clarification = None;
        j.round += 1;
        let mut details = String::new();
        let findings = review
            .findings
            .iter()
            .enumerate()
            .map(|(index, finding)| {
                let id = if j.epoch == 0 {
                    format!("F{}-{}", j.round, index + 1)
                } else {
                    format!("E{}-F{}-{}", j.epoch, j.round, index + 1)
                };
                details.push_str(&format!(
                    "\n\n**{id} · {:?} · {}**\n{}:{}–{}\n\n{}\n\n{}\n\nRequested change: {}",
                    finding.severity,
                    finding.title,
                    finding.path,
                    finding.line_start,
                    finding.line_end,
                    finding.evidence,
                    finding.impact,
                    finding.requested_change
                ));
                (
                    id,
                    if finding.severity == Severity::Advisory {
                        "advisory"
                    } else {
                        "open"
                    }
                    .into(),
                )
            })
            .collect();
        let verdict = review.verdict.clone();
        let summary = review.summary.clone();
        j.evidence = Some(Evidence {
            id: Uuid::new_v4().to_string(),
            round: j.round,
            at: now(),
            provider: Provider::Codex,
            review,
            findings,
            specification: spec(&j.issue),
        });
        let marker = j.notice(format!(
            "**Independent review {} · {verdict:?}**\n\nCandidate `{}`\n\n{summary}{details}",
            j.round, candidate.head
        ));
        match verdict {
            Verdict::Approved => {
                if j.pr
                    .as_ref()
                    .is_some_and(|pr| pr.head == candidate.head && pr.base == candidate.base)
                {
                    j.phase = AwaitingCI;
                    j.since = now();
                    j.stage = "required checks".into();
                } else {
                    j.phase = Publishing;
                    j.stage = "review approved".into();
                }
            }
            Verdict::ChangesRequested if j.round < self.cfg.workflow.max_review_rounds => {
                j.feedback = Some(marker);
                j.rework();
                j.desired = Some(s.dev.clone());
            }
            Verdict::ChangesRequested | Verdict::Blocked => {
                j.phase = Blocked;
                j.reason = Some("review blocked or review budget exhausted".into());
                j.desired = Some(s.blocked.clone());
            }
            Verdict::NeedsInput => unreachable!(),
        }
        self.flush(j, r).await
    }

    async fn publish(&self, j: &mut Job, r: &Repo) -> Result<()> {
        self.provision(j).await?;
        let candidate = self.git.candidate(r, &j.work, false).await?;
        if j.head.as_ref() != Some(&candidate.head) {
            return Err(block("approved candidate changed before publication"));
        }
        if j.base.as_ref() != Some(&candidate.base) {
            j.evidence = None;
            j.phase = Reviewing;
            j.stage = "target advanced; review again".into();
            return Ok(());
        }
        let evidence = j
            .evidence
            .as_ref()
            .ok_or_else(|| block("review evidence unavailable"))?;
        if evidence.review.verdict != Verdict::Approved
            || evidence.review.head_sha != candidate.head
            || evidence.review.base_sha != candidate.base
            || evidence.specification != spec(&j.issue)
        {
            return Err(block("approval does not match the current candidate"));
        }
        self.fresh(j, r).await?;
        if let Some(pr) = self.observe(j, r).await?
            && (pr.closed
                || pr.merged
                || pr.head != candidate.head && j.published_head.as_ref() != Some(&pr.head))
        {
            return Err(block("recorded PR changed before publication"));
        }
        j.stage = "push".into();
        self.store.save(j).await?;
        self.git.push(r, &j.work, &candidate.head).await?;
        j.stage = "publish PR".into();
        self.store.save(j).await?;
        self.fresh(j, r).await?;
        let title: String = self
            .clean(&format!("{} {}", j.issue.identifier, j.issue.title))
            .chars()
            .take(240)
            .collect();
        let dev = j
            .dev
            .as_ref()
            .ok_or_else(|| block("developer evidence unavailable"))?;
        let body = self.clean(&format!(
            "{}\n\n{}\n\nVerification\n{}",
            j.issue.identifier, dev.summary, dev.tests
        ));
        let pr = self.forge.publish(r, &j.work.branch, &title, &body).await?;
        if j.pr.as_ref().is_some_and(|known| known.number != pr.number) || pr.head != candidate.head
        {
            return Err(block("PR does not match the approved candidate"));
        }
        j.published_head = Some(pr.head.clone());
        j.pr = Some(pr);
        j.phase = AwaitingCI;
        j.since = now();
        j.stage = "required checks".into();
        self.flush(j, r).await?;
        Ok(())
    }

    async fn gate(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        self.git.stop(&j.work).await?;
        let pr = j.pr.clone().ok_or_else(|| block("PR unavailable"))?;
        if Some(&pr.head) != j.head.as_ref() {
            return Err(block("PR head changed outside Looma"));
        }
        if Some(&pr.base) != j.base.as_ref() {
            j.phase = Reviewing;
            j.stage = "target advanced; review again".into();
            j.evidence = None;
            return Ok(());
        }
        if let Checks::Behind(reason) = &pr.checks {
            return Err(block(reason.clone()));
        }
        if pr.mergeable == Some(false) {
            return Err(block("resolve merge conflicts before retrying"));
        }
        if let Checks::Failed(names) = &pr.checks {
            if j.ci_rounds >= self.cfg.workflow.max_ci_rework_rounds {
                return Err(block("CI rework limit reached"));
            }
            j.ci_rounds += 1;
            j.rework();
            j.feedback = Some(j.notice(format!(
                "**CI failure**\n\n{} failed on `{}`. [Check details]({}/checks).",
                names.join(", "),
                pr.head,
                pr.url
            )));
            j.desired = Some(s.dev.clone());
            return self.flush(j, r).await;
        }
        if pr.checks != Checks::Passed || pr.mergeable != Some(true) {
            if j.phase == ReadyForHuman {
                j.phase = AwaitingCI;
                j.since = now();
            } else if now() - j.since >= self.cfg.workflow.ci_timeout_seconds as i64 {
                return Err(block("required checks or mergeability unavailable"));
            }
            return Ok(());
        }
        if !j.approved(&pr) {
            return Err(block("current PR lacks matching independent approval"));
        }
        let ready_key = format!("{}:{}", pr.head, pr.base);
        if !j.ready.contains(&ready_key) {
            j.notice(format!("**PR ready for human review**\n\n{}\n\nReviewed `{}` against `{}`. Required checks passed: {}.", pr.url, pr.head, pr.base, r.required_checks.join(", ")));
            j.ready.push(ready_key);
        }
        j.phase = ReadyForHuman;
        j.stage = "human review and merge".into();
        self.flush(j, r).await
    }
}
