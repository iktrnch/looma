use super::{events::STOPPED, tracker::Comment, *};

fn block(reason: impl Into<String>) -> anyhow::Error {
    Fault::Block(reason.into()).into()
}

impl Engine {
    pub(super) async fn park(&self, j: &Job) -> Result<()> {
        if let Some(id) = &j.work.sandbox {
            info!(issue = %j.issue.identifier, sandbox = %id, "Parking sandbox");
            self.runner.close(id).await;
        }
        Ok(self.git.stop(&j.work, &self.deployment).await?)
    }

    pub(super) async fn flush(&self, j: &mut Job, r: &Repo) -> Result<()> {
        if j.pending.is_none() && j.desired.is_none() {
            return Ok(());
        }
        self.store.save(j).await?;
        if matches!(j.phase, Blocked | Cancelled) {
            self.park(j).await?;
        }
        // Cancellation can be reported even after Looma loses delegation.
        if j.phase != Cancelled {
            self.live(j, r).await?;
        }
        if j.phase == ReadyForHuman
            && j.pending.is_some()
            && !j.pr.as_ref().is_some_and(|pr| !pr.draft && j.approved(pr))
        {
            j.last_ready = None;
            j.pending = None;
            j.await_ci();
            return self.store.save(j).await;
        }
        if let Some(notice) = &j.pending
            && j.phase != Cancelled
        {
            let id = self
                .tracker
                .comment(&j.issue.id, &notice.marker, &self.clean(&notice.body))
                .await?;
            if let Some(question) = &mut j.clarification
                && question.marker == notice.marker
            {
                question.comment_id = Some(id);
            }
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
        if j.pending.is_some() {
            if j.phase == ReadyForHuman {
                self.park(j).await?;
            }
            self.report_session(j).await?;
            j.pending = None;
        }
        self.store.save(j).await
    }

    pub(super) async fn step(
        &self,
        j: &mut Job,
        r: &Repo,
        s: &States,
        mut wake: Option<&mut Wake>,
    ) -> Result<()> {
        let session_created = wake.as_ref().is_some_and(|wake| wake.session_created);
        let stop_requested = self.signals.lock().unwrap().stopped.contains(&j.issue.id);
        let was_stopped = j.explicitly_stopped();
        let issue = if wake.is_some() && (!stop_requested || was_stopped || j.phase == Merged) {
            self.tracker.issue(&j.issue.id).await?
        } else {
            Some(j.issue.clone())
        };
        let missing = issue.is_none();
        let issue = issue.unwrap_or_else(|| j.issue.clone());
        let mapping_changed = j.target != r.base_branch || j.remote != r.github_repo;
        if mapping_changed && j.phase == Merged {
            return Err(block("repository mapping changed"));
        }
        let changed = issue.state != j.issue.state && j.desired.as_ref() != Some(&issue.state);
        let material = spec(&j.issue) != spec(&issue);
        let delegated = !missing && self.scoped(&issue, r);
        let requeue_stopped = was_stopped
            && !stop_requested
            && !mapping_changed
            && delegated
            && issue.state == s.todo
            && wake.as_ref().is_some_and(|wake| wake.requeue);
        let stopped = stop_requested || was_stopped && !requeue_stopped;
        let inactive =
            stopped || !delegated || !s.actionable(&issue.state) && issue.state != s.blocked;
        j.issue = issue;
        if j.phase != Merged && (stop_requested && !was_stopped || inactive && j.phase != Cancelled)
        {
            j.phase = Cancelled;
            j.stopped = stopped;
            j.attempt = None;
            j.desired = None;
            let reason = if stopped {
                STOPPED
            } else if !delegated {
                "Work stopped because delegation was removed or the issue left the repository scope."
            } else {
                "Work stopped because the issue left Looma’s active workflow."
            };
            j.reason = Some(reason.into());
            j.notice(reason.into());
            self.store.save(j).await?;
            info!(issue = %j.issue.identifier, reason, "Issue cancelled");
        }
        let retry = session_created
            && j.phase == Blocked
            && j.reason.as_deref() == Some("rework produced no new commit");
        let observed =
            if mapping_changed || j.phase == Merged || j.pr.is_none() && !j.published_attempt {
                None
            } else {
                let known = j.pr.as_ref().map(|pr| pr.number);
                match self.git.observe_pull_request(r, &j.work, known).await {
                    Err(error) if matches!(j.phase, Blocked | Cancelled) && !changed && !retry => {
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
                info!(issue = %j.issue.identifier, pr = j.pr.as_ref().map(|pr| pr.number), "Pull request merged");
                j.phase = Merged;
                j.merged_at = Some(now());
                j.pending = None;
                j.desired = None;
                j.clarification = None;
                j.github_pending.clear();
                if delegated && j.issue.state != s.terminal[1] {
                    j.notice("The pull request was merged.".into());
                }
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
            let completing_session = j.pending.is_some();
            if delegated && j.issue.state != s.terminal[1] {
                if j.issue.state != s.terminal[0] {
                    j.desired = Some(s.terminal[0].clone());
                }
                self.flush(j, r).await?;
            }
            if j.issue.state == s.terminal[0] {
                if let Some(id) = &j.work.sandbox {
                    self.runner.close(id).await;
                }
                self.git.cleanup(r, &j.work, &self.deployment).await?;
                info!(issue = %j.issue.identifier, sandbox = ?j.work.sandbox, "Merged issue workspace removed");
                j.cleaned = true;
            }
            if session_created && !completing_session {
                self.report_session(j).await?;
            }
            return Ok(());
        }
        if j.phase == Cancelled {
            if !inactive && wake.is_some() && !was_stopped {
                j.pending = None;
            } else if j.pending.is_some() {
                self.flush(j, r).await?;
            } else if inactive && session_created {
                self.report_session(j).await?;
            }
        }
        if inactive || j.phase == Cancelled && wake.is_none() {
            return Ok(());
        }
        if j.phase == Blocked
            && (!changed && !retry || mapping_changed)
            && (j.pending.is_some() || j.desired.is_some())
        {
            return self.flush(j, r).await;
        }
        if mapping_changed {
            return if j.phase == Blocked {
                Ok(())
            } else {
                Err(block("repository mapping changed"))
            };
        }
        let remote_changed = j.pr.as_ref().is_some_and(|pr| {
            !pr.closed
                && j.published_head
                    .as_ref()
                    .is_some_and(|head| head != &pr.head)
        });
        if j.issue.state == s.blocked && !retry && !remote_changed {
            if j.phase != Blocked {
                self.park(j).await?;
                j.phase = Blocked;
                j.reason = None;
                j.attempt = None;
                j.pending = None;
                j.desired = None;
                self.report_session(j).await?;
            } else if session_created {
                self.report_session(j).await?;
            }
            return Ok(());
        }
        let requeue = requeue_stopped
            || retry
            || (changed && j.issue.state == s.todo)
            || (changed
                && j.issue.state == s.dev
                && matches!(
                    j.phase,
                    ReadyForHuman | AwaitingCI | Reviewing | Publishing | Blocked
                ));
        if j.phase == Cancelled && !material && !requeue && j.clarification.is_some() {
            j.phase = WaitingForHuman;
        } else if j.phase == Cancelled || requeue || material {
            let reason = if material {
                "issue specification changed"
            } else if requeue {
                "issue requeued"
            } else {
                "delegation restored"
            };
            info!(issue = %j.issue.identifier, reason, "Development cycle started");
            if j.attempt.is_some() {
                self.park(j).await?;
            }
            j.rework();
            j.round = 0;
            j.ci_rounds = 0;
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
            if let Some(wake) = &mut wake {
                wake.requeue = false;
            }
        }
        if let Some(wake) = wake.as_mut().filter(|wake| !wake.comments.is_empty())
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
            j.round = 0;
            j.ci_rounds = 0;
            j.findings.clear();
            j.desired = Some(s.dev.clone());
            info!(issue = %j.issue.identifier, reason = "human feedback", "Development cycle started");
            self.store.save(j).await?;
            for (_, _, id) in std::mem::take(&mut wake.comments) {
                self.acknowledge_feedback(j, &id).await;
            }
        }
        if !matches!(j.phase, Blocked | Cancelled)
            && let Some(pr) = &j.pr
            && !pr.draft
            && !(matches!(j.phase, AwaitingCI | ReadyForHuman | WaitingForHuman) && j.approved(pr))
        {
            if j.phase == ReadyForHuman && j.issue.state == s.review {
                j.desired = Some(s.dev.clone());
            }
            self.store.save(j).await?;
            self.live(j, r).await?;
            self.git.set_draft(r, &j.work, pr, true).await?;
            j.pr.as_mut().unwrap().draft = true;
        }
        if !self.eligible(&j.issue, r).await? {
            info!(issue = %j.issue.identifier, "Issue waiting for dependencies");
            self.park(j).await?;
            j.attempt = None;
            self.progress_action(&j.issue.id, "Waiting for dependencies", &j.issue.identifier)
                .await;
            return Ok(());
        }
        if remote_changed && j.phase != WaitingForHuman {
            let pr = j.pr.clone().unwrap();
            self.live(j, r).await?;
            j.approved_spec = None;
            j.pending_review = None;
            self.store.save(j).await?;
            if !pr.draft {
                self.git.set_draft(r, &j.work, &pr, true).await?;
                j.pr.as_mut().unwrap().draft = true;
            }
            self.provision(j, r).await?;
            self.git
                .synchronize_candidate(r, &j.work, &pr, j.published_head.as_deref().unwrap())
                .await?;
            j.rework();
            j.round = 0;
            j.ci_rounds = 0;
            j.published_head = Some(pr.head.clone());
            j.head = Some(pr.head);
            j.base = Some(pr.base);
            j.await_ci();
            j.desired = Some(s.dev.clone());
        }
        if j.phase == Blocked {
            return Ok(());
        }
        if let (Some(wake), Some(pr)) = (wake.as_mut(), &j.pr)
            && !wake.github.is_empty()
        {
            let mut accepted = Vec::new();
            for mut message in wake
                .github
                .iter()
                .filter(|m| {
                    !j.github_handled.contains(&m.id)
                        && !j.github_pending.iter().any(|pending| pending.id == m.id)
                })
                .cloned()
            {
                if message.authorized {
                    accepted.push(message);
                    continue;
                }
                match self.git.authorize_message(r, pr.number, &mut message).await {
                    Ok(true) => accepted.push(message),
                    Ok(false) | Err(Fault::Block(_)) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            j.queue_github(accepted);
            self.store.save(j).await?;
            wake.github.clear();
        }
        let first_comments = if j.phase == Claimed {
            let comments = self.conversation(&j.issue.id).await?;
            j.phase = Developing;
            j.desired = Some(s.dev.clone());
            info!(issue = %j.issue.identifier, reason = "delegation", "Development cycle started");
            Some(comments)
        } else {
            None
        };
        let late_session = session_created && j.pending.is_none();
        self.flush(j, r).await?;
        if session_created
            && !late_session
            && let Some(wake) = &mut wake
        {
            wake.session_created = false;
        }
        if matches!(j.phase, Reviewing | AwaitingCI | ReadyForHuman)
            && j.pending_review.is_none()
            && (!j.github_pending.is_empty()
                || j.clarification
                    .as_ref()
                    .is_some_and(|q| q.discussion_phase.is_some() && q.answer.is_some()))
        {
            let phase = j.phase;
            self.develop(j, r, s, None).await?;
            if late_session && j.phase == phase {
                self.store.save(j).await?;
                self.report_session(j).await?;
            }
            if (j.phase == phase || j.phase == WaitingForHuman)
                && let Some(wake) = wake
            {
                wake.session_created = false;
            }
            return Ok(());
        }
        match j.phase {
            WaitingForHuman => {
                self.resume_reply(j, r, s, wake.as_deref_mut()).await?;
                if late_session && j.phase == WaitingForHuman {
                    self.report_session(j).await?;
                    if let Some(wake) = wake {
                        wake.session_created = false;
                    }
                }
                Ok(())
            }
            Developing => self.develop(j, r, s, first_comments).await,
            Reviewing => self.review(j, r, s).await,
            Publishing => self.publish(j, r).await,
            AwaitingCI | ReadyForHuman => self.gate(j, r, s, late_session).await,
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
        if new {
            self.progress_action(&j.issue.id, "Launching sandbox", &j.issue.identifier)
                .await;
        }
        self.git.provision(r, &mut j.work, &self.deployment).await?;
        if new {
            self.store.save(j).await?;
            info!(issue = %j.issue.identifier, sandbox = ?j.work.sandbox, "Sandbox ready");
            self.report_thought(&j.issue.id, "Sandbox ready.", true)
                .await;
        }
        Ok(())
    }

    async fn ask(
        &self,
        j: &mut Job,
        r: &Repo,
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
            role: Role::Developer,
            session,
            marker,
            question,
            comment_id: None,
            answer: None,
            discussion_phase: matches!(j.phase, Reviewing | AwaitingCI | ReadyForHuman)
                .then_some(j.phase),
        });
        j.attempt = None;
        j.phase = WaitingForHuman;
        info!(issue = %j.issue.identifier, "Awaiting clarification on the issue");
        self.flush(j, r).await
    }

    async fn resume_reply(
        &self,
        j: &mut Job,
        r: &Repo,
        s: &States,
        wake: Option<&mut Wake>,
    ) -> Result<()> {
        let question = j
            .clarification
            .as_ref()
            .ok_or_else(|| block("missing pending clarification"))?;
        let (Some(parent), Some(author)) = (&question.comment_id, &j.issue.assignee) else {
            return Ok(());
        };
        if let Some(wake) = wake
            && {
                wake.comments
                    .iter()
                    .any(|(thread, user, _)| thread.as_ref() == Some(parent) && user == author)
            }
            && let Some(answer) = self.tracker.reply(&j.issue.id, parent, author).await?
        {
            let current = self.live(j, r).await?;
            if current.assignee.as_ref() != Some(author) {
                return Err(Fault::Changed.into());
            }
            let role = question.role;
            let phase = question.discussion_phase.unwrap_or(Developing);
            let reply_id = answer.id.clone();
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
            if j.phase == Developing {
                j.desired = Some(s.dev.clone());
            }
            self.store.save(j).await?;
            wake.comments.clear();
            info!(issue = %j.issue.identifier, ?role, comment_id = %reply_id, "Clarification accepted");
            self.acknowledge_feedback(j, &reply_id).await;
            self.report_thought(
                &j.issue.id,
                "Clarification received. Resuming development.",
                false,
            )
            .await;
            self.flush(j, r).await?;
        }
        Ok(())
    }

    async fn acknowledge_feedback(&self, j: &Job, comment_id: &str) {
        info!(issue = %j.issue.identifier, message_id = comment_id, origin = "issue_comment", "Human input accepted");
        if let Err(error) = self.tracker.acknowledge_comment(comment_id).await {
            warn!(issue = %j.issue.identifier, comment_id, error = %self.clean(&error.to_string()), "Could not acknowledge human input");
        }
    }

    async fn develop(
        &self,
        j: &mut Job,
        r: &Repo,
        s: &States,
        comments: Option<Vec<Comment>>,
    ) -> Result<()> {
        let discussion = j.phase != Developing;
        if !discussion && j.round >= self.cfg.workflow.max_review_rounds {
            return Err(block("review limit reached"));
        }
        if self.codex_paused().await? {
            return Ok(());
        }
        self.provision(j, r).await?;
        info!(issue = %j.issue.identifier, sandbox = ?j.work.sandbox, "Preparing repository");
        self.progress_action(&j.issue.id, "Preparing repository", &r.key)
            .await;
        self.git.prepare(r, &j.work).await?;
        let run = self.execute(j, r, None, comments).await?;
        let mut dev = types::development(&run.output)?;
        dev.redact(|value| self.clean(value));
        if !j.github_pending.is_empty()
            && let Some(pr) = &j.pr
        {
            self.store.save(j).await?;
            for message in &j.github_pending {
                if j.github_handled.contains(&message.id) {
                    continue;
                }
                let reply = dev.pr_replies.iter().find(|reply| reply.id == message.id);
                let body = reply
                    .map(|r| r.body.as_str())
                    .filter(|body| !body.trim().is_empty());
                self.git
                    .respond_to_message(r, pr, message, body, reply.is_some_and(|r| r.actionable))
                    .await?;
                j.github_handled.insert(message.id.clone());
                self.store.save(j).await?;
            }
            j.github_pending.clear();
        }
        match dev.status {
            Status::NeedsInput => {
                return self.ask(j, r, run.session, &dev.human_questions[0]).await;
            }
            Status::Failed => return Err(block(self.clean(&dev.summary))),
            Status::Candidate => {}
        }
        let candidate = self.git.candidate(r, &j.work, true).await?;
        j.attempt = None;
        j.clarification = None;
        if discussion && j.head.as_ref() == Some(&candidate.head) {
            if j.phase == ReadyForHuman {
                self.park(j).await?;
            }
            return Ok(());
        }
        if discussion {
            j.rework();
            j.round = 0;
            j.ci_rounds = 0;
            j.desired = Some(s.dev.clone());
        }
        j.approved_spec = None;
        j.dev = Some(dev);
        j.head = Some(candidate.head);
        j.base = Some(candidate.base);
        if j.pr
            .as_ref()
            .is_some_and(|pr| j.head.as_ref() == Some(&pr.head))
        {
            j.await_ci();
        } else {
            j.phase = Publishing;
        }
        Ok(())
    }

    async fn review(&self, j: &mut Job, r: &Repo, s: &States) -> Result<()> {
        let Some(mut pr) = j.pr.clone() else {
            j.phase = Publishing;
            return Ok(());
        };
        // A saved review from the old workflow may still have an unpublished candidate.
        if j.head.as_ref() != Some(&pr.head) && j.published_head.as_ref() == Some(&pr.head) {
            j.phase = Publishing;
            return Ok(());
        }
        if !j.ci_passed(&pr) {
            j.await_ci();
            return Ok(());
        }
        if j.pending_review.is_none() {
            if self.codex_paused().await? {
                return Ok(());
            }
            if j.round >= self.cfg.workflow.max_review_rounds {
                return Err(block("review limit reached"));
            }
            self.provision(j, r).await?;
            let candidate = self.git.candidate(r, &j.work, false).await?;
            if candidate.head != pr.head {
                return Err(block("candidate changed before independent review"));
            }
            if candidate.base != pr.base
                || !self
                    .git
                    .observe_pull_request(r, &j.work, Some(pr.number))
                    .await?
                    .is_some_and(|current| current.draft && j.ci_passed(&current))
            {
                j.await_ci();
                return Ok(());
            }
            let run = self.execute(j, r, Some((&candidate, &pr)), None).await?;
            let mut review = types::review(&run.output, &candidate.head, &candidate.base)?;
            review.redact(|value| self.clean(value));
            let after = self.git.candidate(r, &j.work, false).await?;
            if after.head != candidate.head {
                return Err(block("candidate changed during independent review"));
            }
            if after.base != candidate.base {
                j.attempt = None;
                j.clarification = None;
                j.await_ci();
                return Ok(());
            }
            review.findings.sort_by_key(|finding| finding.severity);
            let mut seen = HashSet::new();
            for (index, finding) in review.findings.iter_mut().enumerate() {
                let id = finding
                    .id
                    .take()
                    .filter(|id| j.findings.iter().any(|old| old.id.as_ref() == Some(id)))
                    .filter(|id| !seen.contains(id))
                    .unwrap_or_else(|| format!("F{}-{}", j.round + 1, index + 1));
                seen.insert(id.clone());
                finding.id = Some(id);
            }
            j.attempt = None;
            j.clarification = None;
            j.pending_review = Some(job::PendingReview {
                marker: Uuid::new_v4().to_string(),
                review,
            });
            self.store.save(j).await?;
            pr = self
                .git
                .observe_pull_request(r, &j.work, Some(pr.number))
                .await?
                .ok_or_else(|| block("recorded PR unavailable"))?;
            j.pr = Some(pr.clone());
            if !j.ci_passed(&pr) || !pr.draft {
                j.await_ci();
                return Ok(());
            }
        }
        let pending = j.pending_review.as_ref().unwrap();
        self.live(j, r).await?;
        self.git
            .submit_review(r, &j.work, &pr, &pending.marker, &pending.review)
            .await?;
        let review = j.pending_review.take().unwrap().review;
        j.round += 1;
        j.findings = review.findings;
        let verdict = review.verdict;
        info!(issue = %j.issue.identifier, round = j.round, ?verdict, "Independent review published");
        let link = format!("[PR #{}]({})", pr.number, pr.url);
        match verdict {
            Verdict::Pass => {
                j.approved_spec = Some(spec(&j.issue));
                j.last_ready = None;
                j.await_ci();
            }
            Verdict::Fail if j.round < self.cfg.workflow.max_review_rounds => {
                j.rework();
                j.desired = Some(s.dev.clone());
                j.notice(format!("Independent review requested changes on {link}."));
                j.feedback = j.pending.as_ref().map(|notice| notice.body.clone());
            }
            Verdict::Fail => {
                j.phase = Blocked;
                j.reason = Some("review budget exhausted".into());
                j.desired = Some(s.blocked.clone());
                j.notice(format!(
                    "Independent review requires intervention. See {link}."
                ));
            }
        }
        self.store.save(j).await?;
        self.report_thought(
            &j.issue.id,
            &format!("Independent review published on {link}."),
            false,
        )
        .await;
        self.flush(j, r).await
    }

    async fn publish(&self, j: &mut Job, r: &Repo) -> Result<()> {
        self.provision(j, r).await?;
        let candidate = self.git.candidate(r, &j.work, false).await?;
        if j.head.as_ref() != Some(&candidate.head) {
            return Err(block("candidate changed before publication"));
        }
        if j.base.as_ref() != Some(&candidate.base) {
            j.approved_spec = None;
            j.base = Some(candidate.base);
        }
        if let Some(pr) = &j.pr
            && (pr.closed
                || pr.merged
                || pr.head != candidate.head && j.published_head.as_ref() != Some(&pr.head))
        {
            return Err(block("recorded PR changed before publication"));
        }
        info!(issue = %j.issue.identifier, sandbox = ?j.work.sandbox, "Publishing pull request");
        self.progress_action(&j.issue.id, "Publishing pull request", &j.issue.identifier)
            .await;
        self.live(j, r).await?;
        j.published_attempt = true;
        self.store.save(j).await?;
        self.git
            .publish_branch(r, &j.work, &candidate.head, j.published_head.as_deref())
            .await?;
        self.live(j, r).await?;
        let title = self.clean(&format!("{} {}", j.issue.identifier, j.issue.title));
        let dev = j
            .dev
            .as_ref()
            .ok_or_else(|| block("developer evidence unavailable"))?;
        let body = self.clean(&format!(
            "{}\n\n{}\n\nVerification\n{}",
            j.issue.identifier, dev.summary, dev.tests
        ));
        let known = j.pr.as_ref().map(|pr| pr.number);
        let pr = self
            .git
            .publish_pull_request(r, &j.work, &candidate.head, known, &title, &body)
            .await?;
        info!(issue = %j.issue.identifier, pr = pr.number, "Pull request published");
        let body = format!("Published [PR #{}]({}).", pr.number, pr.url);
        j.published_head = Some(pr.head.clone());
        j.pr = Some(pr);
        j.await_ci();
        self.store.save(j).await?;
        self.report_thought(&j.issue.id, &body, false).await;
        self.progress_action(&j.issue.id, "Checking CI", &j.issue.identifier)
            .await;
        Ok(())
    }

    async fn gate(&self, j: &mut Job, r: &Repo, s: &States, late_session: bool) -> Result<()> {
        let pr = j.pr.clone().ok_or_else(|| block("PR unavailable"))?;
        if Some(&pr.head) != j.head.as_ref() {
            j.approved_spec = None;
            j.pending_review = None;
            return Err(block("PR head changed outside Looma"));
        }
        if Some(&pr.base) != j.base.as_ref() {
            if j.attempt.take().is_some() {
                self.park(j).await?;
            }
            j.base = Some(pr.base.clone());
            j.approved_spec = None;
            j.pending_review = None;
            j.clarification = None;
            j.since = now();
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
            info!(issue = %j.issue.identifier, pr = pr.number, round = j.ci_rounds, "CI failed; requesting rework");
            let body = format!("CI failed on PR #{}. Starting rework.", pr.number);
            self.report_thought(&j.issue.id, &body, false).await;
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
                j.await_ci();
            } else if now() - j.since >= self.cfg.workflow.ci_timeout_seconds as i64 {
                return Err(block("required checks or mergeability unavailable"));
            }
            if late_session {
                self.progress_action(&j.issue.id, "Checking CI", &j.issue.identifier)
                    .await;
            }
            return Ok(());
        }
        if !j.approved(&pr) {
            j.phase = Reviewing;
            self.progress_action(
                &j.issue.id,
                "Starting independent review",
                &j.issue.identifier,
            )
            .await;
            return Ok(());
        }
        if pr.draft {
            self.store.save(j).await?;
            self.live(j, r).await?;
            self.git.set_draft(r, &j.work, &pr, false).await?;
            j.pr.as_mut().unwrap().draft = false;
        }
        let ready_key = (pr.head.clone(), pr.base.clone());
        j.phase = ReadyForHuman;
        if j.issue.state != s.review {
            j.desired = Some(s.review.clone());
        }
        if j.last_ready.as_ref() != Some(&ready_key) {
            let checks = if r.required_checks.is_empty() {
                "No required CI checks configured".into()
            } else {
                format!("Required checks passed: {}", r.required_checks.join(", "))
            };
            j.notice(format!(
                "**PR ready for human review**\n\n{}\n\nReviewed `{}` against `{}`. {checks}.",
                pr.url, pr.head, pr.base
            ));
            j.last_ready = Some(ready_key);
            self.flush(j, r).await?;
            info!(issue = %j.issue.identifier, pr = pr.number, "Pull request ready for human review");
        } else {
            self.flush(j, r).await?;
            if late_session {
                self.report_session(j).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn report_session(&self, j: &Job) -> Result<()> {
        let body;
        let content = match j.phase {
            ReadyForHuman => {
                let pr = j.pr.as_ref().ok_or_else(|| block("PR unavailable"))?;
                let result = if self
                    .cfg
                    .repositories
                    .iter()
                    .any(|r| r.key == j.repository && !r.required_checks.is_empty())
                {
                    "Implementation, independent review and CI passed"
                } else {
                    "Independent review passed. No required CI checks configured"
                };
                body = format!(
                    "{result}. [PR #{}]({}) is ready for human review.",
                    pr.number, pr.url
                );
                ActivityContent::Response { body: &body }
            }
            Merged => ActivityContent::Response {
                body: "The pull request was merged.",
            },
            Cancelled => ActivityContent::Response {
                body: j.reason.as_deref().unwrap_or(STOPPED),
            },
            Blocked => ActivityContent::Error {
                body: j
                    .reason
                    .as_deref()
                    .unwrap_or("The issue is blocked. Requeue it to resume work."),
            },
            WaitingForHuman => ActivityContent::Elicitation {
                body: "Please reply to the clarification comment on the issue.",
            },
            _ => return Ok(()),
        };
        if self.tracker.activity(&j.issue.id, content, false).await == Some(false) {
            return Err(
                Fault::Retry("Linear did not accept the session activity".into(), None).into(),
            );
        }
        Ok(())
    }
}
