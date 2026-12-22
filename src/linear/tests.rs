use super::*;
use crate::engine::{tracker::Tracker, types::Fault};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, body_string, body_string_contains, header, method, path},
};

pub(crate) fn client(s: &MockServer) -> LinearClient {
    client_at(&s.uri())
}

fn client_at(url: &str) -> LinearClient {
    LinearClient {
        client: LinearClient::http_client().unwrap(),
        endpoint: format!("{url}/graphql"),
        oauth: OAuth {
            endpoint: format!("{url}/oauth/token"),
            client_id: "client".into(),
            client_secret: "secret".into(),
        },
        credential: Mutex::new(Credential {
            authorization: HeaderValue::from_static("Bearer private-key"),
            renew_at: Instant::now() + Duration::from_secs(3600),
        }),
        identity: AppIdentity {
            user_id: "bot".into(),
            organization_id: "org".into(),
        },
        webhook_secret: None,
        sessions: Default::default(),
        session_store: None,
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

fn comment_data(id: &str, user: &str, parent_id: Option<&str>, body: &str) -> Value {
    json!({
        "id":id,"issueId":"issue","parentId":parent_id,"body":body,
        "createdAt":"2026-12-20T10:30:00Z",
        "archivedAt":null,
        "user":{"id":user,"app":user == "bot","active":true},
        "botActor":null,"externalUser":null,"onBehalfOf":null
    })
}

fn issue_data() -> Value {
    json!({"id":"i","identifier":"A-1","team":{"id":"t"},"project":{"id":"p"},"title":"abc","description":null,"assignee":{"id":"human"},
    "createdAt":"2026","updatedAt":"2026","priority":1.0,"state":{"id":"todo","name":"Todo","type":"unstarted"},
    "delegate":{"id":"bot"},
    "page":page(json!([
    {"type":"blocks","issue":{"id":"blocker","state":{"id":"done","name":"Done","type":"completed"},"delegate":{"id":"bot"}}},
    {"type":"related","issue":{"id":"unrelated","state":{"id":"todo","name":"Todo","type":"unstarted"}}}
    ]))})
}

#[tokio::test]
async fn app_oauth_renews_after_unauthorized_and_reuses_verified_actor() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(header("authorization", "Basic Y2xpZW50OnNlY3JldA=="))
        .and(body_string(
            "grant_type=client_credentials&scope=read%2Cwrite%2Capp%3Aassignable%2Capp%3Amentionable",
        ))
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
                "data":{"viewer":{"id":"bot","app":true,"active":true},"organization":{"id":"org"}}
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
                .set_body_json(json!({"data":{"result":page(json!([issue_data()]))}})),
        )
        .expect(2)
        .mount(&server)
        .await;
    let api = LinearClient::new_at(format!("{}/graphql", server.uri()), oauth(&server))
        .await
        .unwrap();
    assert_eq!(api.identity().user_id, "bot");
    assert!(api.issue("i").await.unwrap().is_some());
    assert!(api.issue("i").await.unwrap().is_some());
}

