use crate::{
    git::git,
    harness::Harness,
    workflows::{approve, candidate, number, text},
};

#[tokio::test]
async fn e2e_08_restart_resumes_ci_and_original_linear_session() {
    Harness::run(2, 3, 5, async |h| {
        h.issue("one", "Todo", "Persist workflow", &["change"], &["pass"]);
        h.delegate("one").await;
        let draft = candidate(h, "one", None).await;
        let delivery = h.settled_delivery("one", None).await;
        h.restart().await;
        // The first maintenance tick can run on startup. Let it observe pending CI.
        h.settled_delivery("one", Some(&delivery)).await;
        let session = sqlx::query_scalar::<_, String>(
            "SELECT session_id FROM linear_sessions WHERE issue_id='one'",
        )
        .fetch_one(h.store.pool())
        .await
        .unwrap();
        assert_eq!(session, "session-one");
        let reopened = h.checkpoint("one").await;
        for field in ["work", "session", "pr", "head"] {
            assert_eq!(reopened[field], draft[field], "checkpoint field {field}");
        }
        let complete = approve(h, "one", &reopened).await;
        assert_eq!(h.turns("one", "developer").len(), 1);
        assert_eq!(h.sandbox.data.lock().unwrap().created.len(), 1);
        assert_eq!(h.github.data.lock().unwrap().prs.len(), 1);
        h.merge("one", number(&complete)).await;
        assert!(h.activity("one", "response", "pull request was merged"));
    })
    .await;
}

#[tokio::test]
async fn e2e_09_recovers_pr_after_lost_creation_response() {
    uncertain_publication(false).await;
}

#[tokio::test]
async fn e2e_09_recovers_uncertain_publication_after_restart() {
    uncertain_publication(true).await;
}

async fn uncertain_publication(restart: bool) {
    Harness::run(2, 3, 5, async |h| {
        let gate = restart.then(|| std::sync::Arc::new(tokio::sync::Notify::new()));
        {
            let mut github = h.github.data.lock().unwrap();
            github.lose_create = true;
            github.hold_create = gate.clone();
        }
        h.issue(
            "one",
            "Todo",
            "Recover uncertain write",
            &["change"],
            &["pass"],
        );
        h.delegate("one").await;
        if let Some(gate) = gate {
            let pending = h
                .wait(
                    "one",
                    "remote created PR while the controller awaits the lost response",
                    |job| {
                        job["phase"] == "Publishing"
                            && h.github.data.lock().unwrap().lost_created.is_some()
                    },
                )
                .await;
            assert!(pending["pr"].is_null());
            h.restart().await;
            gate.notify_one();
        }
        let draft = candidate(h, "one", None).await;
        assert_eq!(
            h.github.data.lock().unwrap().lost_created,
            Some(number(&draft))
        );
        approve(h, "one", &draft).await;
        assert_eq!(h.github.data.lock().unwrap().prs.len(), 1);
        assert_eq!(h.turns("one", "developer").len(), 1);
        assert_eq!(
            git(
                &h.tmp.path().join("remote.git"),
                &[
                    "rev-list",
                    "--count",
                    &format!("main..{}", text(&draft["head"]))
                ]
            ),
            "1"
        );
    })
    .await;
}
