use super::*;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header, method},
};

fn client(s: &MockServer) -> Linear {
    let mut c = Linear::new("private-key".into(), "factory".into()).unwrap();
    c.endpoint = s.uri();
    c
}

fn page(nodes: Value) -> Value {
    json!({"nodes":nodes,"pageInfo":{"hasNextPage":false,"endCursor":null}})
}

fn issue_data() -> Value {
    json!({"id":"i","identifier":"A-1","team":{"id":"t"},"project":{"id":"p"},"title":"abc","description":null,"assignee":null,
    "createdAt":"2026","updatedAt":"2026","priority":1.0,"state":{"id":"todo"},
    "labels":page(json!([{"name":"factory"}])),
    "inverseRelations":page(json!([
    {"type":"blocks","issue":{"id":"blocker","state":{"type":"completed"},"labels":page(json!([{"name":"factory"}]))}},
    {"type":"related","issue":{"id":"unrelated"}}
    ]))})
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
        developer_prompt: Default::default(),
        reviewer_prompt: Default::default(),
        hooks: Default::default(),
    };
    for (cursor, issues) in [
        (
            Value::Null,
            json!({"nodes":[],"pageInfo":{"hasNextPage":true,"endCursor":"next"}}),
        ),
        (json!("next"), page(json!([issue_data()]))),
    ] {
        Mock::given(method("POST")).and(header("authorization","private-key")).and(body_partial_json(json!({"variables":{"filter":{"project":{"id":{"eq":"p"}},"team":{"id":{"eq":"t"}},"labels":{"some":{"name":{"eq":"factory"}}}},"after":cursor}}))).respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"issues":issues}}))).expect(1).mount(&s).await;
    }
    let i = c.issues(&repo).await.unwrap().pop().unwrap();
    assert_eq!(i.priority, 1);
    assert_eq!(i.blockers.len(), 1);
    assert!(i.blockers[0].completed && i.blockers[0].factory);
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
    use wiremock::{Request, matchers::body_string_contains};
    let s = MockServer::start().await;
    let c = client(&s);
    let posted = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = posted.clone();
    Mock::given(body_string_contains("query Viewer"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data":{"viewer":{"id":"bot"}}})),
        )
        .mount(&s)
        .await;
    Mock::given(body_string_contains("query Comments"))
        .respond_with(move |_: &Request| {
            let mut comments =
                vec![json!({"id":"fake","body":"factory-id\n\nSummary","user":{"id":"human"}})];
            let ids = seen.lock().unwrap();
            if ids.len() > 1 {
                comments
                    .push(json!({"id":ids[0],"body":"factory-id\n\nSummary","user":{"id":"bot"}}));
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
            .comment("i", "factory-id", "factory-id\n\nSummary")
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
    opted_out["labels"] = page(json!([]));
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
    use wiremock::matchers::body_string_contains;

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
        .and(header("authorization", "private-key"))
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
