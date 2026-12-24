use crate::{
    git::git,
    harness::Harness,
    workflows::{approve, candidate, number, ready, text},
};

#[tokio::test]
async fn e2e_02_review_findings_refine_existing_pr() {
    Harness::run(2, 3, 5, async |h| {
        h.issue(
            "one",
            "Todo",
            "Create consistent output",
            &["change", "change"],
            &["fail", "pass"],
        );
        h.delegate("one").await;
        let first = candidate(h, "one", None).await;
        let head = text(&first["head"]);
        let pr = number(&first);
        h.ci(pr, head, "success").await;
        let second = candidate(h, "one", Some(head)).await;
        assert_eq!(number(&second), pr);
        let dev = h.turns("one", "developer");
        assert_eq!(dev.len(), 2);
        assert_eq!(dev[0]["thread"], dev[1]["thread"]);
        assert_eq!(
            dev[1]["context"]["review_findings"][0]["requested_change"],
            "Stabilize the format"
        );
        assert!(
            text(&h.github.data.lock().unwrap().reviews[0].1["comments"][0]["body"])
                .contains("Use a stable output format")
        );
        h.ci(pr, head, "success").await;
        h.absent("one", "old CI leaves new review pending", |job| {
            job["phase"] == "AwaitingCI" && h.turns("one", "reviewer").len() == 1
        })
        .await;
        let ready = approve(h, "one", &second).await;
        let reviews = h.turns("one", "reviewer");
        assert_eq!(reviews.len(), 2);
        assert_eq!(reviews[0]["thread"], reviews[1]["thread"]);
        assert_eq!(first["work"]["sandbox"], ready["work"]["sandbox"]);
        assert_eq!(h.sandbox.data.lock().unwrap().created.len(), 1);
        assert_eq!(h.github.data.lock().unwrap().prs.len(), 1);
        h.absent("one", "Looma review events cause no extra turns", |_| {
            h.turns("one", "developer").len() == 2 && h.turns("one", "reviewer").len() == 2
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn e2e_03_failed_ci_reworks_before_review() {
    Harness::run(2, 1, 5, async |h| {
        h.issue(
            "one",
            "Todo",
            "Pass build",
            &["change", "change"],
            &["pass"],
        );
        h.delegate("one").await;
        let first = candidate(h, "one", None).await;
        let head = text(&first["head"]);
        h.ci(number(&first), head, "failure").await;
        let second = candidate(h, "one", Some(head)).await;
        let turn = &h.turns("one", "developer")[1];
        let context = text(&turn["context"]["handoff"]);
        assert!(
            context.contains(head)
                && context.contains("build failed")
                && context.contains("/checks")
        );
        assert!(h.turns("one", "reviewer").is_empty());
        approve(h, "one", &second).await;
        assert!(
            h.github
                .data
                .lock()
                .unwrap()
                .reviews
                .iter()
                .all(|(_, r)| r["commit_id"] != head)
        );
    })
    .await;
}

#[tokio::test]
async fn e2e_03_ci_budget_exhaustion_preserves_work() {
    Harness::run(2, 1, 5, async |h| {
        h.issue("one", "Todo", "Pass build", &["change", "change"], &[]);
        h.delegate("one").await;
        let first = candidate(h, "one", None).await;
        h.ci(number(&first), text(&first["head"]), "failure").await;
        let second = candidate(h, "one", Some(text(&first["head"]))).await;
        let head = text(&second["head"]);
        h.ci(number(&second), head, "failure").await;
        let job = h
            .wait("one", "blocked status and CI limit error", |job| {
                job["phase"] == "Blocked"
                    && h.status("one") == "Blocked"
                    && h.activity("one", "error", "CI rework limit reached")
            })
            .await;
        assert!(
            h.worker(&job)
                .join("workspace/checkout/feature.txt")
                .is_file()
        );
        assert_eq!(
            h.github.data.lock().unwrap().current(number(&second))["head"]["sha"],
            head
        );
        h.ci(number(&second), head, "failure").await;
        h.absent("one", "CI budget stays exhausted after redelivery", |job| {
            job["phase"] == "Blocked"
                && h.turns("one", "developer").len() == 2
                && h.turns("one", "reviewer").is_empty()
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn e2e_07_human_commit_is_synchronized_without_development() {
    Harness::run(2, 3, 5, async |h| {
        let initial = ready(h, "one", &["change"], &["pass", "pass"]).await;
        let branch = text(&initial["work"]["branch"]);
        let pr = number(&initial);
        let upstream = h.tmp.path().join("upstream");
        let remote = h.tmp.path().join("remote.git");
        git(&upstream, &["fetch", remote.to_str().unwrap(), branch]);
        git(&upstream, &["switch", "-c", "human-revision", "FETCH_HEAD"]);
        std::fs::write(upstream.join("human.txt"), "authored by a human").unwrap();
        git(&upstream, &["add", "human.txt"]);
        git(&upstream, &["commit", "-m", "Human revision"]);
        let head = git(&upstream, &["rev-parse", "HEAD"]);
        git(
            &upstream,
            &[
                "push",
                remote.to_str().unwrap(),
                &format!("HEAD:refs/heads/{branch}"),
            ],
        );
        let event = h
            .github
            .data
            .lock()
            .unwrap()
            .event("synchronize", false, pr);
        h.github_hook("pull_request", &event).await;
        let revised = candidate(h, "one", Some(text(&initial["head"]))).await;
        assert_eq!(revised["head"], head);
        assert!(revised["approved_spec"].is_null());
        assert_eq!(
            git(
                &h.worker(&revised).join("workspace/checkout"),
                &["rev-parse", "HEAD"]
            ),
            head
        );
        approve(h, "one", &revised).await;
        assert_eq!(h.turns("one", "developer").len(), 1);
        let reviewer = h.turns("one", "reviewer");
        assert_eq!(reviewer.len(), 2);
        assert_eq!(reviewer[0]["thread"], reviewer[1]["thread"]);
        assert_eq!(reviewer[1]["checkout_head"], head);
        assert!(text(&reviewer[1]["context"]["diff"]).contains("authored by a human"));
        assert_eq!(git(&remote, &["rev-parse", branch]), head);
    })
    .await;
}

#[tokio::test]
async fn e2e_12_review_budget_exhaustion_preserves_unapproved_work() {
    Harness::run(2, 3, 2, async |h| {
        h.issue(
            "one",
            "Todo",
            "Satisfy review",
            &["change", "change"],
            &["fail", "fail"],
        );
        h.delegate("one").await;
        let first = candidate(h, "one", None).await;
        h.ci(number(&first), text(&first["head"]), "success").await;
        let second = candidate(h, "one", Some(text(&first["head"]))).await;
        let pr = number(&second);
        let head = text(&second["head"]);
        h.ci(pr, head, "success").await;
        let blocked = h
            .wait(
                "one",
                "review round limit blocks with a Linear session error",
                |job| {
                    job["phase"] == "Blocked"
                        && h.status("one") == "Blocked"
                        && h.activity("one", "error", "review budget exhausted")
                },
            )
            .await;
        assert!(
            h.worker(&blocked)
                .join("workspace/checkout/feature.txt")
                .is_file()
        );
        assert!(blocked["approved_spec"].is_null());
        let self_review = {
            let github = h.github.data.lock().unwrap();
            let mut event = github.event("submitted", true, pr);
            event["review"] = github.reviews.last().unwrap().1.clone();
            event
        };
        h.github_hook("pull_request_review", &self_review).await;
        h.ci(pr, head, "success").await;
        h.absent(
            "one",
            "duplicate events leave failed review budget exhausted",
            |job| {
                let github = h.github.data.lock().unwrap();
                job["phase"] == "Blocked"
                    && github.current(pr)["draft"] == true
                    && github.reviews.len() == 2
                    && github
                        .reviews
                        .iter()
                        .all(|(_, r)| text(&r["body"]).contains("Independent review · Fail"))
                    && h.turns("one", "reviewer").len() == 2
                    && h.turns("one", "developer").len() == 2
            },
        )
        .await;
    })
    .await;
}
