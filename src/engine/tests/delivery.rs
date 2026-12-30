//! Delivery, routing and restart boundaries with the real queue and database.
use super::*;
use crate::scheduling::{Dispatch, now};

async fn during_run(engine: &Engine, work: impl Future<Output = ()>) {
    let shutdown = CancellationToken::new();
    let daemon = engine.run(shutdown.clone());
    tokio::pin!(daemon);
    tokio::select! {
        result = &mut daemon => panic!("engine exited before the delivery: {result:?}"),
        result = timeout(Duration::from_secs(12), work) => result.expect("delivery deadline exceeded"),
    }
    shutdown.cancel();
    timeout(Duration::from_secs(2), daemon)
        .await
        .unwrap()
        .unwrap();
}

impl Fixture {
    pub(super) async fn wait_for_github_handled(&self, issue: &str, ids: &[&str]) {
        timeout(Duration::from_secs(5), async {
            loop {
                let job = self.store.checkpoint(issue).await.unwrap().unwrap();
                if ids.iter().all(|id| job.github_handled.contains(*id)) {
                    assert_eq!(job.github_handled.len(), ids.len());
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("GitHub feedback was not checkpointed before shutdown");
    }

    pub(super) async fn assert_reopened_github_handled(&self, issue: &str, ids: &[&str]) {
        self.store.close().await;
        let reopened = Store::open(&self.cfg.service.database).await.unwrap();
        let job = reopened.checkpoint(issue).await.unwrap().unwrap();
        assert_eq!(
            job.github_handled,
            ids.iter().map(|id| (*id).to_owned()).collect()
        );
    }
}

#[tokio::test]
async fn a_stopped_checkpoint_does_not_resume_from_an_ordinary_event_after_restart() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let draft = f.start_cycle(&engine, Phase::AwaitingCI).await;
    let issue_id = draft.issue.id.clone();
    for _ in 0..2 {
        engine
            .route(IssueNotification::StopRequested {
                issue_id: issue_id.clone(),
            })
            .await
            .unwrap();
        f.deliver(&engine).await.unwrap();
    }
    let stopped = f.job().await;
    assert_eq!(stopped.phase, Phase::Cancelled);
    assert_eq!(stopped.session, draft.session);
    assert_eq!(stopped.work.path, draft.work.path);
    assert_eq!(
        f.scenario()
            .activities
            .iter()
            .filter(|a| a.contains("Stopped."))
            .count(),
        1
    );
    drop(engine);

    let engine = f.start().await;
    f.deliver(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::Cancelled);
    engine.route(f.issue_event()).await.unwrap();
    f.deliver(&engine).await.unwrap();
    let after = f.job().await;
    assert_eq!(
        after.phase,
        Phase::Cancelled,
        "ordinary issue event resumed stopped checkout; attempts={:?}",
        f.scenario().attempt_ids
    );
    assert_eq!(f.scenario().publishes, 1);
    assert_eq!(f.scenario().attempt_ids.len(), 1);

    engine
        .route(comment_event(&issue_id, None, "human"))
        .await
        .unwrap();
    engine
        .route(IssueNotification::SessionCreated { issue_id })
        .await
        .unwrap();
    let pr = draft.pr.unwrap();
    engine
        .route_github(f.github(Event::Checks(pr.head)))
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    assert_eq!(f.job().await.phase, Phase::Cancelled);
    assert_eq!(f.scenario().attempt_ids.len(), 1);

    {
        let mut s = f.scenario();
        let pr = s.pr.as_mut().unwrap();
        pr.closed = true;
        pr.merged = true;
        pr.merge_sha = Some(pr.head.clone());
    }
    engine
        .route_github(f.github(Event::Pull(pr.number)))
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    let merged = f.job().await;
    assert_eq!(merged.phase, Phase::Merged);
    assert!(merged.cleaned && !draft.work.path.exists());
}

#[tokio::test]
async fn a_human_todo_move_requeues_a_stopped_checkpoint_after_restart() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let draft = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    let issue_id = draft.issue.id.clone();
    engine
        .route(IssueNotification::StopRequested {
            issue_id: issue_id.clone(),
        })
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    drop(engine);

    let engine = f.start().await;
    engine
        .route(IssueNotification::StopRequested { issue_id })
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    assert_eq!(
        f.scenario()
            .activities
            .iter()
            .filter(|activity| activity.contains("Stopped."))
            .count(),
        1
    );

    f.scenario().issue.state = state("Todo");
    for (state_changed, human_routing_change) in [(true, false), (false, true), (true, true)] {
        let IssueNotification::IssueChanged { issue, .. } = f.issue_event() else {
            unreachable!()
        };
        engine
            .route(IssueNotification::IssueChanged {
                issue,
                removed: false,
                state_changed,
                human_routing_change,
            })
            .await
            .unwrap();
        f.deliver(&engine).await.unwrap();
        if !state_changed || !human_routing_change {
            assert_eq!(f.job().await.phase, Phase::Cancelled);
            assert_eq!(f.scenario().developers.len(), 1);
        }
    }
    let resumed = f.deliver_until(&engine, Phase::ReadyForHuman).await;
    assert_eq!(f.scenario().developers.len(), 2);
    assert_eq!(resumed.work.path, draft.work.path);
    assert_eq!(resumed.work.branch, draft.work.branch);
    assert_eq!(resumed.session, draft.session);
    assert_eq!(resumed.reviewer_thread, draft.reviewer_thread);
    assert_eq!(resumed.pr.unwrap().number, draft.pr.unwrap().number);
}

#[tokio::test]
async fn stop_before_first_delivery_requires_an_explicit_queue_move() {
    let f = Fixture::new().await;
    f.scenario().issue.state = state("In Progress");
    let engine = f.start().await;
    engine.route(f.issue_event()).await.unwrap();
    let issue_id = f.scenario().issue.id.clone();
    engine
        .route(IssueNotification::StopRequested { issue_id })
        .await
        .unwrap();
    f.deliver(&engine).await.unwrap();
    assert!(f.store.jobs().await.unwrap().is_empty());
    assert!(f.scenario().attempt_ids.is_empty());

    f.scenario().issue.state = state("Todo");
    let IssueNotification::IssueChanged { issue, .. } = f.issue_event() else {
        unreachable!()
    };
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
    assert_eq!(f.job().await.phase, Phase::Publishing);
    assert_eq!(f.scenario().developers.len(), 1);
}

#[tokio::test]
async fn pending_github_input_survives_a_failed_checkpoint_read_before_dispatch() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.start_cycle(&engine, Phase::ReadyForHuman).await;
    f.scenario().no_edit = true;
    let message = github_message(
        "queued-before-outage",
        Thread::Comment(8),
        "Why this index?",
    );
    engine
        .route_github(f.github(Event::Discussion(7, Box::new(message))))
        .await
        .unwrap();

    f.store.hide_checkpoints().await;
    assert!(f.deliver(&engine).await.is_err());
    f.store.restore_checkpoints().await;

    f.store.reject_github_checkpoint().await;
    assert!(f.deliver(&engine).await.is_err());
    assert!(f.job().await.github_pending.is_empty());
    assert!(f.scenario().github_replies.is_empty());
    f.store.allow_github_checkpoint().await;

    f.deliver(&engine).await.unwrap();
    let job = f.job().await;
    assert_eq!(job.phase, Phase::ReadyForHuman);
    assert!(
        job.github_handled.contains("queued-before-outage"),
        "redelivery succeeded but dropped the previously routed GitHub message"
    );
    assert_eq!(f.scenario().github_replies.len(), 1);
}

#[tokio::test]
async fn routing_outage_does_not_discard_discussion_already_queued_for_a_developer() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let ready = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    let handled = ["first", "during"];
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let mut s = f.scenario();
        s.no_edit = true;
        s.prompt_turn = Some((Role::Developer, entered.clone(), release.clone()));
    }
    let github = engine.github_event_sender();
    github
        .send(f.github(Event::Discussion(
            7,
            Box::new(github_message(
                "first",
                Thread::Comment(8),
                "Why this index?",
            )),
        )))
        .await
        .unwrap();
    during_run(&engine, async {
        entered.notified().await;
        {
            let mut s = f.scenario();
            s.issue_fault = Some((
                s.issue_reads + 1,
                Fault::Retry("authoritative read unavailable".into(), None),
            ));
        }
        github
            .send(f.github(Event::Discussion(
                7,
                Box::new(github_message(
                    "during",
                    Thread::Comment(9),
                    "Why this order?",
                )),
            )))
            .await
            .unwrap();
        wait_for(&f, |s| s.issue_fault.is_none()).await;
        release.notify_one();
        f.wait_for_github_handled(&ready.issue.id, &handled).await;
    })
    .await;
    drop(engine);
    f.assert_reopened_github_handled(&ready.issue.id, &handled)
        .await;
    let s = f.scenario();
    assert!(s.steered.is_empty());
    assert_eq!(
        s.github_replies
            .iter()
            .map(|(m, _, _)| m.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "during"]
    );
    assert_eq!(s.developers.len(), 3);
    assert_eq!(s.reviews.len(), 1);
}

