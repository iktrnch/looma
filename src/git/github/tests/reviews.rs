use super::*;

#[tokio::test]
async fn review_uses_the_reviewed_commit_and_reconciles_a_lost_response() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    let saved = Arc::new(Mutex::new(None::<Value>));
    let read = saved.clone();
    Mock::given(method("GET"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(move |_: &Request| {
            let review = read.lock().unwrap();
            ResponseTemplate::new(200).set_body_json(if let Some(review) = &*review {
                json!([{"id":8,"node_id":"R_8","html_url":"https://github.com/org/repo/pull/7#pullrequestreview-8","commit_id":HEAD,"body":review["body"],"state":"COMMENTED","user":account("looma[bot]","Bot")}])
            } else {
                json!([])
            })
        })
        .expect(3)
        .mount(&server)
        .await;
    get(&server, "pulls/7", pr()).await;
    get(
        &server,
        "pulls/7/files",
        json!([{
            "filename":"src/lib.rs","status":"modified","additions":2,"deletions":1,"changes":3,
            "contents_url":"https://api.github.com/repos/org/repo/contents/src/lib.rs",
            "patch":"@@ -9,2 +9,3 @@\n before\n-old\n+new\n+another"
        }]),
    )
    .await;
    let write = saved.clone();
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(move |req: &Request| {
            *write.lock().unwrap() = Some(req.body_json().unwrap());
            lost()
        })
        .expect(1)
        .mount(&server)
        .await;
    let review = crate::engine::types::review(&json!({
        "schema_version":1,"head_sha":HEAD,"base_sha":BASE,"verdict":"fail",
        "summary":"Two findings","limitations":[],
        "findings":[
            {"id":"F1-3","severity":"high","title":"Single line","path":"src/lib.rs","line_start":9,"line_end":9,"evidence":"e","impact":"i","requested_change":"r"},
            {"id":"F1-1","severity":"high","title":"Inline","path":"src/lib.rs","line_start":10,"line_end":11,"evidence":"e","impact":"i","requested_change":"r"},
            {"id":"F1-2","severity":"high","title":"Outside patch","path":"src/lib.rs","line_start":42,"line_end":42,"evidence":"e","impact":"i","requested_change":"r"}
        ]
    }).to_string(), HEAD, BASE).unwrap();
    let observed = draft_pr(true);
    assert!(matches!(
        github
            .submit_review(&repo(), BRANCH, &observed, "stable", &review)
            .await,
        Err(Fault::Retry(..))
    ));
    github
        .submit_review(&repo(), BRANCH, &observed, "stable", &review)
        .await
        .unwrap();
    github
        .submit_review(&repo(), BRANCH, &observed, "stable", &review)
        .await
        .unwrap();
    let posted = saved.lock().unwrap().clone().unwrap();
    assert_eq!(posted["commit_id"], HEAD);
    assert_eq!(posted["event"], "COMMENT");
    let comments = posted["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0]["line"], 9);
    assert_eq!(comments[0]["side"], "RIGHT");
    assert!(comments[0].get("start_line").is_none());
    assert_eq!(comments[1]["line"], 11);
    assert_eq!(comments[1]["start_line"], 10);
    assert_eq!(comments[1]["start_side"], "RIGHT");
    assert!(posted["body"].as_str().unwrap().contains(BASE));
    assert_eq!(writes(&server).await.len(), 1);
    assert!(posted["body"].as_str().unwrap().contains("Outside patch"));
}

fn verdict(value: Verdict) -> Review {
    Review {
        schema_version: 1,
        head_sha: HEAD.into(),
        base_sha: BASE.into(),
        verdict: value,
        summary: "Independent findings".into(),
        limitations: vec![],
        findings: vec![],
    }
}

fn posted_review(id: usize, commit: &str, body: &str, author: Value) -> Value {
    json!({"id":id,"node_id":"R","html_url":"https://example.invalid","user":author,"commit_id":commit,"body":body,"state":"COMMENTED"})
}

const REVIEWS: &str = "pulls/7/reviews";
const MARKER: &str = "<!-- looma-review:stable -->";

#[tokio::test]
async fn review_dispatches_verdict_for_human_pr_and_comments_on_app_pr() {
    for (login, kind, verdict, event) in [
        ("alice", "User", Verdict::Pass, "APPROVE"),
        ("alice", "User", Verdict::Fail, "REQUEST_CHANGES"),
        ("looma[bot]", "Bot", Verdict::Pass, "COMMENT"),
        ("looma[bot]", "Bot", Verdict::Fail, "COMMENT"),
    ] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        let mut current = pr();
        current["user"] = account(login, kind);
        get(&server, "pulls/7", current).await;
        get(&server, REVIEWS, json!([])).await;
        request("POST", REVIEWS)
            .and(body_partial_json(json!({"event":event,"commit_id":HEAD})))
            .respond_with(ok(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        github
            .submit_review(
                &repo(),
                BRANCH,
                &draft_pr(true),
                "stable",
                &self::verdict(verdict),
            )
            .await
            .unwrap();
        let mutations = writes(&server).await;
        let review: Value = mutations[0].body_json().unwrap();
        assert!(review["body"].as_str().unwrap().contains(BASE));
        assert!(review["body"].as_str().unwrap().ends_with(MARKER));
    }
}

#[tokio::test]
async fn matching_app_review_is_reused_on_a_later_page() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    for (page, items) in [
        (
            "1",
            json!(
                (0..100)
                    .map(|id| posted_review(
                        id + 1,
                        OTHER_HEAD,
                        MARKER,
                        account("looma[bot]", "Bot")
                    ))
                    .collect::<Vec<_>>()
            ),
        ),
        (
            "2",
            json!([posted_review(
                101,
                HEAD,
                MARKER,
                account("looma[bot]", "Bot")
            )]),
        ),
    ] {
        request("GET", REVIEWS)
            .and(query_param("page", page))
            .respond_with(ok(items))
            .expect(1)
            .mount(&server)
            .await;
    }
    github
        .submit_review(
            &repo(),
            BRANCH,
            &draft_pr(true),
            "stable",
            &verdict(Verdict::Pass),
        )
        .await
        .unwrap();
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn unrelated_review_marker_does_not_suppress_independent_review() {
    let mut suppressed = Vec::new();
    for (login, kind) in [("alice", "User"), ("unrelated[bot]", "Bot")] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        get(&server, "pulls/7", pr()).await;
        get(
            &server,
            REVIEWS,
            json!([posted_review(8, HEAD, MARKER, account(login, kind))]),
        )
        .await;
        request("POST", REVIEWS)
            .respond_with(ok(json!({})))
            .mount(&server)
            .await;
        github
            .submit_review(
                &repo(),
                BRANCH,
                &draft_pr(true),
                "stable",
                &verdict(Verdict::Pass),
            )
            .await
            .unwrap();
        if writes(&server).await.len() != 1 {
            suppressed.push(login);
        }
    }
    assert!(
        suppressed.is_empty(),
        "matching markers from unrelated authors suppressed independent review: {suppressed:?}"
    );
}

#[tokio::test]
async fn old_revision_marker_does_not_suppress_review_and_failed_submission_can_retry() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    get(&server, "pulls/7", pr()).await;
    get(
        &server,
        REVIEWS,
        json!([posted_review(
            8,
            OTHER_HEAD,
            MARKER,
            account("looma[bot]", "Bot")
        )]),
    )
    .await;
    next(&server, request("POST", REVIEWS), status(503)).await;
    request("POST", REVIEWS)
        .and(body_partial_json(json!({"commit_id":HEAD})))
        .respond_with(ok(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    let review = verdict(Verdict::Pass);
    assert!(matches!(
        github
            .submit_review(&repo(), BRANCH, &draft_pr(true), "stable", &review)
            .await,
        Err(Fault::Retry(..))
    ));
    github
        .submit_review(&repo(), BRANCH, &draft_pr(true), "stable", &review)
        .await
        .unwrap();
    assert_eq!(writes(&server).await.len(), 2);
}

#[tokio::test]
async fn stale_or_non_draft_review_is_rejected_before_submission() {
    for (field, value) in [
        ("/head/sha", json!(OTHER_HEAD)),
        ("/base/sha", json!(OTHER_HEAD)),
        ("/state", json!("closed")),
        ("/draft", json!(false)),
    ] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        get(&server, REVIEWS, json!([])).await;
        let mut current = pr();
        *current.pointer_mut(field).unwrap() = value;
        get(&server, "pulls/7", current).await;
        let result = github
            .submit_review(
                &repo(),
                BRANCH,
                &draft_pr(true),
                "stable",
                &verdict(Verdict::Fail),
            )
            .await;
        assert!(matches!(result, Err(Fault::Changed)), "{field}: {result:?}");
        assert!(writes(&server).await.is_empty());
    }
}
