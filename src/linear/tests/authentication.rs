use super::*;
use wiremock::matchers::{body_string, method};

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

#[tokio::test]
async fn app_oauth_renews_after_unauthorized_and_reuses_verified_actor() {
    let server = MockServer::start().await;
    let api = initialized(&server).await;
    token()
        .respond_with(grant("renewed", APP_SCOPES))
        .expect(1)
        .mount(&server)
        .await;
    viewer("Bearer renewed", "bot", "org")
        .expect(1)
        .mount(&server)
        .await;
    issue_request("Bearer initial")
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    issue_request("Bearer renewed")
        .respond_with(result(page(json!([issue_data()]))))
        .expect(2)
        .mount(&server)
        .await;
    assert!(api.issue("i").await.unwrap().is_some());
    assert!(api.issue("i").await.unwrap().is_some());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 7);
    assert_eq!(
        requests[2].body_json::<Value>().unwrap(),
        requests[5].body_json::<Value>().unwrap()
    );
}

#[tokio::test]
async fn app_oauth_rejects_a_grant_without_delegation_scope_or_an_app_viewer() {
    let server = MockServer::start().await;
    token()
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
        authenticate(&server).await,
        Err(LinearError::Block(_))
    ));

    server.verify().await;
    server.reset().await;
    token()
        .respond_with(grant("token", APP_SCOPES))
        .expect(1)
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
        authenticate(&server).await,
        Err(LinearError::Block(_))
    ));
}

async fn authenticate(server: &MockServer) -> Result<LinearClient> {
    LinearClient::new_at(format!("{}/graphql", server.uri()), oauth(server)).await
}

fn token() -> MockBuilder {
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(header("authorization", "Basic Y2xpZW50OnNlY3JldA=="))
        .and(body_string(
            "grant_type=client_credentials&scope=read%2Cwrite%2Capp%3Aassignable%2Capp%3Amentionable",
        ))
}

fn viewer(bearer: &str, actor: &str, organization: &str) -> Mock {
    operation("query Viewer")
        .and(header("authorization", bearer.to_owned()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":{"viewer":{"id":actor,"app":true,"active":true},"organization":{"id":organization}}
        })))
}

fn issue_request(bearer: &str) -> MockBuilder {
    operation("query Issues")
        .and(header("authorization", bearer.to_owned()))
        .and(body_partial_json(json!({"variables":{"id":"i"}})))
}

async fn initialized(server: &MockServer) -> LinearClient {
    token()
        .respond_with(grant("initial", APP_SCOPES))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(server)
        .await;
    viewer("Bearer initial", "bot", "org")
        .expect(1)
        .mount(server)
        .await;
    authenticate(server).await.unwrap()
}

#[tokio::test]
async fn authentication_distinguishes_temporary_failure_from_invalid_credentials() {
    let server = MockServer::start().await;
    for status in [503, 401] {
        token()
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        let failure = authenticate(&server).await;
        assert!(matches!(
            (status, failure),
            (503, Err(LinearError::Retry(..))) | (401, Err(LinearError::Block(_)))
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        server.verify().await;
        server.reset().await;
    }
    let api = initialized(&server).await;
    issue_request("Bearer initial")
        .respond_with(result(page(json!([issue_data()]))))
        .expect(1)
        .mount(&server)
        .await;
    assert!(api.issue("i").await.unwrap().is_some());
}

#[tokio::test]
async fn expired_credential_is_renewed_once_for_concurrent_operations() {
    let server = MockServer::start().await;
    let api = initialized(&server).await;
    api.credential.lock().await.renew_at = Instant::now();
    token()
        .respond_with(grant("renewed", APP_SCOPES))
        .expect(1)
        .mount(&server)
        .await;
    viewer("Bearer renewed", "bot", "org")
        .expect(1)
        .mount(&server)
        .await;
    issue_request("Bearer renewed")
        .respond_with(result(page(json!([issue_data()]))))
        .expect(2)
        .mount(&server)
        .await;
    let (first, second) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(api.issue("i"), api.issue("i"))
    })
    .await
    .unwrap();
    assert!(first.unwrap().is_some());
    assert!(second.unwrap().is_some());
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
}

#[tokio::test]
async fn renewed_credential_rejection_stops_after_one_replay() {
    let server = MockServer::start().await;
    let api = initialized(&server).await;
    token()
        .respond_with(grant("renewed", APP_SCOPES))
        .expect(1)
        .mount(&server)
        .await;
    viewer("Bearer renewed", "bot", "org")
        .expect(1)
        .mount(&server)
        .await;
    for bearer in ["Bearer initial", "Bearer renewed"] {
        issue_request(bearer)
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
    }
    let outcome = tokio::time::timeout(Duration::from_secs(8), api.issue("i"))
        .await
        .unwrap();
    assert!(matches!(outcome, Err(LinearError::Block(_))), "{outcome:?}");
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
}

#[tokio::test]
async fn renewal_blocks_a_changed_app_or_organization_before_sending_the_operation() {
    let server = MockServer::start().await;
    for (actor, organization) in [("different-app", "org"), ("bot", "different-org")] {
        let api = initialized(&server).await;
        api.credential.lock().await.renew_at = Instant::now();
        token()
            .respond_with(grant("renewed", APP_SCOPES))
            .expect(1)
            .mount(&server)
            .await;
        viewer("Bearer renewed", actor, organization)
            .expect(1)
            .mount(&server)
            .await;
        assert!(matches!(api.issue("i").await, Err(LinearError::Block(_))));
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
        server.verify().await;
        server.reset().await;
    }
}

#[tokio::test]
async fn renewal_failure_leaves_client_able_to_recover() {
    let server = MockServer::start().await;
    let api = initialized(&server).await;
    api.credential.lock().await.renew_at = Instant::now();
    token()
        .respond_with(ResponseTemplate::new(503))
        .with_priority(2)
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    token()
        .respond_with(grant("renewed", APP_SCOPES))
        .expect(1)
        .mount(&server)
        .await;
    viewer("Bearer renewed", "bot", "org")
        .expect(1)
        .mount(&server)
        .await;
    issue_request("Bearer renewed")
        .respond_with(result(page(json!([issue_data()]))))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(api.issue("i").await, Err(LinearError::Retry(..))));
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    assert!(api.issue("i").await.unwrap().is_some());
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
}
