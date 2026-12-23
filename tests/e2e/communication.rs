use crate::{
    harness::Harness,
    workflows::{approve, assert_remote_draft, candidate, held, number, ready, steer_pr, text},
};

#[tokio::test]
async fn e2e_04_clarification_reaches_retained_thread() {
    Harness::run(2, 3, 5, async |h| {
        h.issue(
            "one",
            "Todo",
            "Choose an output format",
            &["question", "change"],
            &["pass"],
        );
        h.delegate("one").await;
        let waiting = h
            .wait("one", "one clarification comment and elicitation", |job| {
                job["phase"] == "WaitingForHuman"
                    && job["clarification"]["comment_id"].is_string()
                    && h.activity("one", "elicitation", "clarification comment")
            })
            .await;
        let parent = text(&waiting["clarification"]["comment_id"]);
        h.reply("one", parent, "other-answer", "outsider", "Use XML")
            .await;
        h.absent("one", "outsider reply leaves clarification open", |job| {
            job["phase"] == "WaitingForHuman" && h.turns("one", "developer").len() == 1
        })
        .await;
        h.reply(
            "one",
            parent,
            "human-answer",
            "human",
            "Use compact JSON with sorted keys",
        )
        .await;
        let draft = candidate(h, "one", None).await;
        let developer = h.turns("one", "developer");
        assert_eq!(developer.len(), 2);
        assert_eq!(developer[0]["thread"], developer[1]["thread"]);
        assert_eq!(
            developer[1]["context"]["clarifications"][0]["answer"],
            "Use compact JSON with sorted keys"
        );
        assert!(
            h.linear
                .data
                .lock()
                .unwrap()
                .reactions
                .iter()
                .any(|r| r["commentId"] == "human-answer" && r["emoji"] == "👍")
        );
        approve(h, "one", &draft).await;
        assert_eq!(
            h.linear
                .data
                .lock()
                .unwrap()
                .comments
                .iter()
                .filter(|c| text(&c["body"]).contains("Which output format should we use?"))
                .count(),
            1
        );
    })
    .await;
}

#[tokio::test]
async fn e2e_05_discussion_preserves_approval_and_deduplicates() {
    Harness::run(2, 3, 5, async |h| {
        let initial = ready(h, "one", &["change", "explain"], &["pass"]).await;
        let pr = number(&initial);
        let question = "Why choose the explicit format over the compact format?";
        let (event, id) = h.github.data.lock().unwrap().comment(pr, question, false);
        h.github_hook("issue_comment", &event).await;
        h.wait("one", "a reply to the human PR question", |_| {
            h.github.data.lock().unwrap().comments.iter().any(|(_, c)| {
                c["user"]["type"] == "Bot" && text(&c["body"]).contains("uses an explicit format")
            })
        })
        .await;
        let turns = h.turns("one", "developer");
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0]["thread"], turns[1]["thread"]);
        assert_eq!(turns[1]["context"]["github_feedback"][0]["body"], question);
        assert_eq!(
            turns[1]["context"]["github_feedback"][0]["id"],
            format!("comment-{id}")
        );
        h.github_hook("issue_comment", &event).await;
        h.absent(
            "one",
            "app reply and redelivery preserve readiness and produce one logical reply",
            |job| {
                let g = h.github.data.lock().unwrap();
                g.prs.len() == 1
                    && g.comments.len() == 2
                    && g.checks.len() == 1
                    && g.reviews.len() == 1
                    && g.current(pr)["draft"] == false
                    && g.current(pr)["head"]["sha"] == initial["head"]
                    && job["phase"] == "ReadyForHuman"
                    && job["approved_spec"] == initial["approved_spec"]
                    && h.turns("one", "developer").len() == 2
                    && h.turns("one", "reviewer").len() == 1
            },
        )
        .await;
    })
    .await;
}

