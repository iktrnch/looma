use super::*;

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
    // Each invalid candidate would beat "answer" if the authorization check let it through.
    let mut stale = fresh.clone();
    stale["id"] = json!("0-stale");
    stale["createdAt"] = json!("2026-12-20T11:30:00+01:00");
    let mut other_issue = fresh.clone();
    other_issue["id"] = json!("0-other-issue");
    other_issue["issueId"] = json!("elsewhere");
    let mut other_thread = fresh.clone();
    other_thread["id"] = json!("0-other-thread");
    other_thread["parentId"] = json!("different");
    let mut stranger = fresh.clone();
    stranger["id"] = json!("0-stranger");
    stranger["user"]["id"] = json!("teammate");
    let mut app = fresh.clone();
    app["id"] = json!("0-app");
    app["user"]["app"] = json!(true);
    let mut bot_display = fresh.clone();
    bot_display["id"] = json!("0-bot-display");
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
        .authorized_reply("issue", "question", "human")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply.id, "answer");
    assert_eq!(reply.body, "Use the default");
}

const MARKER: &str = "looma-id";
const BODY: &str = "looma-id\n\nSummary";

fn publication_id(request: &wiremock::Request) -> String {
    request.body_json::<Value>().unwrap()["variables"]["input"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn publication() -> MockBuilder {
    operation("mutation Publish").and(body_partial_json(json!({"variables":{"input":{
        "issueId":"issue","body":BODY,"doNotSubscribeToIssue":true
    }}})))
}

#[tokio::test]
async fn publication_reuses_visible_comment_after_success_or_lost_result() {
    use std::sync::{Arc, Mutex};
    for lost in [false, true] {
        let server = MockServer::start().await;
        let api = client(&server);
        let committed = Arc::new(Mutex::new(None::<String>));
        let visible = committed.clone();
        operation("query Comments")
            .and(body_partial_json(
                json!({"variables":{"id":"issue","after":null}}),
            ))
            .respond_with(move |_: &wiremock::Request| {
                let mut comments = vec![comment_data("fake", "human", None, BODY)];
                if let Some(id) = visible.lock().unwrap().as_deref() {
                    comments.push(comment_data(id, "bot", None, BODY));
                }
                result(json!({"page":page(json!(comments))}))
            })
            .expect(2)
            .mount(&server)
            .await;
        publication()
            .respond_with(move |request: &wiremock::Request| {
                let id = publication_id(request);
                *committed.lock().unwrap() = Some(id.clone());
                if lost {
                    lost_response()
                } else {
                    accepted_mutation(&id)
                }
            })
            .expect(1)
            .mount(&server)
            .await;
        let first = api.publish_comment("issue", MARKER, BODY).await;
        let recovered = api.publish_comment("issue", MARKER, BODY).await.unwrap();
        if lost {
            assert!(matches!(first, Err(LinearError::Retry(..))), "{first:?}");
        } else {
            assert_eq!(first.unwrap(), recovered);
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(recovered, publication_id(&requests[1]));
        assert!(uuid::Uuid::parse_str(&recovered).is_ok());
    }
}

#[tokio::test]
async fn publication_reuses_uuid_during_delayed_visibility_or_mutation_failure() {
    for temporary_failure in [false, true] {
        let server = MockServer::start().await;
        let api = client(&server);
        operation("query Comments")
            .respond_with(result(json!({"page":page(json!([]))})))
            .expect(2)
            .mount(&server)
            .await;
        if temporary_failure {
            publication()
                .respond_with(ResponseTemplate::new(503))
                .with_priority(1)
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
        }
        publication()
            .respond_with(|request: &wiremock::Request| accepted_mutation(&publication_id(request)))
            .expect(if temporary_failure { 1 } else { 2 })
            .mount(&server)
            .await;
        let first = api.publish_comment("issue", MARKER, BODY).await;
        let retry = api.publish_comment("issue", MARKER, BODY).await.unwrap();
        if temporary_failure {
            assert!(matches!(first, Err(LinearError::Retry(..))), "{first:?}");
        } else {
            assert_eq!(first.unwrap(), retry);
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(retry, publication_id(&requests[1]));
        assert_eq!(retry, publication_id(&requests[3]));
    }
}

#[tokio::test]
async fn publication_finds_existing_comment_on_later_page_without_writing() {
    let server = MockServer::start().await;
    for (cursor, response) in [
        (
            None,
            next_page(
                json!([comment_data("fake", "human", None, BODY)]),
                Some("next"),
            ),
        ),
        (
            Some("next"),
            page(json!([comment_data("existing", "bot", None, BODY)])),
        ),
    ] {
        operation("query Comments")
            .and(body_partial_json(
                json!({"variables":{"id":"issue","after":cursor}}),
            ))
            .respond_with(result(json!({"page":response})))
            .expect(1)
            .mount(&server)
            .await;
    }
    assert_eq!(
        client(&server)
            .publish_comment("issue", MARKER, BODY)
            .await
            .unwrap(),
        "existing"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn publication_does_not_write_after_lookup_failure_and_checks_returned_id() {
    let server = MockServer::start().await;
    let api = client(&server);
    operation("query Comments")
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    operation("query Comments")
        .respond_with(result(json!({"page":page(json!([]))})))
        .expect(1)
        .mount(&server)
        .await;
    publication()
        .respond_with(accepted_mutation("wrong-id"))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        api.publish_comment("issue", MARKER, BODY).await,
        Err(LinearError::Retry(..))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert!(matches!(
        api.publish_comment("issue", MARKER, BODY).await,
        Err(LinearError::Retry(..))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

fn reply_page(children: Value) -> ResponseTemplate {
    let mut root = comment_data("question", "bot", None, "Which option?");
    root["page"] = page(children);
    result(root)
}

#[tokio::test]
async fn clarification_waits_through_irrelevant_replies_and_recovers_after_api_failure() {
    let server = MockServer::start().await;
    let api = client(&server);
    let mut answer = comment_data("answer", "human", Some("question"), "Use the default");
    answer["createdAt"] = json!("2026-12-20T10:31:00Z");
    let mut stranger = answer.clone();
    stranger["user"]["id"] = json!("teammate");
    let mut other_thread = answer.clone();
    other_thread["parentId"] = json!("elsewhere");
    for (priority, response) in [
        (1, reply_page(json!([]))),
        (2, reply_page(json!([stranger, other_thread]))),
        (3, ResponseTemplate::new(503)),
        (4, reply_page(json!([answer]))),
    ] {
        operation("query Replies")
            .and(body_partial_json(
                json!({"variables":{"id":"question","after":null}}),
            ))
            .respond_with(response)
            .with_priority(priority)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    assert!(
        api.authorized_reply("issue", "question", "human")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        api.authorized_reply("issue", "question", "human")
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        api.authorized_reply("issue", "question", "human").await,
        Err(LinearError::Retry(..))
    ));
    let reply = api
        .authorized_reply("issue", "question", "human")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (reply.id.as_str(), reply.body.as_str()),
        ("answer", "Use the default")
    );
}

#[tokio::test]
async fn clarification_blocks_an_invalid_thread() {
    let server = MockServer::start().await;
    let mut root = comment_data("question", "bot", None, "Wrong issue");
    root["issueId"] = json!("elsewhere");
    root["page"] = page(json!([]));
    operation("query Replies")
        .respond_with(result(root))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        client(&server)
            .authorized_reply("issue", "question", "human")
            .await,
        Err(LinearError::Block(_))
    ));
}

#[tokio::test]
async fn clarification_blocks_an_unavailable_thread() {
    let server = MockServer::start().await;
    operation("query Replies")
        .respond_with(result(Value::Null))
        .expect(1)
        .mount(&server)
        .await;
    let outcome = client(&server)
        .authorized_reply("issue", "question", "human")
        .await;
    assert!(
        matches!(outcome, Err(LinearError::Block(_))),
        "expected Block for a missing clarification thread, got {outcome:?}"
    );
}

#[tokio::test]
async fn acknowledgement_recovers_after_rejection_and_timeout() {
    let server = MockServer::start().await;
    let api = client(&server);
    for (priority, response) in [
        (1, result(json!({"success":false,"node":null}))),
        (
            2,
            accepted_mutation("reaction").set_delay(Duration::from_secs(30)),
        ),
        (3, accepted_mutation("reaction")),
    ] {
        operation("mutation React")
            .and(body_partial_json(
                json!({"variables":{"input":{"commentId":"reply","emoji":"👍"}}}),
            ))
            .respond_with(response)
            .with_priority(priority)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    assert!(api.acknowledge_comment("reply").await.is_err());
    let outcome = tokio::time::timeout(Duration::from_secs(8), api.acknowledge_comment("reply"))
        .await
        .expect("acknowledgement exceeded its operation timeout");
    assert!(
        matches!(outcome, Err(LinearError::Retry(..))),
        "{outcome:?}"
    );
    api.acknowledge_comment("reply").await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}
