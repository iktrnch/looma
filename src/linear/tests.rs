use super::*;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, body_string_contains, header, method, path},
};

fn client(s: &MockServer) -> Linear {
    Linear {
        client: Linear::http_client().unwrap(),
        endpoint: format!("{}/graphql", s.uri()),
        oauth: oauth(s),
        credential: Mutex::new(Credential {
            authorization: HeaderValue::from_static("Bearer private-key"),
            renew_at: Instant::now() + Duration::from_secs(3600),
        }),
        actor: "bot".into(),
    }
}

fn oauth(s: &MockServer) -> OAuth {
    OAuth {
        endpoint: format!("{}/oauth/token", s.uri()),
        client_id: "client".into(),
        client_secret: "secret".into(),
    }
}

fn grant(token: &str, scopes: &[&str]) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": token,
        "token_type": "Bearer",
        "expires_in": 3600,
        "scope": scopes.join(" "),
    }))
}

fn page(nodes: Value) -> Value {
    json!({"nodes":nodes,"pageInfo":{"hasNextPage":false,"endCursor":null}})
}

fn issue_data() -> Value {
    json!({"id":"i","identifier":"A-1","team":{"id":"t"},"project":{"id":"p"},"title":"abc","description":null,"assignee":{"id":"human"},
    "createdAt":"2026","updatedAt":"2026","priority":1.0,"state":{"id":"todo"},
    "delegate":{"id":"bot"},
    "inverseRelations":page(json!([
    {"type":"blocks","issue":{"id":"blocker","state":{"type":"completed"},"delegate":{"id":"bot"}}},
    {"type":"related","issue":{"id":"unrelated"}}
    ]))})
}

#[tokio::test]
async fn app_oauth_renews_after_unauthorized_and_reuses_verified_actor() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(header("authorization", "Basic Y2xpZW50OnNlY3JldA=="))
        .and(body_string_contains("grant_type=client_credentials"))
        .and(body_string_contains("app%3Aassignable"))
        .and(body_string_contains("app%3Amentionable"))
        .respond_with(grant("initial", APP_SCOPES))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(grant("renewed", APP_SCOPES))
        .expect(1)
        .mount(&server)
        .await;
    for bearer in ["Bearer initial", "Bearer renewed"] {
        Mock::given(path("/graphql"))
            .and(header("authorization", bearer))
            .and(body_string_contains("query Viewer"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data":{"viewer":{"id":"bot","app":true,"active":true}}
            })))
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(path("/graphql"))
        .and(header("authorization", "Bearer initial"))
        .and(body_string_contains("query Issues"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/graphql"))
        .and(header("authorization", "Bearer renewed"))
        .and(body_string_contains("query Issues"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"issues":page(json!([issue_data()]))}})),
        )
        .expect(2)
        .mount(&server)
        .await;
    let api = Linear::new_at(format!("{}/graphql", server.uri()), oauth(&server))
        .await
        .unwrap();
    assert_eq!(api.actor_id(), Some("bot"));
    assert!(api.issue("i").await.unwrap().is_some());
    assert!(api.issue("i").await.unwrap().is_some());
}

#[tokio::test]
async fn app_oauth_rejects_a_grant_without_delegation_scope_or_an_app_viewer() {
    let server = MockServer::start().await;
    Mock::given(path("/oauth/token"))
        .respond_with(grant(
            "token",
            &["read", "issues:create", "comments:create"],
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/graphql"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    assert!(matches!(
        Linear::new_at(format!("{}/graphql", server.uri()), oauth(&server)).await,
        Err(Fault::Block(_))
    ));

    server.reset().await;
    Mock::given(path("/oauth/token"))
        .respond_with(grant("token", APP_SCOPES))
        .mount(&server)
        .await;
    Mock::given(path("/graphql"))
        .and(header("authorization", "Bearer token"))
        .and(body_string_contains("query Viewer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"viewer":{"id":"human","app":false,"active":true}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        Linear::new_at(format!("{}/graphql", server.uri()), oauth(&server)).await,
        Err(Fault::Block(_))
    ));
}