#[tokio::test]
async fn restored_wake_keeps_distinct_events_and_the_session_creation_after_a_retry() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let ready = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    f.scenario().activities.clear();
    f.scenario().no_edit = true;
    let first = github_message("first", Thread::Comment(8), "First question");
    let next = github_message("next", Thread::Comment(9), "Second question");
    engine
        .route(IssueNotification::SessionCreated {
            issue_id: ready.issue.id.clone(),
        })
        .await
        .unwrap();
    engine
        .route_github(f.github(Event::Discussion(7, Box::new(first.clone()))))
        .await
        .unwrap();

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let mut s = f.scenario();
        s.issue_pause = Some((entered.clone(), release.clone()));
        s.issue_fault = Some((
            s.issue_reads + 1,
            Fault::Retry("tracker read unavailable".into(), None),
        ));
    }
    let delivery = f.deliver(&engine);
    let arrivals = async {
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        engine
            .route_github(f.github(Event::Discussion(7, Box::new(next))))
            .await
            .unwrap();
        engine
            .route_github(f.github(Event::Discussion(7, Box::new(first))))
            .await
            .unwrap();
        release.notify_one();
    };
    let (result, ()) = tokio::join!(delivery, arrivals);
    assert!(matches!(
        result.unwrap_err().downcast_ref::<Fault>(),
        Some(Fault::Retry(..))
    ));
    f.deliver(&engine).await.unwrap();
    f.deliver(&engine).await.unwrap();
    let s = f.scenario();
    assert_eq!(
        s.github_replies
            .iter()
            .map(|(m, _, _)| m.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "next"]
    );
    assert_eq!(
        s.activities
            .iter()
            .filter(|a| a.contains("ready for human review"))
            .count(),
        1
    );
    assert_eq!(s.reviews.len(), 1);
}

