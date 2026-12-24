use super::*;

#[tokio::test]
async fn installation_tokens_are_scoped_shared_with_git_and_refreshed() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::header_regex;

    let server = MockServer::start().await;
    let first = repo();
    let mut other = first.clone();
    other.installation_id = 43;
    other.github_repo = "elsewhere/project".into();
    let mut sibling = first.clone();
    sibling.github_repo = "org/another".into();
    let github = app(
        &server.uri(),
        &[first.clone(), sibling.clone(), other.clone()],
    );
    let requests = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/app/installations/42/access_tokens"))
        .and(header_regex(
            "authorization",
            r"^Bearer [^.]+\.[^.]+\.[^.]+$",
        ))
        .and(body_json(json!({"repositories":["repo","another"]})))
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
    for (repo, token) in [
        (&first, "renewed"),
        (&sibling, "renewed"),
        (&other, "other-installation"),
    ] {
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
    github.doctor(&sibling).await.unwrap();
    github.doctor(&other).await.unwrap();
    assert_eq!(
        github.git_authorization(&other).await.unwrap(),
        basic("other-installation")
    );
}

#[tokio::test]
async fn invalid_pem_fails_setup_and_token_acquisition_recovers_without_an_unauthenticated_read() {
    let server = MockServer::start().await;
    assert!(matches!(
        Github::app(123, b"invalid pem", &[repo()], &server.uri()),
        Err(Fault::Block(_))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
    let grant = || Mock::given(method("POST")).and(path("/app/installations/42/access_tokens"));
    next(&server, grant(), status(503)).await;
    grant()
        .respond_with(token("recovered"))
        .expect(1)
        .mount(&server)
        .await;
    request("GET", "pulls")
        .and(header("authorization", "Bearer recovered"))
        .respond_with(ok(json!([])))
        .expect(1)
        .mount(&server)
        .await;
    let github = app(&server.uri(), &[repo()]);
    assert!(matches!(
        github.discover(&repo(), BRANCH, None).await,
        Err(Fault::Retry(..))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert!(
        github
            .discover(&repo(), BRANCH, None)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn observation_preserves_error_disposition_and_recovers_on_the_next_read() {
    for (http, expected) in [
        (429, Fault::RateLimited(Some(42))),
        (403, Fault::RateLimited(Some(42))),
        (403, Fault::Block(String::new())),
        (409, Fault::Retry(String::new(), Some(42))),
        (422, Fault::Retry(String::new(), Some(42))),
        (503, Fault::Retry(String::new(), Some(42))),
        (200, Fault::Retry(String::new(), None)),
    ] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        let response = if http == 200 {
            ResponseTemplate::new(200).set_body_string("invalid JSON")
        } else {
            let response =
                ResponseTemplate::new(http).set_body_json(json!({"message":"sensitive-body"}));
            if matches!(expected, Fault::Block(_)) {
                response
            } else {
                response.insert_header("Retry-After", "42")
            }
        };
        next(&server, request("GET", "pulls/7"), response).await;
        let mut recovered = pr();
        recovered["mergeable"] = json!(false);
        recovered["draft"] = json!(false);
        get(&server, "pulls/7", recovered).await;
        let error = github.discover(&repo(), BRANCH, Some(7)).await.unwrap_err();
        assert_eq!(
            std::mem::discriminant(&error),
            std::mem::discriminant(&expected),
            "HTTP {http}: {error:?}"
        );
        match (&error, &expected) {
            (Fault::Retry(_, actual), Fault::Retry(_, expected))
            | (Fault::RateLimited(actual), Fault::RateLimited(expected)) => {
                assert_eq!(actual, expected, "HTTP {http}")
            }
            _ => {}
        }
        assert!(!error.to_string().contains("sensitive-body"));
        let result = github
            .discover(&repo(), BRANCH, Some(7))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (result.number, result.draft, result.closed),
            (7, false, false)
        );
        assert!(writes(&server).await.is_empty());
    }
}

#[tokio::test]
async fn observation_recovers_after_deadline_and_classifies_a_disconnected_peer() {
    let server = MockServer::start().await;
    let mut github = github(&server).await;
    // Acquire the token before reducing the deadline for this stalled read.
    github.git_authorization(&repo()).await.unwrap();
    github.deadline = Duration::from_secs(1);
    next(
        &server,
        request("GET", "pulls"),
        ok(json!([])).set_delay(Duration::from_secs(30)),
    )
    .await;
    get(&server, "pulls", json!([])).await;
    assert!(matches!(
        github.discover(&repo(), BRANCH, None).await,
        Err(Fault::Retry(..))
    ));
    github.deadline = Duration::from_secs(30);
    assert!(
        github
            .discover(&repo(), BRANCH, None)
            .await
            .unwrap()
            .is_none()
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer = app(
        &format!("http://{}", listener.local_addr().unwrap()),
        &[repo()],
    );
    let target = repo();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(peer.discover(&target, BRANCH, None), async {
            let (connection, _) = listener.accept().await.unwrap();
            drop(connection);
        })
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(Fault::Retry(..))), "{result:?}");
}
