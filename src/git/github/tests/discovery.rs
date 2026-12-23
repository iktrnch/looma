use super::*;

#[tokio::test]
async fn discovers_rechecks_and_never_merges() {
    let s = MockServer::start().await;
    let c = github(&s).await;
    Mock::given(method("GET"))
        .and(path("/repos/org/repo/pulls"))
        .and(query_param("head", "org:looma/x"))
        .and(query_param("state", "all"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{"number":7}])))
        .mount(&s)
        .await;
    get(&s, "pulls/7", pr()).await;
    get(
        &s,
        &format!("compare/{BASE}...{HEAD}"),
        json!({"status":"ahead","behind_by":0}),
    )
    .await;
    get(&s,&format!("commits/{HEAD}/check-runs"),json!({"total_count":1,"check_runs":[{"name":"CI","head_sha":HEAD,"status":"completed","conclusion":"success"}]})).await;
    get(&s, &format!("commits/{HEAD}/statuses"), json!([])).await;
    let pr = c.discover(&repo(), BRANCH, None).await.unwrap().unwrap();
    assert_eq!(pr.checks, Checks::Passed);
    assert_eq!(pr.mergeable, Some(true));
    assert!(writes(&s).await.is_empty());
}

#[tokio::test]
async fn rejects_fork_retarget_and_protected_push() {
    let s = MockServer::start().await;
    let c = app(&s.uri(), &[repo()]);
    assert!(matches!(
        c.publish(&repo(), "main", None, HEAD, "t", "b").await,
        Err(Fault::Block(_))
    ));
    assert!(s.received_requests().await.unwrap().is_empty());
    let legacy = github(&s).await;
    let mut existing = pr();
    existing["head"]["ref"] = json!("twillom/existing");
    existing["mergeable"] = json!(false);
    get(&s, "pulls/7", existing).await;
    assert_eq!(
        legacy
            .discover(&repo(), "twillom/existing", Some(7))
            .await
            .unwrap()
            .unwrap()
            .number,
        7
    );
    for (side, key, value) in [
        (
            "head",
            "repo",
            json!({"id":2,"name":"fork","url":"https://api.github.com/repos/someone/fork","full_name":"someone/fork"}),
        ),
        ("base", "ref", json!("other")),
    ] {
        let s = MockServer::start().await;
        let c = github(&s).await;
        let mut changed = pr();
        changed[side][key] = value;
        get(&s, "pulls/7", changed).await;
        assert!(matches!(
            c.discover(&repo(), BRANCH, Some(7)).await,
            Err(Fault::Block(_))
        ));
    }
}

#[tokio::test]
async fn closed_and_merged_are_distinct_even_without_ci_access() {
    for merged in [true, false] {
        let s = MockServer::start().await;
        let c = github(&s).await;
        let mut closed = pr();
        closed["merged"] = json!(merged);
        closed["state"] = json!("closed");
        closed["merge_commit_sha"] = json!(BASE);
        get(&s, "pulls/7", closed).await;
        let p = c.discover(&repo(), BRANCH, Some(7)).await.unwrap().unwrap();
        assert!(p.closed);
        assert_eq!(p.merged, merged);
        assert_eq!(p.merge_sha.as_deref(), merged.then_some(BASE));
    }
}

