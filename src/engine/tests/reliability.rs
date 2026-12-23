//! One delivery at a time, with explicit input at the boundary.
use super::*;
use crate::engine::{job::spec, store::Dispatch};

impl Fixture {
    pub(super) async fn deliver(&self, engine: &Engine) -> anyhow::Result<()> {
        let issue = self.scenario().issue.id.clone();
        timeout(
            Duration::from_secs(8),
            engine.advance(&Dispatch::new(issue), false),
        )
        .await
        .expect("issue delivery stalled")
    }

    pub(super) async fn start_cycle(&self, engine: &Engine, phase: Phase) -> Job {
        engine.route(self.issue_event()).await.unwrap();
        self.deliver_until(engine, phase).await
    }

    pub(super) async fn deliver_until(&self, engine: &Engine, phase: Phase) -> Job {
        for _ in 0..10 {
            self.deliver(engine).await.unwrap();
            let job = self.job().await;
            if job.phase == phase {
                return job;
            }
        }
        panic!("did not reach {phase:?}");
    }
}

#[tokio::test]
async fn checkpoints_each_gate_between_one_delegation_and_a_human_merge() {
    let mut f = Fixture::new().await;
    f.cfg.codex.developer.model = Some("developer-fixture".into());
    f.cfg.codex.reviewer.model = Some("reviewer-fixture".into());
    f.cfg.codex.reasoning_effort = Some("medium".into());
    f.cfg.codex.reviewer.reasoning_effort = Some("high".into());
    let base = remote(&f.cfg.repositories[0], "main");
    {
        let mut s = f.scenario();
        s.pending_ci = true;
        s.verify_run = Some(f.store.clone());
        s.fail_activity = Some("Editing files");
        s.issue.blockers.push(Blocker {
            id: "blocker".into(),
            completed: false,
        });
    }
    let engine = f.start().await;
    let claimed = f.start_cycle(&engine, Phase::Claimed).await;
    assert_eq!(claimed.issue.state, state("Todo"));
    assert!(claimed.attempt.is_none() && !claimed.work.path.exists());
    f.deliver(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::Claimed);
    assert!(f.scenario().attempt_ids.is_empty());

    // A blocker webhook targets the dependent. It does not claim the blocker.
    let blocker = Issue {
        id: "blocker".into(),
        state: state("Done"),
        ..f.scenario().issue.clone()
    };
    let IssueNotification::IssueChanged { issue, .. } = issue_event(&blocker) else {
        unreachable!()
    };
    f.scenario().issue.blockers[0].completed = true;
    engine
        .route(IssueNotification::IssueChanged {
            issue,
            removed: false,
            state_changed: true,
            human_routing_change: true,
        })
        .await
        .unwrap();

    f.deliver(&engine).await.unwrap();
    let candidate = f.job().await;
    assert_eq!(candidate.phase, Phase::Publishing);
    assert_eq!(candidate.issue.state, state("In Progress"));
    assert_eq!(candidate.session.as_deref(), Some(SESSION));
    assert_eq!(candidate.base.as_deref(), Some(base.as_str()));
    assert!(candidate.attempt.is_none());
    assert!(candidate.pr.is_none());
    assert_eq!(f.scenario().publishes, 0);
    assert!(
        !serde_json::to_string(&candidate.dev)
            .unwrap()
            .contains("PRIVATE_KEY_FOR_TEST")
    );

    f.deliver(&engine).await.unwrap();
    let draft = f.job().await;
    assert_eq!(draft.phase, Phase::AwaitingCI);
    let pr = draft.pr.unwrap();
    assert_eq!(pr.number, 7);
    assert!(pr.draft);
    assert_eq!(draft.head.as_deref(), Some(pr.head.as_str()));
    assert_eq!(remote(&f.cfg.repositories[0], &draft.work.branch), pr.head);

    f.deliver(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::AwaitingCI);
    assert!(f.scenario().reviews.is_empty());
    f.scenario().pending_ci = false;
    f.deliver(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::Reviewing);
    assert!(f.scenario().reviews.is_empty());
    f.deliver(&engine).await.unwrap();
    let reviewed = f.job().await;
    assert_eq!(reviewed.phase, Phase::AwaitingCI);
    assert_eq!((reviewed.round, reviewed.ci_rounds), (1, 0));
    assert_eq!(reviewed.reviewer_thread.as_deref(), Some(REVIEW_SESSION));
    assert_eq!(reviewed.session, candidate.session);
    assert!(reviewed.approved(reviewed.pr.as_ref().unwrap()));
    assert!(f.scenario().pr.as_ref().unwrap().draft);

    f.deliver(&engine).await.unwrap();
    let ready = f.job().await;
    assert_eq!(ready.phase, Phase::ReadyForHuman);
    assert!(ready.pending.is_none());
    assert_eq!(ready.issue.state, state("In Review"));
    assert!(ready.work.path.exists());
    assert_eq!(remote(&f.cfg.repositories[0], "main"), base);
    {
        let mut s = f.scenario();
        let pr = s.pr.as_mut().unwrap();
        assert!(!pr.draft && !pr.merged);
        pr.merged = true;
        pr.closed = true;
        pr.merge_sha = Some(pr.head.clone());
    }
    git(
        Path::new(&f.cfg.repositories[0].clone_url),
        &["merge", "--ff-only", &ready.work.branch],
    );
    engine.route_github(f.github(Event::Pull(7))).await.unwrap();
    f.deliver(&engine).await.unwrap();
    let merged = f.job().await;
    assert_eq!(merged.phase, Phase::Merged);
    assert!(merged.cleaned && !merged.work.path.exists());

    engine.route_github(f.github(Event::Pull(7))).await.unwrap();
    engine
        .route_github(f.github(Event::Discussion(
            7,
            Box::new(github_message("late", Thread::Comment(9), "Reopen this")),
        )))
        .await
        .unwrap();
    engine
        .route(comment_event(&merged.issue.id, None, "human"))
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    let s = f.scenario();
    assert_eq!(
        s.transitions,
        [state("In Progress"), state("In Review"), state("Done")]
    );
    assert_eq!(s.draft_writes, [false]);
    assert_eq!(
        (
            s.creates,
            s.publishes,
            s.posted_reviews.len(),
            s.attempt_ids.len()
        ),
        (1, 1, 1, 2)
    );
    assert!(s.github_replies.is_empty());
    for message in ["ready for human review", "The pull request was merged."] {
        assert_eq!(
            s.activities.iter().filter(|a| a.contains(message)).count(),
            1
        );
    }
}

