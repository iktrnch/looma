use super::*;
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, method, path, query_param},
};

fn mock_github(uri: &str) -> Github {
    Github {
        clients: [(
            42,
            Octocrab::builder().base_uri(uri).unwrap().build().unwrap(),
        )]
        .into(),
        deadline: Duration::from_secs(30),
    }
}

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BRANCH: &str = "looma/x";
fn repo() -> Repo {
    Repo {
        key: "repo".into(),
        linear_team_id: "t".into(),
        linear_project_id: "p".into(),
        github_repo: "org/repo".into(),
        installation_id: 42,
        clone_url: "".into(),
        base_branch: "main".into(),
        required_checks: vec!["CI".into()],
        mixins: vec![],
    }
}

fn pr() -> Value {
    json!({"id":7,"url":"https://api.github.com/repos/org/repo/pulls/7","number":7,"node_id":"PR_7","draft":true,"state":"open","merged":false,"mergeable":true,"html_url":"https://github.com/org/repo/pull/7",
 "head":{"repo":{"id":1,"name":"repo","url":"https://api.github.com/repos/org/repo","full_name":"org/repo"},"ref":BRANCH,"sha":HEAD},"base":{"repo":{"id":1,"name":"repo","url":"https://api.github.com/repos/org/repo","full_name":"org/repo"},"ref":"main","sha":BASE}})
}

