use super::*;

#[tokio::test]
async fn transition_checks_current_delegation_and_state_before_writing() {
    let server = MockServer::start().await;
    let api = client(&server);
    for (case, nodes, expected, writes) in [
        ("eligible", json!([issue_data()]), Ok(()), 1),
        (
            "target reached",
            json!([{"id":"i","state":{"id":"done"},"delegate":{"id":"bot"}}]),
            Ok(()),
            0,
        ),
        (
            "human changed state",
            json!([{"id":"i","state":{"id":"review"},"delegate":{"id":"bot"}}]),
            Err(LinearError::Changed),
            0,
        ),
        (
            "human removed delegation",
            json!([{"id":"i","state":{"id":"todo"},"delegate":null}]),
            Err(LinearError::Changed),
            0,
        ),
        ("inaccessible", json!([]), Err(LinearError::Changed), 0),
    ] {
        Mock::given(body_string_contains("query Current"))
            .and(body_partial_json(json!({"variables":{"id":"i"}})))
            .respond_with(result(json!({"nodes":nodes})))
            .expect(1)
            .mount(&server)
            .await;
        expect_transition(&server, transition_result("i", "done"), writes).await;
        let actual = api.transition_delegated_issue("i", "todo", "done").await;
        assert!(
            matches!(
                (&actual, &expected),
                (Ok(()), Ok(())) | (Err(LinearError::Changed), Err(LinearError::Changed))
            ),
            "{case}: expected {expected:?}, got {actual:?}"
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1 + writes as usize,
            "{case}"
        );
        server.verify().await;
        server.reset().await;
    }
}

async fn expect_transition(server: &MockServer, response: ResponseTemplate, count: u64) {
    operation("mutation Transition")
        .and(body_partial_json(
            json!({"variables":{"id":"i","target":"done"}}),
        ))
        .respond_with(response)
        .expect(count)
        .mount(server)
        .await;
}

fn transition_result(id: &str, state: &str) -> ResponseTemplate {
    result(json!({"success":true,"node":{"id":id,"state":{"id":state}}}))
}

#[tokio::test]
async fn transition_recovers_from_lookup_and_mutation_failures() {
    let server = MockServer::start().await;
    let api = client(&server);
    let current = operation("query Current");
    current
        .respond_with(ResponseTemplate::new(503))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    operation("query Current")
        .respond_with(result(page(json!([issue_data()]))))
        .expect(2)
        .mount(&server)
        .await;
    let attempts = std::sync::atomic::AtomicUsize::new(0);
    operation("mutation Transition")
        .respond_with(move |_: &wiremock::Request| {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                ResponseTemplate::new(503)
            } else {
                transition_result("i", "done")
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    assert!(matches!(
        api.transition_delegated_issue("i", "todo", "done").await,
        Err(LinearError::Retry(..))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert!(matches!(
        api.transition_delegated_issue("i", "todo", "done").await,
        Err(LinearError::Retry(..))
    ));
    api.transition_delegated_issue("i", "todo", "done")
        .await
        .unwrap();
}

#[tokio::test]
async fn transition_reads_the_committed_state_after_losing_the_mutation_result() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let server = MockServer::start().await;
    let committed = Arc::new(AtomicBool::new(false));
    let state = committed.clone();
    operation("query Current")
        .respond_with(move |_: &wiremock::Request| {
            let state = if state.load(Ordering::SeqCst) {
                "done"
            } else {
                "todo"
            };
            result(json!({"nodes":[{"id":"i","delegate":{"id":"bot"},"state":{"id":state}}]}))
        })
        .expect(2)
        .mount(&server)
        .await;
    operation("mutation Transition")
        .and(body_partial_json(json!({"variables":{"target":"done"}})))
        .respond_with(move |_: &wiremock::Request| {
            committed.store(true, Ordering::SeqCst);
            lost_response()
        })
        .expect(1)
        .mount(&server)
        .await;
    let api = client(&server);
    assert!(matches!(
        api.transition_delegated_issue("i", "todo", "done").await,
        Err(LinearError::Retry(..))
    ));
    api.transition_delegated_issue("i", "todo", "done")
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn transition_rejects_unexpected_mutation_identity_or_state() {
    let server = MockServer::start().await;
    let api = client(&server);
    for (id, state) in [("other", "done"), ("i", "review")] {
        operation("query Current")
            .respond_with(result(page(json!([issue_data()]))))
            .expect(1)
            .mount(&server)
            .await;
        expect_transition(&server, transition_result(id, state), 1).await;
        let outcome = api.transition_delegated_issue("i", "todo", "done").await;
        assert!(
            matches!(
                (id, &outcome),
                ("other", Err(LinearError::Retry(..))) | ("i", Err(LinearError::Changed))
            ),
            "unexpected returned id={id}, state={state}: {outcome:?}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
        server.verify().await;
        server.reset().await;
    }
}
