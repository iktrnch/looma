use super::*;
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, method, path, query_param},
};

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BRANCH: &str = "looma/x";
fn repo() -> Repo {
    Repo {
        key: "repo".into(),
        linear_team_id: "t".into(),
        linear_project_id: "p".into(),
        github_repo: "org/repo".into(),
        clone_url: "".into(),
        base_branch: "main".into(),
        required_checks: vec!["CI".into()],
    }
}

fn pr() -> Value {
    json!({"id":7,"url":"https://api.github.com/repos/org/repo/pulls/7","number":7,"state":"open","merged":false,"mergeable":true,"html_url":"https://github.com/org/repo/pull/7",
 "head":{"repo":{"id":1,"name":"repo","url":"https://api.github.com/repos/org/repo","full_name":"org/repo"},"ref":BRANCH,"sha":HEAD},"base":{"repo":{"id":1,"name":"repo","url":"https://api.github.com/repos/org/repo","full_name":"org/repo"},"ref":"main","sha":BASE}})
}

async fn get(server: &MockServer, route: &str, body: Value) {
    Mock::given(method("GET"))
        .and(header("authorization", "Bearer api-key"))
        .and(path(format!("/repos/org/repo/{route}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

#[tokio::test]
async fn discovers_rechecks_and_never_merges() {
    let s = MockServer::start().await;
    let c = Github::at("api-key".into(), &s.uri()).unwrap();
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
    assert!(
        s.received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.method == "GET")
    );
}

#[tokio::test]
async fn timeout_after_create_is_discovered_before_retry() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let s = MockServer::start().await;
    let mut c = Github::at("api-key".into(), &s.uri()).unwrap();
    let committed = Arc::new(AtomicBool::new(false));
    let discover = committed.clone();
    Mock::given(method("GET"))
        .and(path("/repos/org/repo/pulls"))
        .respond_with(move |_: &Request| {
            ResponseTemplate::new(200).set_body_json(if discover.load(Ordering::SeqCst) {
                json!([{"number":7}])
            } else {
                json!([])
            })
        })
        .expect(2)
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls"))
        .and(wiremock::matchers::body_json(
            json!({"title":"A-1","body":"b","head":BRANCH,"base":"main"}),
        ))
        .respond_with(move |_: &Request| {
            committed.store(true, Ordering::SeqCst);
            ResponseTemplate::new(201)
                .set_body_json(pr())
                .set_delay(Duration::from_secs(2))
        })
        .expect(1)
        .mount(&s)
        .await;
    let mut found = pr();
    found["title"] = json!("A-1");
    found["body"] = json!("b");
    found["mergeable"] = json!(false);
    get(&s, "pulls/7", found).await;
    c.deadline = Duration::from_millis(300);
    assert!(matches!(
        c.publish(&repo(), BRANCH, "A-1", "b").await,
        Err(Fault::Retry(..))
    ));
    let result = c.publish(&repo(), BRANCH, "A-1", "b").await.unwrap();
    assert_eq!(result.number, 7);
    assert_eq!(result.mergeable, Some(false));
}

#[tokio::test]
async fn rejects_fork_retarget_and_protected_push() {
    let s = MockServer::start().await;
    let c = Github::at("api-key".into(), &s.uri()).unwrap();
    assert!(matches!(
        c.publish(&repo(), "main", "t", "b").await,
        Err(Fault::Block(_))
    ));
    for (side, key, value) in [
        (
            "head",
            "repo",
            json!({"id":2,"name":"fork","url":"https://api.github.com/repos/someone/fork","full_name":"someone/fork"}),
        ),
        ("base", "ref", json!("other")),
    ] {
        let mut changed = pr();
        changed[side][key] = value;
        get(&s, "pulls/7", changed).await;
        assert!(matches!(
            c.discover(&repo(), BRANCH, Some(7)).await,
            Err(Fault::Block(_))
        ));
        s.reset().await;
    }
}

#[tokio::test]
async fn closed_and_merged_are_distinct_even_without_ci_access() {
    for merged in [true, false] {
        let s = MockServer::start().await;
        let c = Github::at("api-key".into(), &s.uri()).unwrap();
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
async fn checks_gate_requires_current_complete_positive_evidence() {
    let s = MockServer::start().await;
    let c = Github::at("api-key".into(), &s.uri()).unwrap();
    for (state, result, sha, name, expected) in [
        ("completed", "skipped", HEAD, "CI", Checks::Pending),
        ("completed", "timed_out", HEAD, "CI", Checks::Pending),
        ("queued", "success", HEAD, "CI", Checks::Pending),
        ("in_progress", "success", HEAD, "CI", Checks::Pending),
        ("completed", "success", BASE, "CI", Checks::Pending),
        ("completed", "success", HEAD, "other", Checks::Pending),
        (
            "completed",
            "failure",
            HEAD,
            "CI",
            Checks::Failed(vec!["CI".into()]),
        ),
    ] {
        get(&s, "pulls/7", pr()).await;
        get(
            &s,
            &format!("compare/{BASE}...{HEAD}"),
            json!({"status":"ahead","behind_by":0}),
        )
        .await;
        get(&s,&format!("commits/{HEAD}/check-runs"),json!({"total_count":1,"check_runs":[{"name":name,"head_sha":sha,"status":state,"conclusion":result}]})).await;
        get(&s, &format!("commits/{HEAD}/statuses"), json!([])).await;
        let p = c.discover(&repo(), BRANCH, Some(7)).await.unwrap().unwrap();
        assert_eq!(p.checks, expected);
        s.reset().await;
    }
    get(&s, "pulls/7", pr()).await;
    get(
        &s,
        &format!("compare/{BASE}...{HEAD}"),
        json!({"status":"diverged","behind_by":1}),
    )
    .await;
    assert!(
        matches!(c.discover(&repo(),BRANCH,Some(7)).await.unwrap().unwrap().checks, Checks::Behind(reason) if reason.contains("main") && reason.contains("requeue"))
    );
}

#[tokio::test]
async fn honors_rate_headers_and_drops_error_bodies() {
    let s = MockServer::start().await;
    let c = Github::at("api-key".into(), &s.uri()).unwrap();
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403).insert_header("Retry-After", "42"))
        .mount(&s)
        .await;
    assert!(matches!(
        c.doctor(&repo()).await,
        Err(Fault::RateLimited(Some(42)))
    ));
    s.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403).set_body_string("api-key"))
        .mount(&s)
        .await;
    let err = c.doctor(&repo()).await.unwrap_err();
    assert!(matches!(err, Fault::Block(_)));
    assert!(!err.to_string().contains("api-key"));
}

