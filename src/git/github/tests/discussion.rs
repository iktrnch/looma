use super::*;

#[tokio::test]
async fn replies_to_the_inline_root_and_reacts_to_the_received_comment() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    get(
        &server,
        "pulls/7/comments",
        json!([
            {"body":"<!-- looma-reply:inline-19 -->", "user":account("looma[bot]", "Bot"), "in_reply_to_id":17},
            {"body":"<!-- looma-reply:inline-19 -->", "user":account("unrelated[bot]", "Bot"), "in_reply_to_id":18}
        ]),
    )
    .await;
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
            json!({"body":"Updated the comparison.\n\n<!-- looma-reply:inline-19 -->"}),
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

fn message(thread: Thread, login: &str) -> Message {
    Message {
        authorized: false,
        id: "fixture-message".into(),
        thread,
        author: login.into(),
        body: "Please check this.".into(),
        path: None,
        line: None,
        diff_hunk: None,
        parent: None,
    }
}

#[tokio::test]
async fn message_permission_and_optional_review_context_recover_independently() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    for login in ["", "alice/owner", "alice?permission=admin"] {
        assert!(
            !github
                .authorize_message(&repo(), 7, &mut message(Thread::Comment(19), login))
                .await
                .unwrap()
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    for (login, permission, eligible) in [
        ("writer", "write", true),
        ("maintainer", "maintain", true),
        ("admin", "admin", true),
        ("reader", "read", false),
        ("stranger", "none", false),
    ] {
        get(
            &server,
            &format!("collaborators/{login}/permission"),
            json!({"permission":permission}),
        )
        .await;
        assert_eq!(
            github
                .authorize_message(&repo(), 7, &mut message(Thread::Comment(19), login))
                .await
                .unwrap(),
            eligible,
            "{permission}"
        );
    }
    next(
        &server,
        request("GET", "collaborators/reviewer/permission"),
        status(503),
    )
    .await;
    get(
        &server,
        "collaborators/reviewer/permission",
        json!({"permission":"write"}),
    )
    .await;
    next(&server, request("GET", "pulls/7/reviews/8"), status(404)).await;
    get(
        &server,
        "pulls/7/reviews/8",
        json!({"body":"Review details","user":{"login":"reviewer"}}),
    )
    .await;
    let mut review = message(
        Thread::Inline {
            id: 19,
            parent: None,
            review: Some(8),
        },
        "reviewer",
    );
    assert!(matches!(
        github.authorize_message(&repo(), 7, &mut review).await,
        Err(Fault::Retry(..))
    ));
    assert!(review.parent.is_none());
    assert!(
        github
            .authorize_message(&repo(), 7, &mut review)
            .await
            .unwrap()
    );
    assert!(
        review.parent.is_none(),
        "unavailable context must be optional"
    );
    assert!(
        github
            .authorize_message(&repo(), 7, &mut review)
            .await
            .unwrap()
    );
    assert_eq!(review.parent.as_deref(), Some("reviewer: Review details"));
    assert!(writes(&server).await.is_empty());
}

#[tokio::test]
async fn responses_use_the_expected_thread_and_can_send_reply_reaction_or_neither() {
    for (thread, reply, actionable, routes) in [
        (
            Thread::Comment(19),
            Some("Changed"),
            false,
            vec!["issues/7/comments"],
        ),
        (
            Thread::Comment(19),
            None,
            true,
            vec!["issues/comments/19/reactions"],
        ),
        (
            Thread::Inline {
                id: 19,
                parent: None,
                review: None,
            },
            Some("Changed"),
            true,
            vec!["pulls/7/comments/19/replies", "pulls/comments/19/reactions"],
        ),
        (
            Thread::Review(8),
            Some("Changed"),
            true,
            vec!["issues/7/comments"],
        ),
        (Thread::Comment(19), None, false, vec![]),
    ] {
        let server = MockServer::start().await;
        let github = if routes.is_empty() {
            app(&server.uri(), &[repo()])
        } else {
            github(&server).await
        };
        if reply.is_some() {
            let list = match thread {
                Thread::Inline { .. } => "pulls/7/comments",
                _ => "issues/7/comments",
            };
            get(&server, list, json!([])).await;
        }
        for route in &routes {
            let reaction = route.ends_with("/reactions");
            let body = if reaction {
                json!({"content":"+1"})
            } else {
                json!({"body":"Changed\n\n<!-- looma-reply:fixture-message -->"})
            };
            request("POST", route)
                .and(body_json(body))
                .respond_with(if reaction { status(503) } else { ok(json!({})) })
                .expect(1)
                .mount(&server)
                .await;
        }
        github
            .respond_to_message(&repo(), 7, &message(thread, "alice"), reply, actionable)
            .await
            .unwrap();
        assert_eq!(writes(&server).await.len(), routes.len());
        if routes.is_empty() {
            assert!(server.received_requests().await.unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn reply_recovers_from_temporary_rejection_before_acknowledging() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    let msg = message(Thread::Comment(19), "alice");
    get(&server, "issues/7/comments", json!([])).await;
    next(&server, request("POST", "issues/7/comments"), status(503)).await;
    for (route, body) in [
        (
            "issues/7/comments",
            json!({"body":"Done\n\n<!-- looma-reply:fixture-message -->"}),
        ),
        ("issues/comments/19/reactions", json!({"content":"+1"})),
    ] {
        request("POST", route)
            .and(body_json(body))
            .respond_with(ok(json!({})))
            .expect(1)
            .mount(&server)
            .await;
    }
    assert!(matches!(
        github
            .respond_to_message(&repo(), 7, &msg, Some("Done"), true)
            .await,
        Err(Fault::Retry(..))
    ));
    assert_eq!(writes(&server).await.len(), 1);
    github
        .respond_to_message(&repo(), 7, &msg, Some("Done"), true)
        .await
        .unwrap();
    assert_eq!(writes(&server).await.len(), 3);
}

#[tokio::test]
async fn lost_reply_response_does_not_duplicate_the_remote_comment_on_retry() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    let stored = Arc::new(Mutex::new(Vec::<Value>::new()));
    let write = stored.clone();
    request("POST", "issues/7/comments")
        .respond_with(move |req: &Request| {
            let mut stored = write.lock().unwrap();
            let comment: Value = req.body_json().unwrap();
            assert_eq!(
                comment["body"].as_str().unwrap().lines().next(),
                Some("Done")
            );
            stored.push(comment);
            if stored.len() == 1 {
                lost()
            } else {
                ok(json!({"id":22}))
            }
        })
        .mount(&server)
        .await;
    let read = stored.clone();
    request("GET", "issues/7/comments")
        .respond_with(move |_: &Request| {
            ok(json!(
                read.lock()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(i, comment)| json!({
                        "id":21+i,"node_id":format!("C{}",21+i),"body":comment["body"],
                        "url":"https://example.invalid","html_url":"https://example.invalid",
                        "created_at":"2026-12-22T12:00:00Z","user":account("looma[bot]","Bot")
                    }))
                    .collect::<Vec<_>>()
            ))
        })
        .mount(&server)
        .await;
    let msg = message(Thread::Comment(19), "alice");
    assert!(matches!(
        github
            .respond_to_message(&repo(), 7, &msg, Some("Done"), false)
            .await,
        Err(Fault::Retry(..))
    ));
    assert_eq!(
        stored.lock().unwrap().len(),
        1,
        "the first reply reached GitHub"
    );
    github
        .respond_to_message(&repo(), 7, &msg, Some("Done"), false)
        .await
        .unwrap();
    assert_eq!(
        stored.lock().unwrap().len(),
        1,
        "retry created a duplicate reply"
    );
}