#[tokio::test]
async fn ci_and_mergeability_hold_or_block_without_consuming_review_rounds() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let published = f.start_cycle(&engine, Phase::AwaitingCI).await;
    for (checks, mergeable, expired, phase) in [
        (Checks::Pending, Some(true), false, Phase::AwaitingCI),
        (Checks::Passed, None, false, Phase::AwaitingCI),
        (Checks::Pending, Some(true), true, Phase::Blocked),
        (Checks::Passed, Some(false), false, Phase::Blocked),
        (
            Checks::Behind("base advanced".into()),
            Some(true),
            false,
            Phase::Blocked,
        ),
    ] {
        f.store.save(&published).await.unwrap();
        {
            let mut s = f.scenario();
            s.issue.state = published.issue.state.clone();
            s.checks = Some(checks);
            s.pr.as_mut().unwrap().mergeable = mergeable;
        }
        if expired {
            let mut saved = published.clone();
            saved.since = super::super::now() - f.cfg.workflow.ci_timeout_seconds as i64;
            f.store.save(&saved).await.unwrap();
        }
        f.deliver(&engine).await.unwrap();
        let job = f.job().await;
        assert_eq!(job.phase, phase);
        assert_eq!((job.ci_rounds, job.round), (0, 0));
        let s = f.scenario();
        assert_eq!(s.developers.len(), 1);
        assert!(s.posted_reviews.is_empty() && s.draft_writes.is_empty());
        if phase == Phase::Blocked {
            assert_eq!(s.issue.state, state("Blocked"));
            assert!(s.activities.last().unwrap().contains("\"type\":\"error\""));
        }
    }
}

