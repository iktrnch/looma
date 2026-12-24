use crate::{
    git::git,
    harness::Harness,
    workflows::{approve, candidate, held, number, ready, steer_pr, text},
};

#[tokio::test]
async fn e2e_10_two_workers_isolate_active_workflows() {
    concurrency(2).await;
}

#[tokio::test]
async fn e2e_10_one_worker_queues_second_workflow() {
    concurrency(1).await;
}

async fn concurrency(workers: usize) {
    Harness::run(workers, 3, 5, async |h| {
        let original_a = ready(h, "A", &["change", "hold"], &["pass", "pass"]).await;
        let (event, _) = h.github.data.lock().unwrap().comment(
            number(&original_a),
            "Update the alpha feature",
            false,
        );
        h.github_hook("issue_comment", &event).await;
        let a = held(h, "A").await;
        h.issue("B", "Todo", "Feature for beta", &["change"], &["pass"]);
        h.delegate("B").await;
        let feedback = "Alpha only: keep the existing output fields";
        steer_pr(h, "A", &a, feedback).await;

        let b_ready = if workers == 1 {
            h.absent("B", "second issue waits behind active first issue", |_| {
                h.turns("B", "developer").is_empty()
            })
            .await;
            h.release(&a);
            None
        } else {
            let b = candidate(h, "B", None).await;
            let ready = approve(h, "B", &b).await;
            assert_eq!(h.checkpoint("A").await["attempt"], a["attempt"]);
            assert_eq!(h.turns("A", "reviewer").len(), 1);
            assert_eq!(h.checkpoint("A").await["pr"]["head"], original_a["head"]);
            h.release(&a);
            Some(ready)
        };

        let a = candidate(h, "A", Some(text(&original_a["head"]))).await;
        let b = match b_ready {
            Some(ready) => ready,
            None => candidate(h, "B", None).await,
        };
        let b = if b["phase"] == "ReadyForHuman" {
            b
        } else {
            approve(h, "B", &b).await
        };
        let a = approve(h, "A", &a).await;
        for key in ["head", "session", "reviewer_thread", "pr", "work"] {
            assert_ne!(a[key], b[key], "{key}");
        }
        assert_eq!(a["remote"], b["remote"]);
        assert_eq!(a["issue"]["id"], "A");
        assert_eq!(b["issue"]["id"], "B");
        assert_eq!(h.sandbox.data.lock().unwrap().created.len(), 2);
        assert_eq!(h.github.data.lock().unwrap().prs.len(), 2);
        for (issue, job, other) in [("A", &a, "B"), ("B", &b, "A")] {
            let reviewer = h.turns(issue, "reviewer");
            assert_eq!(reviewer.len(), if issue == "A" { 2 } else { 1 });
            let reviewer = reviewer.last().unwrap();
            assert_eq!(reviewer["checkout_head"], job["head"]);
            assert_eq!(reviewer["context"]["pull_request"]["number"], number(job));
            assert!(h.activity(issue, "thought", &format!("working on {issue}")));
            assert!(!h.activity(issue, "thought", &format!("working on {other}")));
        }
        let steering: Vec<_> = h
            .trace()
            .into_iter()
            .filter(|event| event["kind"] == "turn/steer")
            .collect();
        assert_eq!(steering.len(), 1);
        assert_eq!(steering[0]["thread"], a["session"]);
        let b_developer = h.turns("B", "developer");
        assert_eq!(b_developer.len(), 1);
        assert!(!b_developer[0]["context"].to_string().contains(feedback));
        // Close both remote PRs before delivering either webhook so that a base
        // change cannot race a simulated human action.
        let (event_a, event_b) = {
            let mut github = h.github.data.lock().unwrap();
            (github.merge(number(&a)), github.merge(number(&b)))
        };
        h.github_hook("pull_request", &event_a).await;
        h.github_hook("pull_request", &event_b).await;
        for issue in ["A", "B"] {
            h.wait(
                issue,
                "merged concurrent issue cleaned independently",
                |job| {
                    job["phase"] == "Merged" && job["cleaned"] == true && h.status(issue) == "Done"
                },
            )
            .await;
        }
        assert!(h.sandbox.data.lock().unwrap().workers.is_empty());
        let remote = h.tmp.path().join("remote.git");
        for job in [&a, &b] {
            git(
                &remote,
                &["merge-base", "--is-ancestor", text(&job["head"]), "main"],
            );
        }
    })
    .await;
}
