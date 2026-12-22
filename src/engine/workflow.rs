use super::{
    events::{STOPPED, Wake},
    tracker::Comment,
    *,
};

fn block(reason: impl Into<String>) -> anyhow::Error {
    Fault::Block(reason.into()).into()
}

impl Engine {
    pub(super) async fn park(&self, j: &Job) -> Result<()> {
        if let Some(id) = &j.work.sandbox {
            self.runner.close(id).await;
        }
        Ok(self.git.stop(&j.work).await?)
    }

    async fn observe(&self, j: &Job, r: &Repo) -> Result<Option<Pr>> {
        if j.pr.is_none() && !j.published_attempt {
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

    pub(super) async fn flush(&self, j: &mut Job, r: &Repo) -> Result<()> {
        if j.pending.is_none() && j.desired.is_none() {
            return Ok(());
        }
        self.store.save(j).await?;
        self.live(j, r).await?;
        if j.phase == ReadyForHuman
            && j.pending.is_some()
            && !j.pr.as_ref().is_some_and(|pr| j.approved(pr))
        {
            j.last_ready = None;
            j.pending = None;
            j.phase = AwaitingCI;
            j.since = now();
            return self.store.save(j).await;
        }
        if let Some(notice) = &j.pending {
            let id = self
                .tracker
                .comment(&j.issue.id, &notice.marker, &self.clean(&notice.body))
                .await?;
            if let Some(question) = &mut j.clarification
                && question.marker == notice.marker
            {
                question.comment_id = Some(id);
            }
            j.pending = None;
        }
        if let Some(target) = j.desired.clone() {
            if target != j.issue.state {
                self.tracker
                    .transition(&j.issue.id, &j.issue.state, &target)
                    .await?;
                j.issue.state = target;
            }
            j.desired = None;
        }
        self.store.save(j).await
    }

    pub(super) async fn step(
        &self,
        j: &mut Job,
        r: &Repo,
        s: &States,
        wake: Option<&Wake>,
    ) -> Result<()> {
        let stopped = self.signals.lock().unwrap().stopped.contains(&j.issue.id);
        let issue = if wake.is_some() && !stopped {
            self.tracker.issue(&j.issue.id).await?
        } else {
            Some(j.issue.clone())
        };
        let missing = issue.is_none();
        let issue = issue.unwrap_or_else(|| j.issue.clone());
        if j.target != r.base_branch || j.remote != r.github_repo {
            return Err(block("repository mapping changed"));
        }
        let changed = issue.state != j.issue.state && j.desired.as_ref() != Some(&issue.state);
        let material = spec(&j.issue) != spec(&issue);
        let delegated = !missing && self.scoped(&issue, r);
        let inactive = stopped || !delegated || s.terminal.contains(&issue.state);
        j.issue = issue;
        if inactive && !matches!(j.phase, Merged | Cancelled) {
            self.park(j).await?;
            j.phase = Cancelled;
            j.attempt = None;
            j.pending = None;
            j.desired = None;
            if stopped {
                self.store.save(j).await?;
                self.tracker.activity(&j.issue.id, STOPPED).await;
            }
        }
        if j.phase == Blocked && !changed && (j.pending.is_some() || j.desired.is_some()) {
            return self.flush(j, r).await;
        }
        let observed = if j.phase == Merged {
            None
        } else {
            match self.observe(j, r).await {
                Err(error) if matches!(j.phase, Blocked | Cancelled) && !changed => {
                    tracing::debug!(error = %error, "PR observation deferred");
                    None
                }
                observed => observed?,
            }
        };
        if let Some(pr) = observed {
            let merged = pr.merged;
            if j.phase == Publishing && j.head.as_ref() == Some(&pr.head) {
                j.published_head = Some(pr.head.clone());
            }
            j.pr = Some(pr);
            if merged {
                if j.phase != ReadyForHuman || material {
                    j.reason = Some("merged before automated gates were confirmed".into());
                }
                j.phase = Merged;
                j.merged_at = Some(now());
                j.pending = None;
                j.desired = None;
                j.clarification = None;
                self.store.save(j).await?;
                self.wake_dependents(&j.issue.id).await?;
            } else if j.pr.as_ref().is_some_and(|pr| pr.closed)
                && !matches!(j.phase, Cancelled | Blocked)
            {
                return Err(block(
                    "PR closed without merge; reopen it before requeueing",
                ));
            }
        }
        if j.phase == Merged {
            if j.issue.state == s.terminal[0] {
                if let Some(id) = &j.work.sandbox {
                    self.runner.close(id).await;
                }
                self.git.cleanup(r, &j.work, &self.deployment).await?;
                j.cleaned = true;
            } else if delegated && j.issue.state != s.terminal[1] {
                j.desired = Some(s.terminal[0].clone());
                self.flush(j, r).await?;
            }
            return Ok(());
        }
        if inactive || j.phase == Cancelled && wake.is_none() {
            return Ok(());
        }
        if j.issue.state == s.blocked {
            if j.phase != Blocked {
                self.park(j).await?;
                j.phase = Blocked;
                j.attempt = None;
                j.pending = None;
                j.desired = None;
            }
            return Ok(());
        }
        let requeue = (changed && j.issue.state == s.todo)
            || (changed
                && j.issue.state == s.dev
                && matches!(j.phase, ReadyForHuman | AwaitingCI | Reviewing | Blocked));
        if j.phase == Cancelled && !material && !requeue && j.clarification.is_some() {
            j.phase = WaitingForHuman;
        } else if j.phase == Cancelled || requeue || material {
            if j.attempt.is_some() {
                self.park(j).await?;
            }
            j.rework();
            j.round = 0;
            j.ci_rounds = 0;
            j.external_rework = requeue || material;
            if material {
                j.feedback = None;
                j.findings.clear();
            }
            if j.pending
                .as_ref()
                .is_some_and(|n| Some(&n.body) != j.feedback.as_ref())
            {
                j.pending = None;
            }
            j.desired = Some(s.dev.clone());
            self.store.save(j).await?;
        }
        if ![&s.todo, &s.dev, &s.review].contains(&&j.issue.state)
            || !self.eligible(&j.issue, r).await?
        {
            self.park(j).await?;
            j.attempt = None;
            return Ok(());
        }
        if j.phase == Blocked {
            return Ok(());
        }

        let first_comments = if j.phase == Claimed {
            if j.issue.state != s.todo {
                return Err(Fault::Changed.into());
            }
            let comments = self.conversation(&j.issue.id).await?;
            j.phase = Developing;
            j.desired = Some(s.dev.clone());
            Some(comments)
        } else {
            None
        };
        if wake.is_some_and(|wake| !wake.comments.is_empty())
            && matches!(
                j.phase,
                Developing | Reviewing | Publishing | AwaitingCI | ReadyForHuman
            )
        {
            if j.attempt.take().is_some() {
                self.park(j).await?;
            }
            if j.phase == ReadyForHuman {
                j.pending = None;
            }
            j.rework();
            j.external_rework = true;
            j.round = 0;
            j.findings.clear();
            j.desired = Some(s.dev.clone());
        }
        self.flush(j, r).await?;
        match j.phase {
            WaitingForHuman => self.resume_reply(j, r, s, wake).await,
            Developing => self.develop(j, r, first_comments).await,
            Reviewing => self.review(j, r, s).await,
            Publishing => self.publish(j, r, s).await,
            AwaitingCI | ReadyForHuman => self.gate(j, r, s).await,
            _ => Ok(()),
        }
    }

    async fn provision(&self, j: &mut Job, r: &Repo) -> Result<()> {
        if !j.app_server && (j.attempt.is_some() || j.session.is_some()) {
            self.park(j).await?;
            j.attempt = None;
            j.session = None;
            if let Some(question) = &j.clarification
                && let Some(answer) = &question.answer
                && !j
                    .answers
                    .iter()
                    .any(|item| item.question == question.question)
            {
                j.answers.push(job::Answer {
                    question: question.question.clone(),
                    reply_id: Some(answer.id.clone()),
                });
            }
            self.store.save(j).await?;
        }
        let new = j.work.sandbox.is_none();
        self.git.provision(r, &mut j.work, &self.deployment).await?;
        if new {
            self.store.save(j).await?;
        }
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
        let question = self.clean(question);
        if j.answers
            .iter()
            .any(|answer| answer.question.trim().eq_ignore_ascii_case(question.trim()))
        {
            return Err(block(
                "Codex could not proceed using a recorded clarification answer",
            ));
        }
        let session = session
            .ok_or_else(|| block("Codex did not return a resumable clarification session"))?;
        let marker = j.notice(format!("**Clarification required**\n\n{}\n\nPlease reply in this thread as the issue assignee.", question));
        j.clarification = Some(Clarification {
            role,
            session,
            marker,
            question,
            comment_id: None,
            answer: None,
        });
        j.attempt = None;
        j.phase = WaitingForHuman;
        self.flush(j, r).await?;
        self.tracker
            .activity(
                &j.issue.id,
                ActivityContent::Thought {
                    body: "Waiting for a reply to the clarification comment on this issue.",
                },
            )
            .await;
        Ok(())
    }

    async fn resume_reply(
        &self,
        j: &mut Job,
        r: &Repo,
        s: &States,
        wake: Option<&Wake>,
    ) -> Result<()> {
        let question = j
            .clarification
            .as_ref()
            .ok_or_else(|| block("missing pending clarification"))?;
        let (Some(parent), Some(author)) = (&question.comment_id, &j.issue.assignee) else {
            return Ok(());
        };
        if wake.is_some_and(|wake| {
            wake.comments
                .contains(&(Some(parent.clone()), author.clone()))
        }) && let Some(answer) = self.tracker.reply(&j.issue.id, parent, author).await?
        {
            let current = self.live(j, r).await?;
            if current.assignee.as_ref() != Some(author) {
                return Err(Fault::Changed.into());
            }
            let (phase, desired) = match question.role {
                Role::Developer => (Developing, Some(s.dev.clone())),
                Role::Reviewer => (Reviewing, None),
            };
            let role = question.role;
            let thread = question.session.clone();
            j.answers.push(job::Answer {
                question: question.question.clone(),
                reply_id: Some(answer.id.clone()),
            });
            j.clarification = Some(Clarification {
                answer: Some(answer),
                ..question.clone()
            });
            *j.thread(role) = Some(thread);
            j.phase = phase;
            j.desired = desired;
            self.flush(j, r).await?;
        }
        Ok(())
    }

    async fn develop(&self, j: &mut Job, r: &Repo, comments: Option<Vec<Comment>>) -> Result<()> {
        if j.round >= self.cfg.workflow.max_review_rounds && !j.external_rework {
            return Err(block("review limit reached"));
        }
        if let Some(pr) =
            j.pr.clone()
                .filter(|pr| Some(&pr.head) != j.published_head.as_ref())
        {
            if j.published_head.is_none() {
                return Err(block("unexpected edit to the published branch"));
            }
            self.provision(j, r).await?;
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
            j.approved_spec = None;
            j.phase = Reviewing;
            return Ok(());
        }
        if self.codex_paused().await? {
            return Ok(());
        }
        self.provision(j, r).await?;
        self.git.prepare(r, &j.work).await?;
        let run = self.execute(j, r, None, comments).await?;
        let mut dev = types::development(&run.output)?;
        dev.redact(|value| self.clean(value));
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
        if !j.external_rework && j.pr.as_ref().is_some_and(|pr| pr.head == candidate.head) {
            return Err(block("rework produced no new commit"));
        }
        j.approved_spec = None;
        j.external_rework = false;
        j.dev = Some(dev);
        j.attempt = None;
        j.clarification = None;
        j.head = Some(candidate.head);
        j.base = Some(candidate.base);
        j.phase = Reviewing;
        Ok(())
    }

    async fn review(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        if self.codex_paused().await? {
            return Ok(());
        }
        if j.round >= self.cfg.workflow.max_review_rounds {
            return Err(block("review limit reached"));
        }
        self.provision(j, r).await?;
        let candidate = self.git.candidate(r, &j.work, false).await?;
        if j.head.as_ref() != Some(&candidate.head) {
            return Err(block("candidate changed before independent review"));
        }
        if j.base.as_ref() != Some(&candidate.base) {
            if j.attempt.take().is_some() {
                self.park(j).await?;
                self.provision(j, r).await?;
            }
            j.clarification = None;
            j.base = Some(candidate.base.clone());
        }
        let run = self.execute(j, r, Some(&candidate), None).await?;
        let mut review = types::review(&run.output, &candidate.head, &candidate.base)?;
        review.redact(|value| self.clean(value));
        let after = self.git.candidate(r, &j.work, false).await?;
        if after.head != candidate.head {
            return Err(block("candidate changed during independent review"));
        }
        if after.base != candidate.base {
            j.attempt = None;
            j.clarification = None;
            j.base = Some(after.base);
            return Ok(());
        }
        if review.verdict == Verdict::NeedsInput {
            return self
                .ask(j, r, Role::Reviewer, run.session, &review.summary)
                .await;
        }
        j.attempt = None;
        j.clarification = None;
        j.round += 1;
        let mut details = review.summary;
        let mut seen = HashSet::new();
        for (index, finding) in review.findings.iter_mut().enumerate() {
            let id = finding
                .id
                .take()
                .filter(|id| j.findings.iter().any(|old| old.id.as_ref() == Some(id)))
                .filter(|id| !seen.contains(id))
                .unwrap_or_else(|| format!("F{}-{}", j.round, index + 1));
            seen.insert(id.clone());
            finding.id = Some(id.clone());
            use std::fmt::Write;
            let _ = write!(
                details,
                "\n\n**{} · {:?} · {}**\n{}:{}–{}\n\n{}\n\n{}\n\nRequested change: {}",
                id,
                finding.severity,
                finding.title,
                finding.path,
                finding.line_start,
                finding.line_end,
                finding.evidence,
                finding.impact,
                finding.requested_change
            );
        }
        j.findings = review.findings;
        let verdict = review.verdict;
        j.notice(format!(
            "**Independent review {} · {verdict:?}**\n\nCandidate `{}`\n\n{details}",
            j.round, candidate.head
        ));
        match verdict {
            Verdict::Approved => {
                j.approved_spec = Some(spec(&j.issue));
                j.last_ready = None;
                if j.pr
                    .as_ref()
                    .is_some_and(|pr| pr.head == candidate.head && pr.base == candidate.base)
                {
                    j.phase = AwaitingCI;
                    j.since = now();
                    j.desired = Some(s.review.clone());
                } else {
                    j.phase = Publishing;
                }
            }
            Verdict::ChangesRequested if j.round < self.cfg.workflow.max_review_rounds => {
                j.feedback = j.pending.as_ref().map(|notice| notice.body.clone());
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
        self.flush(j, r).await?;
        if j.phase == Blocked {
            self.tracker.activity(&j.issue.id, ActivityContent::Error {
                body: "Independent review blocked the change. See the issue comment for details.",
            }).await;
            self.park(j).await?;
        }
        Ok(())
    }

    async fn publish(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        self.provision(j, r).await?;
        let candidate = self.git.candidate(r, &j.work, false).await?;
        if j.head.as_ref() != Some(&candidate.head) {
            return Err(block("approved candidate changed before publication"));
        }
        if j.base.as_ref() != Some(&candidate.base) {
            j.approved_spec = None;
            j.phase = Reviewing;
            return Ok(());
        }
        if j.approved_spec.as_deref() != Some(&spec(&j.issue)) {
            return Err(block("approval does not match the current issue"));
        }
        self.live(j, r).await?;
        if let Some(pr) = &j.pr
            && (pr.closed
                || pr.merged
                || pr.head != candidate.head && j.published_head.as_ref() != Some(&pr.head))
        {
            return Err(block("recorded PR changed before publication"));
        }
        j.published_attempt = true;
        self.store.save(j).await?;
        self.git
            .push(r, &j.work, &candidate.head, j.published_head.as_deref())
            .await?;
        self.live(j, r).await?;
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
        j.desired = Some(s.review.clone());
        self.flush(j, r).await?;
        Ok(())
    }

    async fn gate(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        let pr = j.pr.clone().ok_or_else(|| block("PR unavailable"))?;
        if Some(&pr.head) != j.head.as_ref() {
            return Err(block("PR head changed outside Looma"));
        }
        if Some(&pr.base) != j.base.as_ref() {
            j.phase = Reviewing;
            j.approved_spec = None;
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
            j.notice(format!(
                "**CI failure**\n\n{} failed on `{}`. [Check details]({}/checks).",
                names.join(", "),
                pr.head,
                pr.url
            ));
            j.feedback = j.pending.as_ref().map(|notice| notice.body.clone());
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
        let ready_key = (pr.head.clone(), pr.base.clone());
        let newly_ready = j.last_ready.as_ref() != Some(&ready_key);
        if newly_ready {
            j.notice(format!("**PR ready for human review**\n\n{}\n\nReviewed `{}` against `{}`. Required checks passed: {}.", pr.url, pr.head, pr.base, r.required_checks.join(", ")));
            j.last_ready = Some(ready_key);
        }
        j.phase = ReadyForHuman;
        self.flush(j, r).await?;
        if newly_ready {
            self.tracker.activity(&j.issue.id, ActivityContent::Response {
                body: "Implementation, independent review and CI passed. The pull request is linked on the issue.",
            }).await;
        }
        Ok(())
    }
}