#[tokio::test]
async fn app_oauth_rejects_a_grant_without_delegation_scope_or_an_app_viewer() {
    let server = MockServer::start().await;
    Mock::given(path("/oauth/token"))
        .respond_with(grant("token", &["read", "write", "app:mentionable"]))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/graphql"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    assert!(matches!(
        LinearClient::new_at(format!("{}/graphql", server.uri()), oauth(&server)).await,
        Err(LinearError::Block(_))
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
            "data":{"viewer":{"id":"human","app":false,"active":true},"organization":{"id":"org"}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        LinearClient::new_at(format!("{}/graphql", server.uri()), oauth(&server)).await,
        Err(LinearError::Block(_))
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
            "data":{"viewer":{"id":"different","app":true,"active":true},"organization":{"id":"org"}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(api.issue("i").await, Err(LinearError::Block(_))));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn issue_lookup_follows_relation_pages_and_distinguishes_the_delegate() {
    let server = MockServer::start().await;
    let mut issue = issue_data();
    let relations = issue["page"].take();
    issue["page"] = json!({"nodes":[],"pageInfo":{"hasNextPage":true,"endCursor":"more"}});
    for (query, variables, result) in [
        ("query Issues", json!({"id":"i"}), json!({"nodes":[issue]})),
        (
            "query Incoming",
            json!({"id":"i","after":"more"}),
            json!({"page":relations}),
        ),
    ] {
        Mock::given(body_string_contains(query))
            .and(body_partial_json(json!({"variables":variables})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data":{"result":result}})),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    let i = client(&server).issue("i").await.unwrap().unwrap();
    let i = crate::engine::tracker::Issue::try_from(i).unwrap();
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
        .and(body_partial_json(json!({"variables":{"id":"i"}})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"result":page(json!([issue_data()]))}})),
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
            let mut comments = vec![comment_data("fake", "human", None, "looma-id\n\nSummary")];
            let ids = seen.lock().unwrap();
            if ids.len() > 1 {
                comments.push(comment_data(&ids[0], "bot", None, "looma-id\n\nSummary"));
            }
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"result":{"page":page(json!(comments))}}}))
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
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":{"result":{"success":true,"node":{"id":id}}}}))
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
        Err(LinearError::RateLimited(Some(90)))
    ));
    for code in [None, Some("FORBIDDEN")] {
        s.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data":{"result":page(json!([]))},
                "errors":[{"message":"private-key","extensions":{"code":code}}]
            })))
            .mount(&s)
            .await;
        let err = c.issue("i").await.unwrap_err();
        match code {
            Some(_) => assert!(
                matches!(err, LinearError::Block(message) if message == "Linear GraphQL FORBIDDEN")
            ),
            None => assert!(
                matches!(err, LinearError::Retry(message, _) if message == "Linear GraphQL error")
            ),
        }
    }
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
                .set_body_json(json!({"data":{"result":page(json!([opted_out]))}})),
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
        "archivedAt":null,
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
        let mut comment = comment_data("question", "bot", None, "Which option?");
        comment["page"] = children;
        json!({"data":{"result":comment}})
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
async fn updates_issue_status_with_the_state_id() {
    let server = MockServer::start().await;
    Mock::given(path("/graphql"))
        .and(body_string_contains("input:{stateId:$target}"))
        .and(body_partial_json(
            json!({"variables":{"id":"issue","target":"done"}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"result":{"success":true,"node":{"id":"issue","state":{"id":"done"}}}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        client(&server)
            .update_issue_status("issue", "done")
            .await
            .unwrap()
            .state
            .id,
        "done"
    );
}

#[tokio::test]
async fn reads_threaded_comments_and_publishes_replies() {
    let server = MockServer::start().await;
    let api = client(&server);
    let root = comment_data("parent", "bot", None, "Question");
    let child = comment_data("child", "human", Some("parent"), "Answer");
    Mock::given(body_string_contains("query Comments"))
        .and(body_partial_json(
            json!({"variables":{"id":"issue","after":null}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"result":{"page":page(json!([root,child]))}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let comments = api.comments("issue").await.unwrap();
    assert_eq!(comments[0].user.as_ref().unwrap().id, "bot");
    assert_eq!(
        comments[1].parent_id.as_deref(),
        Some(comments[0].id.as_str())
    );
    assert_eq!(comments[1].created_at, "2026-12-20T10:30:00Z");

    Mock::given(body_string_contains("mutation Publish"))
        .and(body_partial_json(json!({"variables":{"input":{
            "issueId":"issue","parentId":"parent","body":"Received","doNotSubscribeToIssue":false
        }}})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"result":{"success":true,"node":{"id":"posted"}}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let published = api
        .create_comment(CommentCreate {
            issue_id: "issue",
            parent_id: Some("parent"),
            body: "Received",
            id: None,
            do_not_subscribe_to_issue: false,
        })
        .await
        .unwrap();
    assert_eq!(published.id, "posted");
}

#[tokio::test]
async fn acknowledges_the_accepted_comment_with_a_thumbs_up() {
    let server = MockServer::start().await;
    Mock::given(body_string_contains("mutation React"))
        .and(body_partial_json(
            json!({"variables":{"input":{"commentId":"reply","emoji":"👍"}}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"result":{"success":true,"node":{"id":"reaction"}}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    client(&server).acknowledge_comment("reply").await.unwrap();
}

#[tokio::test]
async fn publishes_the_supported_agent_activity_types() {
    let server = MockServer::start().await;
    let api = client(&server);
    for (content, ephemeral, expected) in [
        (
            ActivityContent::Thought { body: "Reading" },
            true,
            json!({"ephemeral":true,"content":{"type":"thought","body":"Reading"}}),
        ),
        (
            ActivityContent::Action {
                action: "Inspect",
                parameter: "file",
                result: Some("Found"),
            },
            false,
            json!({"content":{"type":"action","action":"Inspect","parameter":"file","result":"Found"}}),
        ),
        (
            ActivityContent::Elicitation {
                body: "Please reply on the issue",
            },
            false,
            json!({"content":{"type":"elicitation","body":"Please reply on the issue"}}),
        ),
        (
            ActivityContent::Response { body: "Done" },
            false,
            json!({"content":{"type":"response","body":"Done"}}),
        ),
        (
            ActivityContent::Error { body: "Failed" },
            false,
            json!({"content":{"type":"error","body":"Failed"}}),
        ),
    ] {
        let mut expected = expected;
        expected["agentSessionId"] = json!("session");
        Mock::given(body_string_contains("mutation CreateActivity"))
            .and(body_partial_json(json!({"variables":{"input":expected}})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data":{"result":{"success":true,"node":{"id":"activity"}}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let created = api
            .create_agent_activity(ActivityCreate {
                agent_session_id: "session",
                content,
                ephemeral,
            })
            .await
            .unwrap();
        assert_eq!(created.id, "activity");
    }
}

fn fixture(kind: &str, action: &str) -> Value {
    // The original trace is local and contains workspace data. These fixtures retain its wire shape.
    serde_json::from_str::<Vec<Value>>(include_str!("../../tests/fixtures/linear_webhooks.json"))
        .unwrap()
        .into_iter()
        .find(|body| body["type"] == kind && body["action"] == action)
        .unwrap()
}

fn current_webhook(kind: &str, action: &str) -> Value {
    let mut body = fixture(kind, action);
    body["webhookTimestamp"] = json!(now_millis());
    body
}

fn now_millis() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

const WEBHOOK_SECRET: &str = "test-signing-secret";

fn signature(body: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(WEBHOOK_SECRET.as_bytes()).unwrap();
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

fn verify(
    api: &LinearClient,
    body: Value,
) -> std::result::Result<VerifiedLinearEvent, WebhookError> {
    let body = serde_json::to_vec_pretty(&body).unwrap();
    api.verify_webhook(&signature(&body), "delivery", &body)
}

#[test]
fn authenticates_exact_webhook_bytes_and_checks_time_organization_and_delivery() {
    let api = client_at("http://unused");
    let mut body = current_webhook("Issue", "update");
    let pretty = serde_json::to_vec_pretty(&body).unwrap();
    let tag = signature(&pretty);
    assert!(matches!(
        api.verify_webhook(&tag, "delivery", &pretty),
        Err(WebhookError::MissingSecret)
    ));
    let api = api.with_webhook_secret(WEBHOOK_SECRET.into());
    // A fixed signature computed independently of the signing helper above.
    let stale = br#"{"type":"Unknown","organizationId":"org","webhookId":"hook","createdAt":"2026-01-08T16:33:12Z","webhookTimestamp":1767890000000}"#;
    assert!(matches!(
        api.verify_webhook(
            "8a5c4d37291b9c3872c3f88ddbdc86db9391c868e2701f38a22b971d73a1ad18",
            "delivery",
            stale
        ),
        Err(WebhookError::StaleTimestamp)
    ));
    let valid = api
        .verify_webhook(&tag, "original-delivery-id", &pretty)
        .unwrap();
    assert_eq!(valid.delivery_id, "original-delivery-id");
    assert_eq!(valid.metadata.webhook_id, "hook");
    assert_eq!(valid.metadata.actor.unwrap().id.as_deref(), Some("human"));
    assert!(matches!(
        api.verify_webhook(&tag, "delivery", &serde_json::to_vec(&body).unwrap()),
        Err(WebhookError::InvalidSignature)
    ));
    assert!(matches!(
        api.verify_webhook("malformed", "delivery", &pretty),
        Err(WebhookError::InvalidSignature)
    ));
    assert!(matches!(
        api.verify_webhook(&tag, "", &pretty),
        Err(WebhookError::MissingDelivery)
    ));

    for offset in [-61_000, 61_000] {
        body["webhookTimestamp"] = json!(now_millis() + offset);
        assert!(matches!(
            verify(&api, body.clone()),
            Err(WebhookError::StaleTimestamp)
        ));
    }
    body["webhookTimestamp"] = json!(now_millis());
    body["organizationId"] = json!("other");
    assert!(matches!(
        verify(&api, body),
        Err(WebhookError::WrongOrganization)
    ));
}

#[test]
fn classifies_issue_comment_and_session_webhooks() {
    let api = client_at("http://unused").with_webhook_secret(WEBHOOK_SECRET.into());

    let LinearEvent::Issue(issued) = verify(&api, current_webhook("Issue", "create"))
        .unwrap()
        .event
    else {
        panic!("expected Issue");
    };
    assert_eq!(issued.action, EntityAction::Create);
    assert_eq!(issued.data.delegate_id, None);
    let LinearEvent::Issue(updated) = verify(&api, current_webhook("Issue", "update"))
        .unwrap()
        .event
    else {
        panic!("expected Issue");
    };
    assert_eq!(updated.action, EntityAction::Update);
    assert_eq!(updated.data.delegate_id.as_deref(), Some("bot"));
    assert_eq!(updated.data.assignee_id.as_deref(), Some("human"));
    assert_eq!(updated.data.state_id, "todo");
    let previous = updated.updated_from.unwrap();
    assert_eq!(previous.delegate_id, Some(None));

    let LinearEvent::Comment(reply) = verify(&api, current_webhook("Comment", "create"))
        .unwrap()
        .event
    else {
        panic!("expected Comment");
    };
    assert_eq!(reply.action, EntityAction::Create);
    assert_eq!(reply.data.parent_id.as_deref(), Some("parent"));
    assert_eq!(reply.data.user_id.as_deref(), Some("human"));
    let LinearEvent::Comment(edited) = verify(&api, current_webhook("Comment", "update"))
        .unwrap()
        .event
    else {
        panic!("expected Comment");
    };
    assert_eq!(edited.action, EntityAction::Update);
    assert_eq!(edited.data.body, "Example comment");
    let previous = edited.updated_from.unwrap();
    assert_eq!(previous.body.as_deref(), Some("Previous body"));
    assert_eq!(previous.edited_at, Some(None));

    for kind in ["Issue", "Comment"] {
        let mut removed = current_webhook(kind, "create");
        removed["action"] = json!("remove");
        assert!(matches!(
            verify(&api, removed).unwrap().event,
            LinearEvent::Issue(IssueEvent {
                action: EntityAction::Remove,
                ..
            }) | LinearEvent::Comment(CommentEvent {
                action: EntityAction::Remove,
                ..
            })
        ));
    }
    for (action, expected, status, signal) in [
        (
            "created",
            SessionAction::Created,
            AgentSessionStatus::Pending,
            None,
        ),
        (
            "prompted",
            SessionAction::Prompted,
            AgentSessionStatus::Stopping,
            Some(ActivitySignal::Stop),
        ),
    ] {
        let LinearEvent::Session(event) =
            verify(&api, current_webhook("AgentSessionEvent", action))
                .unwrap()
                .event
        else {
            panic!("expected AgentSessionEvent");
        };
        assert_eq!(event.action, expected);
        assert_eq!(event.agent_session.status, status);
        assert_eq!(event.agent_session.issue_id.as_deref(), Some("issue"));
        assert_eq!(event.prompt_context.is_some(), action == "created");
        let activity = event.agent_activity.unwrap();
        assert_eq!(activity.signal, signal);
        assert!(
            matches!(activity.content, PromptContent::Prompt { body } if body == "Example prompt")
        );
    }
    let mut ordinary_prompt = current_webhook("AgentSessionEvent", "prompted");
    ordinary_prompt["agentActivity"]["signal"] = Value::Null;
    let LinearEvent::Session(event) = verify(&api, ordinary_prompt).unwrap().event else {
        panic!("expected normal prompt");
    };
    assert_eq!(event.action, SessionAction::Prompted);
    assert_eq!(event.agent_activity.unwrap().signal, None);
    let unrelated = verify(
        &api,
        current_webhook("AppUserNotification", "issueSubscribed"),
    )
    .unwrap();
    assert!(matches!(unrelated.event, LinearEvent::Unsupported));
    assert_eq!(unrelated.delivery_id, "delivery");
}

#[tokio::test]
async fn webhook_route_forwards_only_workflow_notifications_and_keeps_session_progress_best_effort()
{
    use std::sync::Arc;
    let server = MockServer::start().await;
    let acknowledgements = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(body_string_contains("Looma received the request"))
        .respond_with(move |_: &wiremock::Request| {
            if acknowledgements.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "data":{"result":{"success":true,"node":{"id":"activity"}}}
                }))
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    for (body, status) in [("brief outage", 503), ("working again", 200)] {
        Mock::given(body_string_contains("mutation CreateActivity"))
            .and(body_string_contains(body))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "data":{"result":{"success":true,"node":{"id":"activity"}}}
            })))
            .expect(1)
            .mount(&server)
            .await;
    }
    let db = tempfile::tempdir().unwrap();
    let store = crate::engine::store::Store::open(&db.path().join("looma.db"))
        .await
        .unwrap();
    let api = Arc::new(
        client(&server)
            .with_webhook_secret(WEBHOOK_SECRET.into())
            .with_session_store(store.pool().clone())
            .await
            .unwrap(),
    );
    let (events, mut received) = tokio::sync::mpsc::channel(8);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/webhooks/linear", listener.local_addr().unwrap());
    let router = webhook_router(api.clone(), events);
    let serving = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let http = reqwest::Client::new();
    let send = async |payload: Value, valid: bool, status: u16| {
        let body = serde_json::to_vec_pretty(&payload).unwrap();
        let signature = if valid {
            signature(&body)
        } else {
            "invalid".into()
        };
        let response = http
            .post(&url)
            .header("Linear-Signature", signature)
            .header("Linear-Delivery", "delivery-1")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert!(response.bytes().await.unwrap().is_empty());
    };

    send(current_webhook("Issue", "update"), false, 404).await;
    send(
        current_webhook("AppUserNotification", "issueSubscribed"),
        true,
        200,
    )
    .await;
    send(current_webhook("Issue", "update"), true, 200).await;
    assert!(matches!(
        received.try_recv().unwrap(),
        IssueNotification::IssueChanged {
            removed: false,
            human_routing_change: true,
            ..
        }
    ));

    let mut own = current_webhook("Comment", "create");
    own["data"]["userId"] = json!("bot");
    send(own, true, 200).await;
    let mut reaction = current_webhook("Comment", "update");
    reaction["updatedFrom"] = json!({"reactionData": {}});
    send(reaction, true, 200).await;
    assert!(received.try_recv().is_err());
    send(current_webhook("Comment", "update"), true, 200).await;
    assert!(
        matches!(received.try_recv().unwrap(), IssueNotification::CommentChanged { author_id, .. } if author_id == "human")
    );

    let mut legacy = current_webhook("AgentSessionEvent", "prompted");
    legacy["agentActivity"]["signal"] = Value::Null;
    send(legacy, true, 200).await;
    assert!(
        matches!(received.try_recv().unwrap(), IssueNotification::SessionPrompted { issue_id, .. } if issue_id == "issue")
    );
    assert!(api.sessions.lock().await.is_empty());
    send(current_webhook("AgentSessionEvent", "created"), true, 503).await;
    assert!(received.try_recv().is_err());
    assert!(api.sessions.lock().await.is_empty());
    send(current_webhook("AgentSessionEvent", "created"), true, 200).await;
    assert!(matches!(received.try_recv().unwrap(),
        IssueNotification::SessionCreated { issue_id } if issue_id == "issue"));
    assert_eq!(
        api.issue_activity(
            "issue",
            ActivityContent::Thought {
                body: "brief outage"
            },
            true,
        )
        .await,
        Some(false)
    );
    assert_eq!(
        api.issue_activity(
            "issue",
            ActivityContent::Thought {
                body: "working again"
            },
            true,
        )
        .await,
        Some(true)
    );
    let mut prompt = current_webhook("AgentSessionEvent", "prompted");
    prompt["agentActivity"]["signal"] = Value::Null;
    prompt["agentActivity"]["content"]["body"] = json!("Keep the existing response shape.");
    let mut foreign = prompt.clone();
    foreign["agentActivity"]["agentSessionId"] = json!("another-session");
    send(foreign, true, 200).await;
    assert!(received.try_recv().is_err());
    send(prompt, true, 200).await;
    assert!(matches!(received.try_recv().unwrap(),
        IssueNotification::SessionPrompted { issue_id, prompt }
        if issue_id == "issue" && prompt.session_id == "session" && prompt.id == "activity"
            && prompt.author_id == "human" && prompt.body == "Keep the existing response shape."
    ));
    let restored = client(&server)
        .with_session_store(store.pool().clone())
        .await
        .unwrap();
    assert_eq!(
        restored
            .sessions
            .lock()
            .await
            .get("issue")
            .map(String::as_str),
        Some("session")
    );
    let mut stale_stop = current_webhook("AgentSessionEvent", "prompted");
    stale_stop["agentSession"]["id"] = json!("older-session");
    send(stale_stop, true, 200).await;
    send(current_webhook("AgentSessionEvent", "prompted"), true, 200).await;
    assert!(
        matches!(received.try_recv().unwrap(), IssueNotification::StopRequested { issue_id } if issue_id == "issue")
    );
    assert!(received.try_recv().is_err());
    serving.abort();
}