#[tokio::test]
async fn discovery_distinguishes_absent_ambiguous_and_unavailable_recorded_prs() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    let branch_search = || request("GET", "pulls").and(query_param("head", "org:looma/x"));
    next(&server, branch_search(), ok(json!([]))).await;
    branch_search()
        .respond_with(ok(json!([{"number":7},{"number":8}])))
        .expect(1)
        .mount(&server)
        .await;
    request("GET", "pulls/7")
        .respond_with(status(404))
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        github
            .discover(&repo(), BRANCH, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        github.discover(&repo(), BRANCH, None).await,
        Err(Fault::Block(_))
    ));
    assert!(matches!(
        github.discover(&repo(), BRANCH, Some(7)).await,
        Err(Fault::Block(_))
    ));
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn observation_rejects_invalid_identity_and_merge_metadata() {
    for (field, value, identity) in [
        ("/number", json!(42), true),
        ("/head/ref", json!("looma/different"), true),
        ("/base/repo/full_name", json!("other/repo"), true),
        ("/head/sha", json!("invalid"), false),
        ("/base/sha", json!("invalid"), false),
        ("/merged", json!(true), false),
        ("/merge_commit_sha", json!("invalid"), false),
        ("/merge_commit_sha", Value::Null, false),
    ] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        let mut snapshot = pr();
        if field == "/merge_commit_sha" {
            snapshot["state"] = json!("closed");
            snapshot["merged"] = json!(true);
            snapshot["merge_commit_sha"] = Value::Null;
        }
        *snapshot.pointer_mut(field).unwrap() = value;
        get(&server, "pulls/7", snapshot).await;
        let outcome = github.discover(&repo(), BRANCH, Some(7)).await;
        assert!(
            matches!(
                (identity, &outcome),
                (true, Err(Fault::Block(_))) | (false, Err(Fault::Retry(..)))
            ),
            "{field}: {outcome:?}"
        );
        assert!(writes(&server).await.is_empty());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

async fn ahead(server: &MockServer) {
    get(
        server,
        &format!("compare/{BASE}...{HEAD}"),
        json!({"status":"ahead","behind_by":0}),
    )
    .await;
}

fn run(name: &str, head: &str, state: &str, conclusion: &str) -> Value {
    json!({"name":name,"head_sha":head,"status":state,"conclusion":conclusion})
}

fn runs(items: Vec<Value>) -> Value {
    json!({"total_count":items.len(),"check_runs":items})
}

#[tokio::test]
async fn required_checks_gate_on_current_positive_evidence() {
    for (label, evidence, statuses, expected) in [
        ("missing", vec![], json!([]), Checks::Pending),
        (
            "queued",
            vec![run("CI", HEAD, "queued", "success")],
            json!([]),
            Checks::Pending,
        ),
        (
            "running",
            vec![run("CI", HEAD, "in_progress", "success")],
            json!([]),
            Checks::Pending,
        ),
        (
            "stale",
            vec![run("CI", BASE, "completed", "success")],
            json!([]),
            Checks::Pending,
        ),
        (
            "unrelated failure",
            vec![
                run("CI", HEAD, "completed", "success"),
                run("other", HEAD, "completed", "failure"),
            ],
            json!([]),
            Checks::Passed,
        ),
        (
            "shared name",
            vec![run("CI", HEAD, "completed", "success")],
            json!([{"context":"CI","state":"failure"}]),
            Checks::Failed(vec!["CI".into()]),
        ),
        (
            "latest status",
            vec![],
            json!([{"context":"CI","state":"success"},{"context":"CI","state":"failure"}]),
            Checks::Passed,
        ),
        (
            "required failure",
            vec![run("CI", HEAD, "completed", "failure")],
            json!([]),
            Checks::Failed(vec!["CI".into()]),
        ),
    ] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        get(&server, "pulls/7", pr()).await;
        ahead(&server).await;
        get(
            &server,
            &format!("commits/{HEAD}/check-runs"),
            runs(evidence),
        )
        .await;
        get(&server, &format!("commits/{HEAD}/statuses"), statuses).await;
        assert_eq!(
            github
                .discover(&repo(), BRANCH, Some(7))
                .await
                .unwrap()
                .unwrap()
                .checks,
            expected,
            "{label}"
        );
        assert!(writes(&server).await.is_empty());
    }
}

#[tokio::test]
async fn terminal_required_checks_trigger_failure_instead_of_waiting() {
    let mut mismatches = Vec::new();
    for conclusion in ["cancelled", "timed_out", "action_required"] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        get(&server, "pulls/7", pr()).await;
        ahead(&server).await;
        get(
            &server,
            &format!("commits/{HEAD}/check-runs"),
            runs(vec![run("CI", HEAD, "completed", conclusion)]),
        )
        .await;
        get(&server, &format!("commits/{HEAD}/statuses"), json!([])).await;
        let checks = github
            .discover(&repo(), BRANCH, Some(7))
            .await
            .unwrap()
            .unwrap()
            .checks;
        if checks != Checks::Failed(vec!["CI".into()]) {
            mismatches.push((conclusion, checks));
        }
    }
    let server = MockServer::start().await;
    let github = github(&server).await;
    get(&server, "pulls/7", pr()).await;
    ahead(&server).await;
    get(&server, &format!("commits/{HEAD}/check-runs"), runs(vec![])).await;
    get(
        &server,
        &format!("commits/{HEAD}/statuses"),
        json!([{"context":"CI","state":"error"}]),
    )
    .await;
    let checks = github
        .discover(&repo(), BRANCH, Some(7))
        .await
        .unwrap()
        .unwrap()
        .checks;
    if checks != Checks::Failed(vec!["CI".into()]) {
        mismatches.push(("commit status error", checks));
    }
    assert!(
        mismatches.is_empty(),
        "terminal conclusions should report Failed(CI): {mismatches:?}"
    );
}