#[tokio::test]
async fn restart_during_control_cooldown_retries_the_first_read_without_another_wake() {
    let mut f = Fixture::new().await;
    f.cfg.service.poll_interval_seconds = 60;
    f.cfg.workflow.max_transient_retries = 0;
    let issue = f.scenario().issue.id.clone();
    let entered = Arc::new(tokio::sync::Notify::new());
    f.scenario().issue_pause = Some((entered.clone(), Arc::default()));
    let first = f.start().await;
    first.event_sender().send(f.issue_event()).await.unwrap();
    during_run(&first, entered.notified()).await;
    drop(first);
    assert!(f.store.checkpoint(&issue).await.unwrap().is_none());
    let (id, status, attempts) = f.store.delivery(&issue).await.unwrap();
    assert_eq!((status.as_str(), attempts), ("Running", 0));

    let until = now() + 3;
    f.store.defer("control", until).await.unwrap();
    let restarted = f.start().await;
    during_run(&restarted, async {
        sleep(Duration::from_millis(300)).await;
        assert_eq!(f.scenario().issue_reads, 1);
        assert_eq!(
            f.store.delivery(&issue).await.unwrap(),
            (id.clone(), "Pending".into(), 0)
        );
        wait_for(&f, |s| s.issue_reads > 1).await;
        assert!(now() >= until);
        loop {
            let (current, status, attempts) = f.store.delivery(&issue).await.unwrap();
            assert_eq!(current, id);
            if status == "Completed" {
                assert_eq!(attempts, 1);
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(f.store.checkpoint(&issue).await.unwrap().is_some());
    })
    .await;
}

#[tokio::test]
async fn control_cooldown_and_maintenance_resume_a_saved_job_without_another_webhook() {
    let mut f = Fixture::new().await;
    f.cfg.service.poll_interval_seconds = 1;
    let engine = f.start().await;
    let candidate = f.start_cycle(&engine, Phase::Publishing).await;
    {
        let mut s = f.scenario();
        s.issue_fault = Some((s.issue_reads + 1, Fault::RateLimited(Some(120))));
    }
    f.deliver(&engine).await.unwrap();
    let before_restart = f.store.cooldown("control").await.unwrap().unwrap();
    assert!(before_restart >= now() + 115);
    drop(engine);
    let engine = f.start().await;
    assert_eq!(
        engine.store.cooldown("control").await.unwrap(),
        Some(before_restart)
    );
    let task = Dispatch::new(candidate.issue.id.clone());
    assert_eq!(
        engine.advance(&task, false).await.unwrap(),
        crate::scheduling::Outcome::Deferred
    );
    assert_eq!(f.job().await.phase, Phase::Publishing);
    assert_eq!(f.scenario().publishes, 0);

    // Let the saved policy expire without sleeping for wall-clock time.
    f.store.expire_control().await;
    assert!(f.store.cooldown("control").await.unwrap().is_none());
    during_run(&engine, async {
        wait_for(&f, |s| {
            s.activities
                .iter()
                .any(|a| a.contains("ready for human review"))
        })
        .await;
    })
    .await;
    let ready = f.job().await;
    assert_eq!(ready.phase, Phase::ReadyForHuman);
    assert_eq!(ready.work.path, candidate.work.path);
    assert_eq!(ready.session, candidate.session);
    assert_eq!((ready.round, ready.ci_rounds), (1, 0));
    assert_eq!(f.scenario().publishes, 1);
}

#[tokio::test]
async fn later_wake_runs_after_the_active_delivery_releases_its_key() {
    let mut f = Fixture::new().await;
    f.cfg.service.max_concurrent_issues = 1;
    // No maintenance scan can rescue the wake within the assertion deadline.
    f.cfg.service.poll_interval_seconds = 60;
    let engine = f.start().await;
    let ready = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    let handled = ["first", "followup"];
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let mut s = f.scenario();
        s.no_edit = true;
        s.reject_steering = true;
        s.prompt_turn = Some((Role::Developer, entered.clone(), release.clone()));
    }
    let github = engine.github_event_sender();
    github
        .send(f.github(Event::Discussion(
            7,
            Box::new(github_message(
                "first",
                Thread::Comment(8),
                "Why this index?",
            )),
        )))
        .await
        .unwrap();
    during_run(&engine, async {
        entered.notified().await;
        // The message cannot steer this turn and must survive for a new delivery.
        let mut message = github_message("later", Thread::Comment(9), "What about revisions?");
        message.author = "bob".into();
        engine
            .route_github(f.github(Event::Discussion(7, Box::new(message))))
            .await
            .unwrap();
        let followup = github_message("followup", Thread::Comment(10), "What about ordering?");
        engine
            .route_github(f.github(Event::Discussion(7, Box::new(followup))))
            .await
            .unwrap();
        // The runner rejects steering. Only a subsequent delivery can answer.
        release.notify_one();
        f.wait_for_github_handled(&ready.issue.id, &handled).await;
    })
    .await;
    drop(engine);
    f.assert_reopened_github_handled(&ready.issue.id, &handled)
        .await;
    let s = f.scenario();
    assert_eq!(
        s.github_replies
            .iter()
            .map(|(m, _, _)| m.id.as_str())
            .collect::<Vec<_>>(),
        ["first", "followup"]
    );
    assert!(s.steered.is_empty());
    assert_eq!(s.developers.len(), 3);
    assert_eq!(s.reviews.len(), 1);
    assert_eq!(s.pr.as_ref().unwrap().head, ready.head.unwrap());
}

#[tokio::test]
async fn sqlite_reopens_complete_checkpoints_and_keeps_issues_independent() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let mut job = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    job.notice("pending status report".into());
    job.work.sandbox = Some("retained-sandbox".into());
    job.attempt = Some((Role::Developer, "attempt-id".into()));
    job.ci_rounds = 2;
    job.queue_github([github_message(
        "saved",
        Thread::Comment(12),
        "Pending feedback",
    )]);
    f.store.save(&job).await.unwrap();

    let mut second = job.clone();
    second.issue.id = "second".into();
    second.phase = Phase::Claimed;
    f.store.save(&second).await.unwrap();
    let deployment = f.store.deployment().await.unwrap();
    assert!(f.store.checkpoint("absent").await.unwrap().is_none());
    drop(engine);
    let db = f.cfg.service.database.clone();
    let separate = f._dir.path().join("independent.sqlite");
    drop(f.store);
    let store = Store::open(&db).await.unwrap();
    assert_eq!(store.deployment().await.unwrap(), deployment);
    assert_ne!(
        Store::open(&separate)
            .await
            .unwrap()
            .deployment()
            .await
            .unwrap(),
        deployment
    );
    assert_eq!(store.jobs().await.unwrap().len(), 2);
    assert_eq!(
        store.checkpoint("second").await.unwrap().unwrap().phase,
        Phase::Claimed
    );
    let reopened = store.checkpoint(&job.issue.id).await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(reopened).unwrap(),
        serde_json::to_value(job).unwrap()
    );
}