#[tokio::test]
async fn publication_rechecks_linear_after_pushing_the_branch() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let candidate = f.start_cycle(&engine, Phase::Publishing).await;
    {
        let mut s = f.scenario();
        s.issue_fault = Some((s.issue_reads + 2, Fault::Changed));
    }
    f.deliver(&engine).await.unwrap();
    let saved = f.job().await;
    let head = remote(&f.cfg.repositories[0], &saved.work.branch);
    assert_eq!(candidate.head.as_deref(), Some(head.as_str()));
    assert!(saved.published_attempt);
    assert_eq!(saved.phase, Phase::Publishing);
    assert_eq!(f.scenario().publishes, 0);

    drop(engine);
    let engine = f.start().await;
    f.deliver(&engine).await.unwrap();
    let published = f.job().await;
    assert_eq!(published.phase, Phase::AwaitingCI);
    assert_eq!(published.head, candidate.head);
    assert_eq!(published.session, candidate.session);
    let s = f.scenario();
    assert_eq!((s.publishes, s.creates, s.developers.len()), (1, 1, 1));
}

#[tokio::test]
async fn stale_candidate_and_repository_mapping_never_reach_publication() {
    for changed_repo in [false, true] {
        let mut f = Fixture::new().await;
        let engine = f.start().await;
        let candidate = f.start_cycle(&engine, Phase::Publishing).await;
        drop(engine);
        if changed_repo {
            f.cfg.repositories[0].github_repo = "example/other".into();
        } else {
            git(
                &candidate.work.path,
                &["commit", "--allow-empty", "-m", "unvalidated commit"],
            );
        }
        let engine = f.start().await;
        f.deliver(&engine).await.unwrap();
        let blocked = f.job().await;
        assert_eq!(blocked.phase, Phase::Blocked);
        assert!(blocked.work.path.exists() && !blocked.published_attempt);
        assert_eq!(blocked.session, candidate.session);
        assert_eq!(f.scenario().publishes, 0);
    }
}

#[tokio::test]
async fn readiness_flush_recovers_after_each_interrupted_write() {
    for failure in [
        "draft mutation",
        "PR ready for human review",
        "status unavailable",
        "status transition",
        "terminal activity",
    ] {
        let f = Fixture::new().await;
        let engine = f.start().await;
        f.start_cycle(&engine, Phase::Reviewing).await;
        f.deliver(&engine).await.unwrap();
        let reviewed = f.job().await;
        {
            let mut s = f.scenario();
            match failure {
                "status unavailable" => s.reject_transition = true,
                "terminal activity" => s.fail_activity = Some("ready for human review"),
                _ => s.lose_reply = Some(failure),
            }
        }
        let error = f.deliver(&engine).await.unwrap_err();
        assert!(
            matches!(error.downcast_ref::<Fault>(), Some(Fault::Retry(..))),
            "{failure}: {error:#}"
        );
        let checkpoint = f.job().await;
        let marker = checkpoint
            .pending
            .as_ref()
            .map(|notice| notice.marker.clone());
        assert_eq!(marker.is_none(), failure == "draft mutation");
        assert!(!f.scenario().pr.as_ref().unwrap().draft);
        drop(engine);
        let engine = f.start().await;
        f.deliver(&engine).await.unwrap();
        let ready = f.job().await;
        assert_eq!(ready.phase, Phase::ReadyForHuman, "{failure}");
        assert!(ready.pending.is_none() && ready.desired.is_none());
        assert_eq!(ready.session, reviewed.session);
        assert_eq!(ready.reviewer_thread, reviewed.reviewer_thread);
        let s = f.scenario();
        let notices: Vec<_> = s
            .comments
            .iter()
            .filter(|c| c.body.contains("PR ready for human review"))
            .collect();
        assert_eq!(notices.len(), 1, "{failure}");
        if let Some(marker) = marker {
            assert!(notices[0].body.contains(&marker));
        }
        assert_eq!(s.draft_writes, [false]);
        assert_eq!(s.transitions, [state("In Progress"), state("In Review")]);
        assert_eq!(
            s.activities
                .iter()
                .filter(|a| a.contains("ready for human review"))
                .count(),
            1
        );
        assert_eq!((s.posted_reviews.len(), s.attempt_ids.len()), (1, 2));
    }
}