#[tokio::test]
async fn pr_change_while_reading_checks_invalidates_observation() {
    let s = MockServer::start().await;
    let c = Github::at("api-key".into(), &s.uri()).unwrap();
    Mock::given(path("/repos/org/repo/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pr()))
        .up_to_n_times(1)
        .mount(&s)
        .await;
    let mut changed = pr();
    changed["head"]["sha"] = json!("cccccccccccccccccccccccccccccccccccccccc");
    get(&s, "pulls/7", changed).await;
    get(
        &s,
        &format!("compare/{BASE}...{HEAD}"),
        json!({"status":"ahead","behind_by":0}),
    )
    .await;
    get(
        &s,
        &format!("commits/{HEAD}/check-runs"),
        json!({"total_count":0,"check_runs":[]}),
    )
    .await;
    get(
        &s,
        &format!("commits/{HEAD}/statuses"),
        json!([{"context":"CI","state":"success"},{"context":"CI","state":"failure"}]),
    )
    .await;
    assert!(matches!(
        c.discover(&repo(), BRANCH, Some(7)).await,
        Err(Fault::Changed)
    ));
}

#[test]
fn branch_validation_retains_existing_pull_request_refs() {
    let repo = repo();
    assert!(validate_branch(&repo, "looma/existing").is_ok());
    assert!(validate_branch(&repo, "twillom/existing").is_ok());
    assert!(validate_branch(&repo, "other/existing").is_err());
}

#[tokio::test]
async fn reads_pull_request_discussion_inline_comments_and_reviews() {
    let s = MockServer::start().await;
    let c = Github::at("api-key".into(), &s.uri()).unwrap();
    get(
        &s,
        "issues/7/comments",
        json!([
            {"id":1,"body":"Check empty input","user":{"type":"User"}},
            {"id":2,"body":"Build started","user":{"type":"Bot"}}
        ]),
    )
    .await;
    get(&s, "pulls/7/comments", json!([
        {"id":1,"body":"This path still drops values","path":"src/lib.rs","line":17,"user":{"type":"User"}}
    ])).await;
    get(
        &s,
        "pulls/7/reviews",
        json!([
            {"id":1,"body":"","state":"CHANGES_REQUESTED","user":{"type":"User"}}
        ]),
    )
    .await;
    let feedback = c.feedback(&repo(), 7).await.unwrap();
    assert_eq!(feedback.len(), 3);
    assert_eq!(feedback[0].id, "issue-1");
    assert_eq!(feedback[1].id, "inline-1");
    assert_eq!(feedback[1].path.as_deref(), Some("src/lib.rs"));
    assert_eq!(feedback[1].line, Some(17));
    assert_eq!(feedback[2].id, "review-1");
    assert_eq!(feedback[2].state.as_deref(), Some("CHANGES_REQUESTED"));
}