#[tokio::test]
async fn a_completed_delivery_can_be_scheduled_again() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let task = Dispatch::new("probe-redelivery".into());
    f.store.seed_delivery(task.clone(), 2).await;
    during_run(&engine, async {
        timeout(Duration::from_secs(5), async {
            loop {
                if f.store
                    .delivery(&task.issue)
                    .await
                    .is_some_and(|(_, status, _)| status == "Completed")
                {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        engine.store.seed_delivery(task, 2).await;
        wait_for(&f, |s| {
            s.probe_calls.get("probe-redelivery") == Some(&2) && s.probe_active == 0
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn scheduler_dispatches_coalesced_issue_wakes_in_priority_order() {
    let mut f = Fixture::new().await;
    f.cfg.service.max_concurrent_issues = 1;
    let engine = f.start().await;
    let issue = f.scenario().issue.clone();
    for (id, priority) in [
        ("probe-unset", 0),
        ("probe-low", 3),
        ("probe-high", 1),
        ("probe-high", 1),
    ] {
        engine
            .route(issue_event(&Issue {
                id: id.into(),
                priority,
                ..issue.clone()
            }))
            .await
            .unwrap();
    }

    during_run(&engine, async {
        wait_for(&f, |s| s.probe_order.len() == 3 && s.probe_active == 0).await;
    })
    .await;
    assert_eq!(
        f.scenario().probe_order,
        ["probe-high", "probe-low", "probe-unset"]
    );
}

#[tokio::test]
async fn separately_queued_issues_keep_priority_while_the_worker_is_busy() {
    let mut f = Fixture::new().await;
    f.cfg.service.max_concurrent_issues = 1;
    f.cfg.service.poll_interval_seconds = 60;
    let engine = f.start().await;
    let issue = f.scenario().issue.clone();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    f.scenario().issue_pause = Some((entered.clone(), release.clone()));
    let events = engine.event_sender();
    events.send(f.issue_event()).await.unwrap();
    during_run(&engine, async {
        entered.notified().await;
        for (id, priority) in [
            ("probe-low", 4),
            ("probe-high", 1),
            ("probe-unset", 0),
            ("probe-medium", 2),
        ] {
            events
                .send(issue_event(&Issue {
                    id: id.into(),
                    priority,
                    ..issue.clone()
                }))
                .await
                .unwrap();
            // Force separate enqueue transactions before releasing the only slot.
            while f.store.delivery(id).await.is_none() {
                sleep(Duration::from_millis(10)).await;
            }
        }
        release.notify_one();
        wait_for(&f, |s| s.probe_order.len() == 4 && s.probe_active == 0).await;
    })
    .await;
    assert_eq!(
        f.scenario().probe_order,
        ["probe-high", "probe-medium", "probe-low", "probe-unset"]
    );
}

#[tokio::test]
async fn exhausted_delivery_budget_does_not_immediately_enqueue_the_same_failed_wake_again() {
    let mut f = Fixture::new().await;
    f.cfg.workflow.max_transient_retries = 1;
    f.cfg.service.poll_interval_seconds = 60;
    let engine = f.start().await;
    let ready = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    // Keep each acknowledgement even if a later wake replaces the delivery.
    f.store.record_failed_attempts().await;
    {
        let mut s = f.scenario();
        s.issue_unavailable = true;
        s.issue_pause = Some((entered.clone(), release.clone()));
    }
    engine
        .route(comment_event(&ready.issue.id, None, "human"))
        .await
        .unwrap();
    let delivery_id = || async { f.store.delivery(&ready.issue.id).await.map(|(id, _, _)| id) };
    during_run(&engine, async {
        entered.notified().await;
        let original = delivery_id().await.unwrap();
        release.notify_one();
        let attempts = timeout(Duration::from_secs(5), async {
            loop {
                let attempts = f.store.failed_attempts(&original).await;
                if attempts.iter().any(|(used, max)| used >= max) {
                    break attempts;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the original delivery did not exhaust its retry budget");
        assert_eq!(attempts, [(1, 2), (2, 2)]);
        // Wait across several dispatch ticks, well before periodic maintenance.
        let replacement = timeout(Duration::from_secs(3), async {
            loop {
                if let Some(current) = delivery_id().await
                    && current != original
                {
                    break current;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .ok();
        let saved = f.job().await;
        assert_eq!(saved.phase, Phase::ReadyForHuman);
        assert_eq!(
            (saved.round, saved.ci_rounds),
            (ready.round, ready.ci_rounds)
        );
        assert_eq!(f.scenario().attempt_ids.len(), 2);
        assert!(
            replacement.is_none(),
            "exhausted delivery replaced by {replacement:?} without new input"
        );

        f.scenario().issue_unavailable = false;
        engine
            .github_event_sender()
            .send(f.github(Event::Discussion(
                7,
                Box::new(github_message(
                    "recovery",
                    Thread::Comment(8),
                    "Why this index?",
                )),
            )))
            .await
            .unwrap();
        f.wait_for_github_handled(&ready.issue.id, &["recovery"])
            .await;
        assert_ne!(delivery_id().await, Some(original));
    })
    .await;
}

#[tokio::test]
async fn input_coalesced_before_execution_shares_the_queued_retry_budget() {
    let mut f = Fixture::new().await;
    f.cfg.workflow.max_transient_retries = 0;
    f.cfg.service.poll_interval_seconds = 60;
    let engine = f.start().await;
    let ready = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    let discussion = |id, comment| {
        f.github(Event::Discussion(
            7,
            Box::new(github_message(
                id,
                Thread::Comment(comment),
                "Why this index?",
            )),
        ))
    };
    let delivery = || async { f.store.delivery(&ready.issue.id).await.unwrap() };

    engine.route_github(discussion("first", 8)).await.unwrap();
    let task = engine.signals.lock().unwrap().pending[&ready.issue.id]
        .task
        .clone();
    f.store.seed_delivery(task, 1).await;
    let (original, status, attempts) = delivery().await;
    assert_eq!((status.as_str(), attempts), ("Pending", 0));
    engine.route_github(discussion("second", 9)).await.unwrap();
    {
        let mut s = f.scenario();
        s.no_edit = true;
        s.issue_fault = Some((
            s.issue_reads + 2,
            Fault::Retry("tracker unavailable after GitHub checkpoint".into(), None),
        ));
    }

    during_run(&engine, async {
        timeout(Duration::from_secs(5), async {
            loop {
                let (id, status, attempts) = delivery().await;
                assert_eq!(id, original);
                if status == "Exhausted" {
                    assert_eq!(attempts, 1);
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let saved = f.job().await;
        assert_eq!(
            saved
                .github_pending
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        sleep(Duration::from_secs(1)).await;
        assert_eq!(delivery().await.0, original);
        assert!(f.scenario().github_replies.is_empty());

        engine
            .github_event_sender()
            .send(discussion("recovery", 10))
            .await
            .unwrap();
        f.wait_for_github_handled(&ready.issue.id, &["first", "second", "recovery"])
            .await;
        assert_ne!(delivery().await.0, original);
    })
    .await;
}

#[tokio::test]
async fn new_input_during_the_last_attempt_reopens_only_its_delivery() {
    let mut f = Fixture::new().await;
    f.cfg.workflow.max_transient_retries = 0;
    f.cfg.service.poll_interval_seconds = 60;
    let engine = f.start().await;
    let ready = f.start_cycle(&engine, Phase::ReadyForHuman).await;
    enqueue(&f.store, "probe-unrelated").await;
    f.store.exhaust_delivery("probe-unrelated").await;

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let mut s = f.scenario();
        s.no_edit = true;
        s.issue_pause = Some((entered.clone(), release.clone()));
        s.issue_fault = Some((
            s.issue_reads + 1,
            Fault::Retry("tracker unavailable".into(), None),
        ));
    }
    let discussion = |id, comment| {
        f.github(Event::Discussion(
            7,
            Box::new(github_message(
                id,
                Thread::Comment(comment),
                "Why this index?",
            )),
        ))
    };
    engine.route_github(discussion("first", 8)).await.unwrap();
    during_run(&engine, async {
        entered.notified().await;
        engine.route_github(discussion("later", 9)).await.unwrap();
        release.notify_one();
        f.wait_for_github_handled(&ready.issue.id, &["first", "later"])
            .await;
    })
    .await;

    let unrelated = f.store.exhausted_attempts("probe-unrelated").await;
    assert_eq!(unrelated, 4);
}

#[tokio::test]
async fn routing_retry_waits_for_the_control_cooldown() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let reads = f.scenario().issue_reads;
    f.scenario().issue_fault = Some((reads + 1, Fault::RateLimited(Some(120))));

    during_run(&engine, async {
        engine
            .event_sender()
            .send(f.sidebar("limited", "human"))
            .await
            .unwrap();
        wait_for(&f, |s| s.issue_reads == reads + 1).await;
        sleep(Duration::from_secs(1)).await;
        assert_eq!(f.scenario().issue_reads, reads + 1);
        assert!(f.store.cooldown("control").await.unwrap().unwrap() >= now() + 115);

        f.store.expire_control().await;
        wait_for(&f, |s| {
            s.activities.iter().any(|a| a.contains("Use the GitHub PR"))
        })
        .await;
        assert_eq!(f.scenario().issue_reads, reads + 2);
    })
    .await;
}

#[tokio::test]
async fn temporary_queue_write_failure_keeps_a_routed_issue_due() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    let events = engine.event_sender();
    f.store.reject_enqueue().await;

    during_run(&engine, async {
        events.send(f.issue_event()).await.unwrap();
        // Same-channel FIFO makes this response evidence that the previous
        // issue-change routing and its scheduling attempt have returned.
        events.send(f.sidebar("barrier", "human")).await.unwrap();
        wait_for(&f, |s| {
            s.activities.iter().any(|a| a.contains("Use the GitHub PR"))
        })
        .await;
        assert!(f.store.jobs().await.unwrap().is_empty());
        f.store.allow_enqueue().await;
        wait_for(&f, |s| {
            s.activities
                .iter()
                .any(|a| a.contains("ready for human review"))
        })
        .await;
    })
    .await;
    assert_eq!(f.job().await.phase, Phase::ReadyForHuman);
    assert_eq!(f.scenario().developers.len(), 1);
}

#[tokio::test]
async fn a_transient_routing_failure_does_not_lose_an_in_process_clarification_reply() {
    let f = Fixture::new().await;
    let engine = f.start().await;
    f.scenario().developer_questions = 1;
    let waiting = f.start_cycle(&engine, Phase::WaitingForHuman).await;
    let parent = waiting
        .clarification
        .as_ref()
        .unwrap()
        .comment_id
        .as_deref()
        .unwrap();
    reply(&f, parent, "human", false, "Use stable ordering.");
    let events = engine.event_sender();

    f.store.hide_checkpoints().await;
    let mut recovered = false;
    during_run(&engine, async {
        events
            .send(comment_event(&waiting.issue.id, Some(parent), "human"))
            .await
            .unwrap();
        events.send(f.sidebar("barrier", "human")).await.unwrap();
        wait_for(&f, |s| {
            s.activities.iter().any(|a| a.contains("Use the GitHub PR"))
        })
        .await;
        f.store.restore_checkpoints().await;
        recovered = timeout(Duration::from_secs(3), wait_for(&f, |s| s.reply_reads == 1))
            .await
            .is_ok();
        if !recovered {
            // Prove the accepted author and thread can progress once the same
            // input is delivered again.
            events
                .send(comment_event(&waiting.issue.id, Some(parent), "human"))
                .await
                .unwrap();
        }
        wait_for(&f, |s| s.developers.len() == 2).await;
    })
    .await;
    assert_eq!(f.scenario().reply_reads, 1);
    assert!(
        recovered,
        "the original in-process reply required a second webhook to resume"
    );
}