#[tokio::test]
async fn stale_pending_readiness_is_withdrawn_before_posting_the_notice() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.start_cycle(&engine, Phase::Reviewing).await;
    f.deliver(&engine).await.unwrap();
    // Simulate a checkpoint after readiness but before the notice post.
    let mut ready = f.job().await;
    ready.phase = Phase::ReadyForHuman;
    ready.pr.as_mut().unwrap().draft = false;
    ready.notice("Stale readiness marker".into());
    ready.desired = Some(state("In Review"));
    f.store.save(&ready).await.unwrap();
    {
        let mut s = f.scenario();
        s.pr.as_mut().unwrap().draft = false;
        s.pending_ci = true;
    }
    drop(engine);
    let engine = f.start().await;
    f.deliver(&engine).await.unwrap();
    let saved = f.job().await;
    assert_eq!(saved.phase, Phase::AwaitingCI);
    assert!(saved.pending.is_none());
    let s = f.scenario();
    assert!(
        s.comments
            .iter()
            .all(|c| !c.body.contains("Stale readiness marker"))
    );
    assert!(s.pr.as_ref().unwrap().draft);
    assert_eq!(s.issue.state, state("In Progress"));
}

#[tokio::test]
async fn optional_session_and_failed_cleanup_recover_without_repeating_merge_report() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.scenario().missing_session = true;
    let ready = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    assert!(ready.pending.is_none());
    {
        let mut s = f.scenario();
        s.missing_session = false;
        let pr = s.pr.as_mut().unwrap();
        pr.merged = true;
        pr.closed = true;
        pr.merge_sha = Some(pr.head.clone());
    }
    let retained = ready.work.path.join("unpublished");
    fs::write(&retained, "local work").unwrap();
    assert!(f.deliver(&engine).await.is_err());
    let merged = f.job().await;
    assert_eq!(merged.phase, Phase::Merged);
    assert!(!merged.cleaned);
    assert_eq!(merged.issue.state, state("Done"));
    assert_eq!(fs::read_to_string(&retained).unwrap(), "local work");

    fs::remove_file(&retained).unwrap();
    drop(engine);
    let engine = f.start().await;
    f.deliver(&engine).await.unwrap();
    f.deliver(&engine).await.unwrap();
    assert!(f.job().await.cleaned);
    assert!(!ready.work.path.exists());
    assert_eq!(
        f.scenario()
            .activities
            .iter()
            .filter(|a| a.contains("The pull request was merged."))
            .count(),
        1
    );
}

#[tokio::test]
async fn execution_faults_preserve_only_the_retryable_attempt_and_thread() {
    for (fault, keep_attempt, keep_thread) in [
        (Fault::Retry("connection lost".into(), None), true, true),
        (
            Fault::TurnRetry("turn interrupted".into(), None),
            false,
            true,
        ),
        (Fault::ThreadMissing, false, false),
    ] {
        let f = Fixture::new().await;
        let engine = f.start().await;
        f.scenario().run_fault = Some(fault);
        engine.route(f.issue_event()).await.unwrap();
        let error = f.deliver(&engine).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Fault>(),
            Some(Fault::Retry(..) | Fault::TurnRetry(..))
        ));
        let interrupted = f.job().await;
        assert_eq!(interrupted.phase, Phase::Developing);
        assert_eq!(interrupted.attempt.is_some(), keep_attempt);
        assert_eq!(interrupted.session.is_some(), keep_thread);
        assert!(interrupted.dev.is_none());
        assert_eq!((interrupted.round, interrupted.ci_rounds), (0, 0));
        drop(engine);
        let engine = f.start().await;
        f.deliver(&engine).await.unwrap();
        let recovered = f.job().await;
        assert_eq!(recovered.phase, Phase::Publishing);
        assert_eq!(recovered.work.path, interrupted.work.path);
        let s = f.scenario();
        assert_eq!(s.attempt_ids.len(), 2);
        assert_eq!(s.attempt_ids[0] == s.attempt_ids[1], keep_attempt);
        assert_eq!(s.developers.len(), 1);
        assert_eq!(s.publishes, 0);
    }
}

#[tokio::test]
async fn a_failed_thread_checkpoint_cannot_acknowledge_the_thread_or_start_work() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    sqlx::query("CREATE TRIGGER reject_thread BEFORE UPDATE ON checkpoints WHEN json_extract(NEW.data, '$.session') IS NOT NULL BEGIN SELECT RAISE(ABORT, 'disk write failed'); END")
        .execute(f.store.pool()).await.unwrap();
    engine.route(f.issue_event()).await.unwrap();
    assert!(f.deliver(&engine).await.is_err());
    let job = f.job().await;
    assert!(job.session.is_none() && job.attempt.is_some());
    assert!(f.scenario().attempt_ids.is_empty() && !job.work.path.join("change").exists());

    sqlx::query("DROP TRIGGER reject_thread")
        .execute(f.store.pool())
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    let job = f.job().await;
    assert_eq!(job.phase, Phase::Publishing);
    assert_eq!(job.session.as_deref(), Some(SESSION));
}