#[tokio::test]
async fn skipped_and_neutral_checks_do_not_supply_positive_evidence() {
    for conclusion in ["skipped", "neutral"] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        get(&server, "pulls/7", pr()).await;
        ahead(&server).await;
        get(
            &server,
            &format!("commits/{HEAD}/check-runs"),
            runs(vec![run("CI", HEAD, "completed", conclusion)]),
        )
        .await;
        get(&server, &format!("commits/{HEAD}/statuses"), json!([])).await;
        let checks = github
            .discover(&repo(), BRANCH, Some(7))
            .await
            .unwrap()
            .unwrap()
            .checks;
        // The workflow requires positive CI evidence. The retry policy for these conclusions is unspecified.
        assert_ne!(checks, Checks::Passed, "{conclusion}");
    }
}

#[tokio::test]
async fn behind_base_does_not_accept_stale_ci() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    get(&server, "pulls/7", pr()).await;
    get(
        &server,
        &format!("compare/{BASE}...{HEAD}"),
        json!({"status":"diverged","behind_by":1}),
    )
    .await;
    let result = github
        .discover(&repo(), BRANCH, Some(7))
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(result.checks, Checks::Behind(reason) if reason.contains("main") && reason.contains("requeue"))
    );
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| !r.url.path().contains("/commits/"))
    );
}

#[tokio::test]
async fn check_pagination_recovers_then_reports_failed_and_passing_required_evidence() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    get(&server, "pulls/7", pr()).await;
    ahead(&server).await;
    let check_page =
        |page| request("GET", &format!("commits/{HEAD}/check-runs")).and(query_param("page", page));
    check_page("1").respond_with(ok(json!({"total_count":101,"check_runs":vec![run("unrelated",HEAD,"completed","failure");100]}))).expect(3).mount(&server).await;
    next(&server, check_page("2"), status(503)).await;
    next(
        &server,
        check_page("2"),
        ok(json!({"total_count":101,"check_runs":[run("CI",HEAD,"completed","failure")]})),
    )
    .await;
    check_page("2")
        .respond_with(ok(
            json!({"total_count":101,"check_runs":[run("CI",HEAD,"completed","success")]}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut repo = repo();
    repo.required_checks.push("lint".into());
    let statuses =
        |page| request("GET", &format!("commits/{HEAD}/statuses")).and(query_param("page", page));
    statuses("1")
        .respond_with(ok(json!(vec![
            json!({"context":"other","state":"failure"});
            100
        ])))
        .expect(2)
        .mount(&server)
        .await;
    statuses("2")
        .respond_with(ok(json!([{"context":"lint","state":"success"}])))
        .expect(2)
        .mount(&server)
        .await;
    assert!(matches!(
        github.discover(&repo, BRANCH, Some(7)).await,
        Err(Fault::Retry(..))
    ));
    for checks in [Checks::Failed(vec!["CI".into()]), Checks::Passed] {
        assert_eq!(
            github
                .discover(&repo, BRANCH, Some(7))
                .await
                .unwrap()
                .unwrap()
                .checks,
            checks
        );
    }
}

#[tokio::test]
async fn observation_rejects_changes_while_reading_checks() {
    for (field, value) in [
        ("/head/sha", json!(OTHER_HEAD)),
        ("/base/sha", json!(OTHER_HEAD)),
        ("/state", json!("closed")),
        ("/draft", json!(false)),
        ("/mergeable", json!(false)),
    ] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        next(&server, request("GET", "pulls/7"), ok(pr())).await;
        let mut changed = pr();
        *changed.pointer_mut(field).unwrap() = value;
        get(&server, "pulls/7", changed).await;
        ahead(&server).await;
        get(&server, &format!("commits/{HEAD}/check-runs"), runs(vec![])).await;
        get(
            &server,
            &format!("commits/{HEAD}/statuses"),
            json!([{"context":"CI","state":"success"}]),
        )
        .await;
        let outcome = github.discover(&repo(), BRANCH, Some(7)).await;
        assert!(
            matches!(outcome, Err(Fault::Changed)),
            "{field}: {outcome:?}"
        );
    }
}