#[tokio::test]
async fn app_oauth_does_not_make_requests_as_a_different_actor_after_expiration() {
    let server = MockServer::start().await;
    let api = client(&server);
    api.credential.lock().await.renew_at = Instant::now();
    Mock::given(path("/oauth/token"))
        .respond_with(grant("renewed", APP_SCOPES))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/graphql"))
        .and(header("authorization", "Bearer renewed"))
        .and(body_string_contains("query Viewer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"viewer":{"id":"different","app":true,"active":true}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(api.issue("i").await, Err(Fault::Block(_))));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn scoped_issues_follow_pages_and_only_incoming_blocks() {
    let s = MockServer::start().await;
    let c = client(&s);
    let repo = Repo {
        key: "k".into(),
        linear_team_id: "t".into(),
        linear_project_id: "p".into(),
        github_repo: "x/y".into(),
        clone_url: "".into(),
        base_branch: "main".into(),
        required_checks: vec![],
    };
    for (cursor, issues) in [
        (
            Value::Null,
            json!({"nodes":[],"pageInfo":{"hasNextPage":true,"endCursor":"next"}}),
        ),
        (json!("next"), page(json!([issue_data()]))),
    ] {
        Mock::given(method("POST")).and(header("authorization","Bearer private-key")).and(body_partial_json(json!({"variables":{"filter":{"project":{"id":{"eq":"p"}},"team":{"id":{"eq":"t"}},"state":{"id":{"eq":"todo"}},"delegate":{"id":{"eq":"bot"}}},"after":cursor}}))).respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"issues":issues}}))).expect(1).mount(&s).await;
    }
    let i = c.issues(&repo, "todo").await.unwrap().pop().unwrap();
    assert_eq!(i.priority, 1);
    assert_eq!(i.assignee.as_deref(), Some("human"));
    assert_eq!(i.delegate.as_deref(), Some("bot"));
    assert_eq!(i.blockers.len(), 1);
    assert!(i.blockers[0].completed);
}

#[tokio::test]
async fn transition_refuses_human_change_and_replays_already_applied_write() {
    let s = MockServer::start().await;
    let c = client(&s);
    Mock::given(method("POST"))
        .and(body_partial_json(
            json!({"variables":{"filter":{"id":{"eq":"i"}}}}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"issues":page(json!([issue_data()]))}})),
        )
        .expect(2)
        .mount(&s)
        .await;
    assert!(matches!(
        c.transition("i", "review", "done").await,
        Err(Fault::Changed)
    ));
    c.transition("i", "review", "todo").await.unwrap();
    assert_eq!(s.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn dedupes_only_own_publications_and_reuses_id_on_replay() {
    use std::sync::{Arc, Mutex};
    use wiremock::Request;
    let s = MockServer::start().await;
    let c = client(&s);
    let posted = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = posted.clone();
    Mock::given(body_string_contains("query Comments"))
        .respond_with(move |_: &Request| {
            let mut comments =
                vec![json!({"id":"fake","body":"looma-id\n\nSummary","user":{"id":"human"}})];
            let ids = seen.lock().unwrap();
            if ids.len() > 1 {
                comments
                    .push(json!({"id":ids[0],"body":"looma-id\n\nSummary","user":{"id":"bot"}}));
            }
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"issue":{"comments":page(json!(comments))}}}))
        })
        .mount(&s)
        .await;
    let changes = posted.clone();
    Mock::given(body_string_contains("mutation Publish"))
        .respond_with(move |r: &Request| {
            let id = r.body_json::<Value>().unwrap()["variables"]["input"]["id"]
                .as_str()
                .unwrap()
                .to_owned();
            changes.lock().unwrap().push(id.clone());
            ResponseTemplate::new(200).set_body_json(
                json!({"data":{"commentCreate":{"success":true,"comment":{"id":id}}}}),
            )
        })
        .expect(2)
        .mount(&s)
        .await;
    for _ in 0..3 {
        let id = c
            .comment("i", "looma-id", "looma-id\n\nSummary")
            .await
            .unwrap();
        assert_ne!(id, "fake");
        assert_eq!(posted.lock().unwrap()[0], id);
    }
}

#[tokio::test]
async fn rate_limits_and_partial_graphql_errors_are_not_empty_success() {
    let s = MockServer::start().await;
    let c = client(&s);
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(400)
                .insert_header("retry-after", "90")
                .set_body_json(json!({"errors":[{"extensions":{"code":"RATELIMITED"}}]})),
        )
        .mount(&s)
        .await;
    assert!(matches!(
        c.issue("i").await,
        Err(Fault::RateLimited(Some(90)))
    ));
    s.reset().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"data":{"issues":page(json!([]))},"errors":[{"message":"private-key"}]}),
        ))
        .mount(&s)
        .await;
    let err = c.issue("i").await.unwrap_err();
    assert!(matches!(err, Fault::Retry(..)));
    assert!(!err.to_string().contains("private-key"));
}