#[tokio::test]
async fn approval_requires_the_current_specification_and_all_gate_evidence() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let ready = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    let pr = ready.pr.as_ref().unwrap();
    assert!(ready.approved(pr));
    let mut edited = ready.clone();
    edited
        .issue
        .description
        .push_str("\nNew acceptance criterion");
    assert!(!edited.approved(pr));
    edited.issue = ready.issue.clone();
    edited.issue.state = state("Todo");
    assert_eq!(spec(&edited.issue), spec(&ready.issue));
    for changed in [
        Pr {
            head: "a".repeat(40),
            ..pr.clone()
        },
        Pr {
            base: "b".repeat(40),
            ..pr.clone()
        },
        Pr {
            checks: Checks::Pending,
            ..pr.clone()
        },
        Pr {
            checks: Checks::Failed(vec!["test".into()]),
            ..pr.clone()
        },
        Pr {
            mergeable: None,
            ..pr.clone()
        },
        Pr {
            mergeable: Some(false),
            ..pr.clone()
        },
        Pr {
            closed: true,
            ..pr.clone()
        },
        Pr {
            merged: true,
            ..pr.clone()
        },
    ] {
        assert!(!ready.approved(&changed), "{changed:?}");
    }
    edited.rework();
    assert!(!edited.approved(pr));
    assert_eq!(edited.session, ready.session);
    assert_eq!(edited.reviewer_thread, ready.reviewer_thread);
    assert_eq!(edited.work.path, ready.work.path);
    assert_eq!(edited.pr.unwrap().number, pr.number);
}

#[tokio::test]
async fn scope_mismatches_cannot_claim_and_archival_stops_an_existing_issue() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let original = f.scenario().issue.clone();
    for issue in [
        Issue {
            delegate: None,
            ..original.clone()
        },
        Issue {
            delegate: Some("other-app".into()),
            ..original.clone()
        },
        Issue {
            team: "other-team".into(),
            ..original.clone()
        },
        Issue {
            project: "other-project".into(),
            ..original.clone()
        },
    ] {
        f.scenario().issue = issue;
        engine.route(f.issue_event()).await.unwrap();
        assert!(engine.signals.lock().unwrap().pending.is_empty());
        // A stale scheduled delivery must also decline to claim.
        f.deliver(&engine).await.unwrap();
        assert!(f.store.jobs().await.unwrap().is_empty());
    }
    assert!(f.scenario().attempt_ids.is_empty());
    f.scenario().issue = original;
    let saved = f.start_cycle(&engine, Phase::Publishing).await;
    let IssueNotification::IssueChanged { mut issue, .. } = f.issue_event() else {
        unreachable!()
    };
    issue.archived_at = Some("2026-01-09T16:33:12.000Z".into());
    f.scenario().issue_missing = true;
    engine
        .route(IssueNotification::IssueChanged {
            issue,
            removed: false,
            state_changed: false,
            human_routing_change: false,
        })
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    let cancelled = f.job().await;
    assert_eq!(cancelled.phase, Phase::Cancelled);
    assert_eq!(cancelled.session, saved.session);
    assert!(cancelled.work.path.exists());
    assert_eq!(f.scenario().publishes, 0);
}