async fn get(server: &MockServer, route: &str, body: Value) {
    Mock::given(method("GET"))
        .and(path(format!("/repos/org/repo/{route}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

#[tokio::test]
async fn discovers_rechecks_and_never_merges() {
    let s = MockServer::start().await;
    let c = mock_github(&s.uri());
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
    let mut c = mock_github(&s.uri());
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
            json!({"title":"A-1","body":"b","head":BRANCH,"base":"main","draft":true}),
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
        c.publish(&repo(), BRANCH, None, HEAD, "A-1", "b").await,
        Err(Fault::Retry(..))
    ));
    let result = c
        .publish(&repo(), BRANCH, None, HEAD, "A-1", "b")
        .await
        .unwrap();
    assert_eq!(result.number, 7);
    assert_eq!(result.mergeable, Some(false));
}

#[tokio::test]
async fn rejects_fork_retarget_and_protected_push() {
    let s = MockServer::start().await;
    let c = mock_github(&s.uri());
    assert!(matches!(
        c.publish(&repo(), "main", None, HEAD, "t", "b").await,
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
        let c = mock_github(&s.uri());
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
    let c = mock_github(&s.uri());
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
    let c = mock_github(&s.uri());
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
    let c = mock_github(&s.uri());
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
async fn installation_tokens_are_scoped_shared_with_git_and_refreshed() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{body_json, header_regex};

    let server = MockServer::start().await;
    let first = repo();
    let mut other = first.clone();
    other.installation_id = 43;
    other.github_repo = "elsewhere/project".into();
    let github = Github::app(
        123,
        include_bytes!("../../../tests/fixtures/github-app-test.pem"),
        &[first.clone(), other.clone()],
        &server.uri(),
    )
    .unwrap();
    let requests = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/app/installations/42/access_tokens"))
        .and(header_regex(
            "authorization",
            r"^Bearer [^.]+\.[^.]+\.[^.]+$",
        ))
        .and(body_json(json!({"repositories":["repo"]})))
        .respond_with(move |_: &Request| {
            let (token, expires) = if requests.fetch_add(1, Ordering::SeqCst) == 0 {
                ("expired", "2000-01-01T00:00:00Z")
            } else {
                ("renewed", "2099-01-01T00:00:00Z")
            };
            ResponseTemplate::new(201).set_body_json(json!({
                "token":token,
                "expires_at":expires,"permissions":{}
            }))
        })
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/app/installations/43/access_tokens"))
        .and(body_json(json!({"repositories":["project"]})))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(json!({"token":"other-installation","permissions":{}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    for (repo, token) in [(&first, "renewed"), (&other, "other-installation")] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/{}/pulls", repo.github_repo)))
            .and(header("authorization", format!("Bearer {token}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;
    }
    let basic = |token| {
        format!(
            "Authorization: Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"))
        )
    };
    assert_eq!(
        github.git_authorization(&first).await.unwrap(),
        basic("expired")
    );
    github.doctor(&first).await.unwrap();
    assert_eq!(
        github.git_authorization(&first).await.unwrap(),
        basic("renewed")
    );
    github.doctor(&other).await.unwrap();
    assert_eq!(
        github.git_authorization(&other).await.unwrap(),
        basic("other-installation")
    );
}

#[tokio::test]
async fn review_uses_the_reviewed_commit_and_reconciles_a_lost_response() {
    use std::sync::{Arc, Mutex};
    let server = MockServer::start().await;
    let github = mock_github(&server.uri());
    let saved = Arc::new(Mutex::new(None::<Value>));
    let read = saved.clone();
    Mock::given(method("GET"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(move |_: &Request| {
            let review = read.lock().unwrap();
            ResponseTemplate::new(200).set_body_json(if let Some(review) = &*review {
                json!([{"id":8,"node_id":"R_8","html_url":"https://github.com/org/repo/pull/7#pullrequestreview-8","commit_id":HEAD,"body":review["body"],"state":"COMMENTED"}])
            } else {
                json!([])
            })
        })
        .expect(2)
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
            ResponseTemplate::new(503)
        })
        .expect(1)
        .mount(&server)
        .await;
    let review = crate::engine::types::review(&json!({
        "schema_version":1,"head_sha":HEAD,"base_sha":BASE,"verdict":"fail",
        "summary":"Two findings","limitations":[],
        "findings":[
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
    let posted = saved.lock().unwrap().clone().unwrap();
    assert_eq!(posted["commit_id"], HEAD);
    assert_eq!(posted["event"], "COMMENT");
    let comments = posted["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["line"], 11);
    assert_eq!(comments[0]["start_line"], 10);
    assert!(posted["body"].as_str().unwrap().contains("Outside patch"));
}

fn draft_pr(draft: bool) -> Pr {
    Pr {
        number: 7,
        url: "https://github.com/org/repo/pull/7".into(),
        head: HEAD.into(),
        base: BASE.into(),
        merged: false,
        closed: false,
        merge_sha: None,
        mergeable: Some(true),
        checks: Checks::Passed,
        draft,
    }
}

#[tokio::test]
async fn a_commit_change_during_ready_mutation_returns_pr_to_draft() {
    let server = MockServer::start().await;
    let github = mock_github(&server.uri());
    get(&server, "pulls/7", pr()).await;
    for (mutation, draft) in [
        ("markPullRequestReadyForReview", false),
        ("convertPullRequestToDraft", true),
    ] {
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(move |request: &Request| {
                let body: Value = request.body_json().unwrap();
                body["query"].as_str().unwrap().contains(mutation) && body["variables"]["id"] == "PR_7"
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data":{(mutation):{"pullRequest":{"headRefOid":BASE,"baseRefOid":BASE,"isDraft":draft}}}
            })))
            .expect(1)
            .mount(&server)
            .await;
    }
    assert!(matches!(
        github
            .set_draft(&repo(), BRANCH, &draft_pr(true), false)
            .await,
        Err(Fault::Changed)
    ));
}

#[tokio::test]
async fn replies_to_the_inline_root_and_reacts_to_the_received_comment() {
    let server = MockServer::start().await;
    let github = mock_github(&server.uri());
    get(
        &server,
        "collaborators/alice/permission",
        json!({"permission":"write"}),
    )
    .await;
    get(
        &server,
        "collaborators/reader/permission",
        json!({"permission":"read"}),
    )
    .await;
    get(
        &server,
        "pulls/comments/18",
        json!({"body":"Keep original order", "user":{"login":"looma[bot]"}}),
    )
    .await;
    let mut message = Message {
        authorized: false,
        id: "inline-19".into(),
        thread: Thread::Inline {
            id: 19,
            parent: Some(18),
            review: Some(8),
        },
        author: "alice".into(),
        body: "Replace this comparison.".into(),
        path: Some("src/lib.rs".into()),
        line: Some(12),
        diff_hunk: None,
        parent: None,
    };
    assert!(
        github
            .authorize_message(&repo(), 7, &mut message)
            .await
            .unwrap()
    );
    assert_eq!(
        message.parent.as_deref(),
        Some("looma[bot]: Keep original order")
    );
    let mut reader = message.clone();
    reader.author = "reader".into();
    assert!(
        !github
            .authorize_message(&repo(), 7, &mut reader)
            .await
            .unwrap()
    );
    for (route, body) in [
        (
            "pulls/7/comments/18/replies",
            json!({"body":"Updated the comparison."}),
        ),
        ("pulls/comments/19/reactions", json!({"content":"+1"})),
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/repos/org/repo/{route}")))
            .and(wiremock::matchers::body_json(body))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
    }
    github
        .respond_to_message(&repo(), 7, &message, Some("Updated the comparison."), true)
        .await
        .unwrap();
}
