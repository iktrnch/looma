use crate::{
    git::git,
    harness::Harness,
    workflows::{approve, assert_remote_draft, candidate, number, text},
};

#[tokio::test]
async fn e2e_01_backlog_to_human_merge() {
    Harness::run(2, 3, 5, async |h| {
        h.issue(
            "one",
            "Backlog",
            "Create a feature file",
            &["change"],
            &["pass"],
        );
        h.delegate("one").await;
        assert!(h.activity("one", "thought", "Looma received the request"));
        h.absent("one", "delegated Backlog issue remains inactive", |job| {
            job.is_null() && h.sandbox.data.lock().unwrap().created.is_empty()
        })
        .await;
        h.move_issue("one", "Todo").await;
        let draft = candidate(h, "one", None).await;
        assert_eq!(h.status("one"), "In Progress");
        assert!(h.turns("one", "reviewer").is_empty());
        h.settled_delivery("one", None).await;
        h.github
            .data
            .lock()
            .unwrap()
            .ci(number(&draft), text(&draft["head"]), "success");
        h.absent(
            "one",
            "CI evidence without its webhook leaves review pending",
            |job| job["phase"] == "AwaitingCI" && h.turns("one", "reviewer").is_empty(),
        )
        .await;
        assert_remote_draft(h, &draft);
        let complete = approve(h, "one", &draft).await;
        let developer = h.turns("one", "developer");
        let reviewer = h.turns("one", "reviewer");
        assert_eq!((developer.len(), reviewer.len()), (1, 1));
        assert_ne!(developer[0]["thread"], reviewer[0]["thread"]);
        assert_eq!(developer[0]["sandbox"], reviewer[0]["sandbox"]);
        assert_eq!(
            reviewer[0]["context"]["pull_request"]["checks_passed"],
            true
        );
        assert_eq!(reviewer[0]["checkout_head"], complete["head"]);
        let pr = number(&complete);
        {
            let g = h.github.data.lock().unwrap();
            assert_eq!(g.prs.len(), 1);
            assert_eq!(g.current(pr)["merged"], false);
            assert!(
                git(
                    &g.remote,
                    &["show", &format!("{}:feature.txt", text(&complete["head"]))]
                )
                .contains("one revision")
            );
        }
        assert_eq!(h.sandbox.data.lock().unwrap().created.len(), 1);
        h.merge("one", pr).await;
        h.absent(
            "one",
            "merged issue stays terminal with no new work",
            |job| {
                job["phase"] == "Merged"
                    && h.turns("one", "developer").len() == 1
                    && h.sandbox.data.lock().unwrap().workers.is_empty()
            },
        )
        .await;
    })
    .await;
}