#[tokio::test]
async fn completed_same_repository_blocker_must_merge_into_the_configured_base() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.scenario().issue.blockers.push(Blocker {
        id: "blocker".into(),
        completed: true,
    });
    let dependent = f.scenario().issue.clone();
    let r = &f.cfg.repositories[0];
    let upstream = Path::new(&r.clone_url);
    git(upstream, &["switch", "-c", "blocker-head"]);
    git(upstream, &["commit", "--allow-empty", "-m", "blocker fix"]);
    let revision = remote(r, "blocker-head");
    git(upstream, &["switch", "main"]);
    let blocker_issue = Issue {
        id: "blocker".into(),
        blockers: vec![],
        ..dependent.clone()
    };
    let mut blocker = Job::new(blocker_issue, r, engine.git.work(r, "blocker", "TEST-2"));
    blocker.pr = Some(Pr {
        number: 12,
        url: "https://github.com/example/core/pull/12".into(),
        head: revision.clone(),
        base: remote(r, "main"),
        merged: false,
        closed: false,
        draft: false,
        merge_sha: None,
        mergeable: Some(true),
        checks: Checks::Passed,
    });
    f.store.save(&blocker).await.unwrap();
    engine.route(f.issue_event()).await.unwrap();
    for merged in [false, true] {
        let pr = blocker.pr.as_mut().unwrap();
        pr.merged = merged;
        pr.closed = merged;
        pr.merge_sha = merged.then(|| revision.clone());
        f.store.save(&blocker).await.unwrap();
        f.deliver(&engine).await.unwrap();
        assert_eq!(
            f.store
                .checkpoint(&dependent.id)
                .await
                .unwrap()
                .unwrap()
                .phase,
            Phase::Claimed
        );
        assert!(f.scenario().attempt_ids.is_empty());
    }
    git(upstream, &["merge", "--ff-only", "blocker-head"]);
    f.deliver(&engine).await.unwrap();
    assert_eq!(
        f.store
            .checkpoint(&dependent.id)
            .await
            .unwrap()
            .unwrap()
            .phase,
        Phase::Publishing
    );
    assert_eq!(f.scenario().attempt_ids.len(), 1);
}

#[tokio::test]
async fn clarification_uses_the_current_assignee_and_blocks_a_repeated_answered_question() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.scenario().developer_questions = 2;
    f.scenario().question_text = Some("Which order should the index use?");
    let waiting = f.start_cycle(&engine, Phase::WaitingForHuman).await;
    let question = waiting.clarification.as_ref().unwrap();
    let parent = question.comment_id.as_deref().unwrap();
    f.scenario().issue.assignee = Some("new-assignee".into());
    let old_answer = Comment {
        id: "old-assignee-answer".into(),
        body: "Old answer".into(),
        ..Default::default()
    };
    f.scenario()
        .replies
        .push((parent.into(), "human".into(), old_answer));
    engine
        .route(comment_event(&waiting.issue.id, Some(parent), "human"))
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::WaitingForHuman);
    assert!(f.scenario().reactions.is_empty());

    f.scenario().replies.push((
        parent.into(),
        "new-assignee".into(),
        Comment {
            id: "new-answer".into(),
            body: "Use ascending order.".into(),
            ..Default::default()
        },
    ));
    engine
        .route(comment_event(
            &waiting.issue.id,
            Some(parent),
            "new-assignee",
        ))
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    let resumed = f.job().await;
    assert_eq!(resumed.phase, Phase::Developing);
    assert_eq!(resumed.session, waiting.session);
    assert_eq!(
        resumed.answers.last().unwrap().reply_id.as_deref(),
        Some("new-answer")
    );

    f.deliver(&engine).await.unwrap();
    let blocked = f.job().await;
    assert_eq!(blocked.phase, Phase::Blocked);
    assert_eq!(f.scenario().issue.state, state("Blocked"));
    assert_eq!(
        f.scenario()
            .comments
            .iter()
            .filter(|c| c.body.contains("Clarification required"))
            .count(),
        1
    );
    assert_eq!(f.scenario().reactions, ["new-answer"]);
}

#[tokio::test]
async fn a_changed_local_candidate_before_or_during_review_cannot_be_approved() {
    for during_turn in [false, true] {
        let f = Fixture::new().await;
        let engine = f.start().await;
        let reviewing = f.start_cycle(&engine, Phase::Reviewing).await;
        let change_head = || {
            git(
                &reviewing.work.path,
                &["commit", "--allow-empty", "-m", "concurrent change"],
            )
        };
        if during_turn {
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            f.scenario().prompt_turn = Some((Role::Reviewer, entered.clone(), release.clone()));
            let (result, _) = tokio::join!(f.deliver(&engine), async {
                timeout(Duration::from_secs(5), entered.notified())
                    .await
                    .unwrap();
                change_head();
                release.notify_one();
            });
            result.unwrap();
        } else {
            change_head();
            f.deliver(&engine).await.unwrap();
        }
        let blocked = f.job().await;
        assert_eq!(blocked.phase, Phase::Blocked);
        assert!(blocked.approved_spec.is_none());
        let s = f.scenario();
        assert_eq!(s.reviews.len(), usize::from(during_turn));
        assert!(s.posted_reviews.is_empty());
        assert!(s.pr.as_ref().unwrap().draft);
    }
}