#[tokio::test]
async fn opt_out_before_transition_aborts_without_writing() {
    let server = MockServer::start().await;
    let api = client(&server);
    let mut opted_out = issue_data();
    opted_out["delegate"] = Value::Null;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"issues":page(json!([opted_out]))}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        api.transition("i", "todo", "active").await,
        Err(Fault::Changed)
    ));
}

#[tokio::test]
async fn looks_for_the_first_authorized_reply_to_the_exact_question() {
    let server = MockServer::start().await;
    let api = client(&server);
    let fresh = json!({
        "id":"answer","parentId":"question","issueId":"issue","body":"Use the default",
        "createdAt":"2026-12-20T10:30:00.001Z",
        "user":{"id":"human","app":false,"active":true},
        "botActor":null,"externalUser":null,"onBehalfOf":null
    });
    let mut stale = fresh.clone();
    stale["createdAt"] = json!("2026-12-20T11:30:00+01:00");
    let mut other_issue = fresh.clone();
    other_issue["issueId"] = json!("elsewhere");
    let mut other_thread = fresh.clone();
    other_thread["parentId"] = json!("different");
    let mut stranger = fresh.clone();
    stranger["user"]["id"] = json!("teammate");
    let mut app = fresh.clone();
    app["user"]["app"] = json!(true);
    let mut bot_display = fresh.clone();
    bot_display["botActor"] = json!({"id":"automation"});
    let mut newer = fresh.clone();
    newer["id"] = json!("second-answer");
    newer["createdAt"] = json!("2026-12-20T10:31:00Z");

    let root = |children| {
        json!({"data":{"comment":{
            "id":"question","issueId":"issue","parentId":null,"archivedAt":null,
            "createdAt":"2026-12-20T10:30:00Z","user":{"id":"bot"},
            "children":children
        }}})
    };
    for (cursor, data) in [
        (
            Value::Null,
            root(json!({
                "nodes":[stale, other_issue, other_thread, stranger, app, bot_display, newer],
                "pageInfo":{"hasNextPage":true,"endCursor":"next"}
            })),
        ),
        (json!("next"), root(page(json!([fresh])))),
    ] {
        Mock::given(path("/graphql"))
            .and(body_string_contains("query Replies"))
            .and(body_partial_json(
                json!({"variables":{"id":"question","after":cursor}}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(data))
            .expect(1)
            .mount(&server)
            .await;
    }
    let reply = api
        .reply("issue", "question", "human")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.id, "answer");
    assert_eq!(reply.body, "Use the default");
}

#[tokio::test]
async fn doctor_requires_project_team_and_active_scope() {
    let server = MockServer::start().await;
    let api = client(&server);
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"project":{"id":"p","archivedAt":null,"teams":page(json!([{"id":"t"}]))}}}))).mount(&server).await;
    api.project("p", "t").await.unwrap();
    assert!(api.project("p", "wrong").await.is_err());
}

#[tokio::test]
async fn workflow_status_setup_checks_for_existing_status_before_creating() {
    use crate::config::StatusCategory;
    let server = MockServer::start().await;
    let api = client(&server);
    let team = "13782272-d251-4c5b-a4b4-c386d01b6598";
    let status = MissingStatus {
        name: "AI Review".into(),
        category: StatusCategory::Started,
    };
    let created = json!({"id":"review-id","name":"AI Review","type":"started","team":{"id":team}});

    Mock::given(method("POST"))
        .and(body_string_contains("query States"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"team":{"states":page(json!([]))}}})),
        )
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("query States"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"team":{"states":page(json!([created.clone()]))}}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer private-key"))
        .and(body_string_contains("workflowStateCreate"))
        .and(body_partial_json(json!({"variables":{"input":{"teamId":team,"name":"AI Review","type":"started","color":"#5E6AD2"}}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"workflowStateCreate":{"success":true,"workflowState":created}}})))
        .expect(1)
        .mount(&server).await;

    assert!(api.ensure_workflow_status(team, &status).await.unwrap());
    assert!(!api.ensure_workflow_status(team, &status).await.unwrap());
}

#[tokio::test]
async fn workflow_status_setup_refuses_a_conflicting_name_without_a_mutation() {
    use crate::config::StatusCategory;

    let server = MockServer::start().await;
    let api = client(&server);
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"team": {"states": page(json!([{"name":"Ai Review","id":"state-1"}]))}}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let status = MissingStatus {
        name: "AI Review".into(),
        category: StatusCategory::Started,
    };
    assert!(matches!(
        api.ensure_workflow_status("team", &status).await,
        Err(Fault::Block(_))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
