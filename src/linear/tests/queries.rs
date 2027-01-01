use super::*;
use wiremock::matchers::method;

#[tokio::test]
async fn reads_project_scope_for_startup_validation() {
    let server = MockServer::start().await;
    let api = client(&server);
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(json!({"data":{"result":{"id":"p","archivedAt":null,"page":page(json!([{"id":"t"}]))}}}))).mount(&server).await;
    let project = api.project("p").await.unwrap();
    assert_eq!(project.id, "p");
    assert!(project.archived_at.is_none());
    assert_eq!(project.teams[0].id, "t");
}

#[tokio::test]
async fn retrieves_workflow_states_by_team() {
    let server = MockServer::start().await;
    Mock::given(body_string_contains("query States"))
        .and(body_partial_json(
            json!({"variables":{"id":"team","after":null}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"result":{"page":page(json!([{"id":"done","name":"Done","type":"completed"}]))}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let states = client(&server).workflow_states("team").await.unwrap();
    assert_eq!(
        (
            states[0].id.as_str(),
            states[0].name.as_str(),
            states[0].kind.as_str()
        ),
        ("done", "Done", "completed")
    );
}

#[tokio::test]
async fn issue_lookup_distinguishes_existing_missing_and_unexpected_identity() {
    let server = MockServer::start().await;
    let api = client(&server);
    let mut wrong = issue_data();
    wrong["id"] = json!("other");
    for (priority, nodes) in [
        (1, json!([issue_data()])),
        (2, json!([])),
        (3, json!([wrong])),
    ] {
        operation("query Issues")
            .and(body_partial_json(json!({"variables":{"id":"i"}})))
            .respond_with(result(page(nodes)))
            .with_priority(priority)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let issue = api.issue("i").await.unwrap().unwrap();
    assert_eq!(
        (issue.id.as_str(), issue.identifier.as_str(), issue.priority),
        ("i", "A-1", 1.0)
    );
    assert_eq!(issue.assignee.unwrap().id, "human");
    assert_eq!(issue.delegate.unwrap().id, "bot");
    assert!(api.issue("i").await.unwrap().is_none());
    assert!(matches!(api.issue("i").await, Err(LinearError::Retry(..))));
}

#[tokio::test]
async fn issue_lookup_retries_from_the_start_after_a_relation_page_fails() {
    let server = MockServer::start().await;
    let api = client(&server);
    let mut issue = issue_data();
    let mut relations = issue["page"]["nodes"].as_array().unwrap().clone();
    let mut second = relations.remove(0);
    let first = second.clone();
    second["issue"]["id"] = json!("second-blocker");
    issue["page"] = next_page(json!([first]), Some("more"));
    operation("query Issues")
        .respond_with(result(page(json!([issue]))))
        .expect(2)
        .mount(&server)
        .await;
    let subsequent = || {
        operation("query Incoming").and(body_partial_json(
            json!({"variables":{"id":"i","after":"more"}}),
        ))
    };
    subsequent()
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    subsequent()
        .respond_with(result(json!({"page":page(json!([second, relations[0]]))})))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(api.issue("i").await, Err(LinearError::Retry(..))));
    let recovered = api.issue("i").await.unwrap().unwrap();
    let relations: Vec<_> = recovered
        .incoming_relations
        .iter()
        .map(|relation| {
            (
                relation.issue.id.as_str(),
                &relation.kind,
                relation.issue.state.kind.as_str(),
            )
        })
        .collect();
    assert_eq!(
        relations,
        [
            ("blocker", &IssueRelationType::Blocks, "completed"),
            ("second-blocker", &IssueRelationType::Blocks, "completed"),
            ("unrelated", &IssueRelationType::Other, "unstarted"),
        ]
    );
}

#[tokio::test]
async fn issue_lookup_rejects_missing_or_repeated_relation_cursor() {
    let server = MockServer::start().await;
    let api = client(&server);
    for cursor in [None, Some("repeat")] {
        let mut issue = issue_data();
        issue["page"] = next_page(json!([]), cursor);
        operation("query Issues")
            .respond_with(result(page(json!([issue]))))
            .expect(1)
            .mount(&server)
            .await;
        // The capped mock gives a regressed paginator an immediate failure on any extra request.
        operation("query Incoming")
            .and(body_partial_json(
                json!({"variables":{"id":"i","after":"repeat"}}),
            ))
            .respond_with(result(json!({"page":next_page(json!([]), cursor)})))
            .up_to_n_times(1)
            .expect(u64::from(cursor.is_some()))
            .mount(&server)
            .await;
        let outcome = tokio::time::timeout(Duration::from_secs(8), api.issue("i"))
            .await
            .expect("invalid cursor prevented pagination from terminating");
        assert!(
            matches!(outcome, Err(LinearError::Retry(..))),
            "cursor {cursor:?}: {outcome:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1 + usize::from(cursor.is_some())
        );
        server.verify().await;
        server.reset().await;
    }
}

#[tokio::test]
async fn issue_lookup_classifies_shared_response_failures_and_recovers() {
    let server = MockServer::start().await;
    let api = client(&server);
    let graphql_error = |code| {
        ResponseTemplate::new(200).set_body_json(json!({
            "data":{"result":page(json!([issue_data()]))},
            "errors":[{"message":"private-key","extensions":{"code":code}}]
        }))
    };
    for (case, response, expected) in [
        (
            "http rate limit",
            ResponseTemplate::new(429).insert_header("retry-after", "90"),
            LinearError::RateLimited(Some(90)),
        ),
        (
            "graphql rate limit",
            ResponseTemplate::new(400)
                .insert_header("retry-after", "45")
                .set_body_json(json!({"errors":[{"extensions":{"code":"RATELIMITED"}}]})),
            LinearError::RateLimited(Some(45)),
        ),
        (
            "server error",
            ResponseTemplate::new(500).insert_header("retry-after", "7"),
            LinearError::Retry("Linear HTTP 500".into(), Some(7)),
        ),
        (
            "invalid JSON",
            ResponseTemplate::new(200).set_body_string("not JSON"),
            LinearError::Retry("invalid Linear response".into(), None),
        ),
        (
            "partial data",
            graphql_error(None),
            LinearError::Retry("Linear GraphQL error".into(), None),
        ),
        (
            "permission",
            graphql_error(Some("FORBIDDEN")),
            LinearError::Block("Linear GraphQL FORBIDDEN".into()),
        ),
        (
            "authentication",
            graphql_error(Some("AUTHENTICATION_ERROR")),
            LinearError::Block("Linear GraphQL AUTHENTICATION_ERROR".into()),
        ),
    ] {
        operation("query Issues")
            .respond_with(response)
            .with_priority(1)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        operation("query Issues")
            .respond_with(result(page(json!([issue_data()]))))
            .expect(1)
            .mount(&server)
            .await;
        let error = api.issue("i").await.unwrap_err();
        assert_eq!(
            std::mem::discriminant(&error),
            std::mem::discriminant(&expected),
            "{case}: {error:?}"
        );
        match (&error, &expected) {
            (LinearError::RateLimited(actual), LinearError::RateLimited(expected))
            | (LinearError::Retry(_, actual), LinearError::Retry(_, expected)) => {
                assert_eq!(actual, expected, "{case}")
            }
            _ => {}
        }
        assert!(
            !error.to_string().contains("private-key"),
            "{case}: {error}"
        );
        assert!(api.issue("i").await.unwrap().is_some(), "{case}");
        server.verify().await;
        server.reset().await;
    }
}

#[tokio::test]
async fn issue_lookup_reports_transport_failure_when_peer_disconnects() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = client_at(&format!("http://{}", listener.local_addr().unwrap()));
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(api.issue("i"), async {
            let (peer, _) = listener.accept().await.unwrap();
            drop(peer);
        })
    })
    .await
    .unwrap();
    assert!(
        matches!(outcome, Err(LinearError::Retry(..))),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn onboarding_paginates_accessible_teams_and_projects() {
    let server = MockServer::start().await;
    let c = client(&server);
    for (cursor, more) in [(None, true), (Some("next"), false)] {
        let nodes = json!([{"id":if more{"a"}else{"b"},"name":"Team"}]);
        let data = if more {
            next_page(nodes, Some("next"))
        } else {
            page(nodes)
        };
        for (operation_name, value) in [
            ("SetupTeams", data.clone()),
            ("SetupProjects", json!({"page":data})),
        ] {
            operation(operation_name)
                .and(body_partial_json(json!({"variables":{"after":cursor}})))
                .respond_with(result(value))
                .expect(1)
                .mount(&server)
                .await;
        }
    }
    assert_eq!(c.teams().await.unwrap()[1].id, "b");
    assert_eq!(c.projects("a").await.unwrap().len(), 2);
}