#[tokio::test]
async fn delegation_removal_cancels_review_and_preserves_the_two_threads() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let reviewing = f.start_cycle(&engine, Phase::Reviewing).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    f.scenario().prompt_turn = Some((Role::Reviewer, entered.clone(), release));
    let (result, live) = tokio::join!(f.deliver(&engine), async {
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        let live = f.job().await;
        assert_eq!(
            live.attempt.as_ref().map(|(role, _)| *role),
            Some(Role::Reviewer)
        );
        f.scenario().issue.delegate = None;
        engine.route(f.issue_event()).await.unwrap();
        live
    });
    result.unwrap();
    f.deliver(&engine).await.unwrap();

    let cancelled = f.job().await;
    assert_eq!(cancelled.phase, Phase::Cancelled);
    assert!(cancelled.attempt.is_none());
    assert_eq!(cancelled.session, reviewing.session);
    assert_eq!(cancelled.reviewer_thread, live.reviewer_thread);
    assert!(cancelled.reviewer_thread.is_some());
    assert_eq!(cancelled.work.path, live.work.path);
    assert!(cancelled.work.path.exists());
    let signals = engine.signals.lock().unwrap();
    assert!(signals.active.is_empty() && signals.steering.is_empty());
    let s = f.scenario();
    assert!(s.posted_reviews.is_empty());
    assert_eq!(s.publishes, 1);
    assert!(s.draft_writes.is_empty());
}

#[tokio::test]
async fn review_pass_requires_fresh_ci_and_pending_checks_withdraw_ready_status() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.start_cycle(&engine, Phase::Reviewing).await;
    f.deliver(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::AwaitingCI);
    for (pending, phase, draft) in [
        (true, Phase::AwaitingCI, true),
        (false, Phase::ReadyForHuman, false),
        (true, Phase::AwaitingCI, true),
    ] {
        f.scenario().pending_ci = pending;
        f.deliver(&engine).await.unwrap();
        let job = f.job().await;
        assert_eq!(job.phase, phase);
        let s = f.scenario();
        assert_eq!(s.pr.as_ref().unwrap().draft, draft);
        assert_eq!(s.posted_reviews.len(), 1);
        assert_eq!(s.attempt_ids.len(), 2);
    }
}

#[tokio::test]
async fn committed_remote_pr_is_recovered_when_saving_the_publication_checkpoint_fails() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let publishing = f.start_cycle(&engine, Phase::Publishing).await;
    sqlx::query("CREATE TRIGGER reject_published BEFORE UPDATE ON checkpoints WHEN json_extract(NEW.data, '$.phase')='AwaitingCI' BEGIN SELECT RAISE(ABORT, 'checkpoint failed'); END")
        .execute(f.store.pool()).await.unwrap();
    assert!(f.deliver(&engine).await.is_err());
    let saved = f.job().await;
    assert!(saved.pr.is_none() && saved.published_attempt);
    assert_eq!(saved.phase, Phase::Publishing);
    assert!(f.scenario().pr.as_ref().unwrap().draft);
    drop(engine);

    sqlx::query("DROP TRIGGER reject_published")
        .execute(f.store.pool())
        .await
        .unwrap();
    let engine = f.start().await;
    f.deliver(&engine).await.unwrap();
    let recovered = f.job().await;
    assert_eq!(recovered.phase, Phase::AwaitingCI);
    assert_eq!(recovered.pr.unwrap().number, 7);
    assert_eq!(recovered.head, publishing.head);
    assert_eq!(recovered.session, publishing.session);
    let s = f.scenario();
    assert_eq!(s.creates, 1);
    assert_eq!(s.attempt_ids.len(), 1);
}