#[tokio::test]
async fn e2e_06_human_code_request_requires_fresh_evidence() {
    Harness::run(2, 3, 5, async |h| {
        let initial = ready(h, "one", &["change", "change"], &["pass", "pass"]).await;
        let pr = number(&initial);
        let old = text(&initial["head"]);
        let request = "Change feature.txt to use the second format";
        let (event, _) = h.github.data.lock().unwrap().comment(pr, request, false);
        h.github_hook("issue_comment", &event).await;
        let revised = candidate(h, "one", Some(old)).await;
        assert!(revised["approved_spec"].is_null());
        assert_eq!(number(&revised), pr);
        let turns = h.turns("one", "developer");
        assert_eq!(turns[0]["thread"], turns[1]["thread"]);
        assert_eq!(turns[1]["context"]["github_feedback"][0]["body"], request);
        h.github_hook("issue_comment", &event).await;
        let sync = h.github.data.lock().unwrap().event("synchronize", true, pr);
        h.github_hook("pull_request", &sync).await;
        h.github_hook("pull_request", &sync).await;
        h.ci(pr, old, "success").await;
        h.absent("one", "stale events cannot approve the new draft", |job| {
            job["phase"] == "AwaitingCI"
                && job["approved_spec"].is_null()
                && h.turns("one", "reviewer").len() == 1
        })
        .await;
        assert_remote_draft(h, &revised);
        let complete = approve(h, "one", &revised).await;
        h.github_hook("issue_comment", &event).await;
        let authored = h.github.data.lock().unwrap().outbox.clone();
        assert!(authored.iter().any(|(kind, _)| *kind == "issue_comment"));
        for (kind, authored_event) in authored {
            h.github_hook(kind, &authored_event).await;
        }
        h.absent(
            "one",
            "redelivery after readiness causes no extra turn",
            |job| {
                job["phase"] == "ReadyForHuman"
                    && job["head"] == complete["head"]
                    && h.turns("one", "developer").len() == 2
                    && h.turns("one", "reviewer").len() == 2
            },
        )
        .await;
    })
    .await;
}

#[tokio::test]
async fn e2e_11_sidebar_redirects_while_developer_is_active() {
    Harness::run(2, 3, 5, async |h| {
        h.issue("one", "Todo", "Implement the feature", &["hold"], &["pass"]);
        h.delegate("one").await;
        let job = held(h, "one").await;
        h.prompt("one", "Use the explicit protocol format", false).await;
        h.wait("one", "sidebar directs the assignee to PR or issue discussion", |_| {
            h.activity("one", "response", "Use the GitHub PR for implementation feedback or the Linear issue for requirements.")
        }).await;
        h.absent("one", "sidebar redirect leaves the original turn active", |current| {
            current["attempt"] == job["attempt"]
                && h.turns("one", "developer").len() == 1
                && h.trace().iter().all(|event| event["kind"] != "turn/steer")
        }).await;
        h.release(&job);
        let draft = candidate(h, "one", None).await;
        approve(h, "one", &draft).await;
    }).await;
}

#[tokio::test]
async fn e2e_11_github_feedback_steers_the_active_turn() {
    Harness::run(2, 3, 5, async |h| {
        let original = ready(h, "one", &["change", "hold"], &["pass", "pass"]).await;
        let (event, _) = h.github.data.lock().unwrap().comment(
            number(&original),
            "Update the feature output",
            false,
        );
        h.github_hook("issue_comment", &event).await;
        let job = held(h, "one").await;
        assert_eq!(job["session"], original["session"]);
        steer_pr(
            h,
            "one",
            &job,
            "Keep the explicit protocol format in the update",
        )
        .await;
        h.release(&job);
        let draft = candidate(h, "one", Some(text(&original["head"]))).await;
        approve(h, "one", &draft).await;
        assert_eq!(number(&draft), number(&original));
        assert_eq!(h.turns("one", "developer").len(), 2);
    })
    .await;
}

#[tokio::test]
async fn e2e_11_stop_sends_graceful_interrupt_and_requeue_resumes() {
    Harness::run(2, 3, 5, async |h| {
        h.issue(
            "one",
            "Todo",
            "Preserve partial work",
            &["hold", "change"],
            &["pass"],
        );
        h.delegate("one").await;
        let job = held(h, "one").await;
        let initial = h.turns("one", "developer")[0].clone();
        h.prompt("one", "Stop", true).await;
        h.wait(
            "one",
            "stop cancels workflow and closes Linear session",
            |j| j["phase"] == "Cancelled" && h.activity("one", "response", "Stopped"),
        )
        .await;
        let interrupted = h.trace().iter().any(|event| {
            event["kind"] == "turn/interrupt" && event["thread"] == initial["thread"]
                && event["turn"] == initial["turn"]
        });
        let checkout = h.worker(&job).join("workspace/checkout");
        assert!(checkout.join("feature.txt").is_file());
        assert!(h.github.data.lock().unwrap().prs.is_empty());
        h.prompt(
            "one",
            "An ordinary notification must not restart work",
            false,
        )
        .await;
        h.absent("one", "ordinary prompt cannot restart stopped work", |j| {
            j["phase"] == "Cancelled"
                && h.turns("one", "developer").len() == 1
                && h.github.data.lock().unwrap().prs.is_empty()
        })
        .await;
        h.move_issue("one", "Todo").await;
        let draft = candidate(h, "one", None).await;
        let complete = approve(h, "one", &draft).await;
        assert_eq!(complete["work"]["sandbox"], job["work"]["sandbox"]);
        assert_eq!(complete["session"], job["session"]);
        assert_eq!(h.turns("one", "developer").len(), 2);
        assert!(interrupted, "Cancellation and requeue completed, but Stop omitted turn/interrupt for the original active turn");
    })
    .await;
}