#[tokio::test]
async fn a_requirement_edit_during_review_requires_a_fresh_review_on_the_same_commit() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let reviewing = f.start_cycle(&engine, Phase::Reviewing).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    f.scenario().prompt_turn = Some((Role::Reviewer, entered.clone(), release.clone()));

    let (result, _) = tokio::join!(f.deliver(&engine), async {
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        f.scenario()
            .issue
            .description
            .push_str(". Preserve record order.");
        engine.route(f.issue_event()).await.unwrap();
        release.notify_one();
    });
    result.unwrap();
    assert!(f.scenario().posted_reviews.is_empty());
    assert!(f.job().await.approved_spec.is_none());

    f.scenario().no_edit = true;
    f.deliver(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::AwaitingCI);
    f.deliver(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::Reviewing);
    f.deliver(&engine).await.unwrap();
    f.deliver(&engine).await.unwrap();
    let ready = f.job().await;
    assert_eq!(ready.phase, Phase::ReadyForHuman);
    assert_eq!(ready.head, reviewing.head);
    let s = f.scenario();
    assert_eq!(s.reviews.len(), 2);
    assert_eq!(s.reviews[0], s.reviews[1]);
    assert!(s.reviewer_prompts[1].contains("Preserve record order."));
    assert_eq!(s.posted_reviews.len(), 1);
    assert_eq!((s.creates, s.publishes), (1, 1));
}

#[tokio::test]
async fn synthetic_secrets_are_redacted_at_agent_and_reporting_boundaries() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.scenario().comments.push(Comment {
        id: "human-requirement".into(),
        body: "Do not copy PRIVATE_KEY_FOR_TEST".into(),
        ..Default::default()
    });
    let ready = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    assert!(ready.dev.as_ref().unwrap().summary.contains("[REDACTED]"));

    f.scenario().no_edit = true;
    let message = github_message("secret", Thread::Comment(7), "Check PRIVATE_KEY_FOR_TEST");
    engine
        .route_github(f.github(Event::Discussion(7, Box::new(message))))
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    let s = f.scenario();
    assert!(
        s.developer_prompts
            .last()
            .unwrap()
            .contains("Check [REDACTED]")
    );
    assert!(s.reviewer_prompts[0].contains("Do not copy [REDACTED]"));
    assert!(s.posted_reviews[0].1.summary.contains("[REDACTED]"));
    assert_eq!(
        s.github_replies[0].1.as_deref(),
        Some("Verified [REDACTED]")
    );
}

#[tokio::test]
async fn restored_delegation_keeps_an_unanswered_clarification_and_its_thread() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.scenario().developer_questions = 1;
    let waiting = f.start_cycle(&engine, Phase::WaitingForHuman).await;
    f.scenario().issue.delegate = None;
    engine.route(f.issue_event()).await.unwrap();
    f.deliver(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::Cancelled);
    f.scenario().issue.delegate = Some("looma-actor".into());
    engine.route(f.issue_event()).await.unwrap();
    f.deliver(&engine).await.unwrap();
    let restored = f.job().await;
    assert_eq!(restored.phase, Phase::WaitingForHuman);
    assert_eq!(restored.session, waiting.session);
    assert_eq!(
        restored.clarification.unwrap().comment_id,
        waiting.clarification.unwrap().comment_id
    );
    let s = f.scenario();
    assert_eq!(s.developers.len(), 1);
    assert_eq!(s.comments.len(), 1);
    assert_eq!(s.reply_reads, 0);
}

#[tokio::test]
async fn base_advancing_during_review_discards_the_verdict_before_publication() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let reviewing = f.start_cycle(&engine, Phase::Reviewing).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    f.scenario().prompt_turn = Some((Role::Reviewer, entered.clone(), release.clone()));
    let (result, _) = tokio::join!(f.deliver(&engine), async {
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        git(
            Path::new(&f.cfg.repositories[0].clone_url),
            &[
                "commit",
                "--allow-empty",
                "-m",
                "advance base during review",
            ],
        );
        release.notify_one();
    });
    result.unwrap();
    let saved = f.job().await;
    assert_eq!(saved.phase, Phase::AwaitingCI);
    assert!(saved.approved_spec.is_none() && saved.pending_review.is_none());
    assert_eq!(saved.head, reviewing.head);
    assert_eq!(saved.round, 0);
    let s = f.scenario();
    assert_eq!(s.reviews.len(), 1);
    assert!(s.posted_reviews.is_empty());
    assert!(s.pr.as_ref().unwrap().draft);
}
