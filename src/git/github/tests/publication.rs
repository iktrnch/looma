use super::*;

const CREATE: &str = "pulls";
const PULL: &str = "pulls/7";

#[tokio::test]
async fn publication_creates_or_recovers_the_same_draft_and_reuses_matching_metadata() {
    for first_response in ["success", "lost", "temporary failure"] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        let state = Arc::new(Mutex::new(None::<Value>));
        let found = state.clone();
        request("GET", CREATE)
            .and(query_param("head", "org:looma/x"))
            .respond_with(move |_: &Request| {
                ok(if found.lock().unwrap().is_some() {
                    json!([{"number":7}])
                } else {
                    json!([])
                })
            })
            .expect(2)
            .mount(&server)
            .await;
        let expected =
            json!({"title":"A-1","body":"description","head":BRANCH,"base":"main","draft":true});
        if first_response == "temporary failure" {
            next(
                &server,
                request("POST", CREATE).and(body_json(&expected)),
                status(503),
            )
            .await;
        }
        let created = state.clone();
        request("POST", CREATE)
            .and(body_json(expected))
            .respond_with(move |req: &Request| {
                let metadata: Value = req.body_json().unwrap();
                let mut current = pr();
                current["title"] = metadata["title"].clone();
                current["body"] = metadata["body"].clone();
                current["draft"] = metadata["draft"].clone();
                current["mergeable"] = json!(false);
                *created.lock().unwrap() = Some(current);
                if first_response == "lost" {
                    lost()
                } else {
                    ok(json!({"number":7}))
                }
            })
            .expect(1)
            .mount(&server)
            .await;
        let read = state.clone();
        request("GET", PULL)
            .respond_with(move |_: &Request| ok(read.lock().unwrap().clone().unwrap()))
            .mount(&server)
            .await;
        let first = github
            .publish(&repo(), BRANCH, None, HEAD, "A-1", "description")
            .await;
        if first_response == "success" {
            assert_eq!(first.unwrap().number, 7);
        } else {
            assert!(
                matches!(first, Err(Fault::Retry(..))),
                "{first_response}: {first:?}"
            );
        }
        let resumed = github
            .publish(&repo(), BRANCH, None, HEAD, "A-1", "description")
            .await
            .unwrap();
        assert_eq!(
            (resumed.number, resumed.draft, resumed.head.as_str()),
            (7, true, HEAD)
        );
        assert_eq!(
            writes(&server).await.len(),
            if first_response == "temporary failure" {
                2
            } else {
                1
            }
        );
        assert_eq!(
            state.lock().unwrap().as_ref().unwrap()["body"],
            "description"
        );
    }
}

#[tokio::test]
async fn metadata_update_is_reconciled_without_recreating_the_pr() {
    for lost_result in [false, true] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        let mut original = pr();
        original["title"] = json!("Old title");
        original["body"] = json!("Old body");
        original["mergeable"] = json!(false);
        let state = Arc::new(Mutex::new(original));
        let read = state.clone();
        request("GET", PULL)
            .respond_with(move |_: &Request| ok(read.lock().unwrap().clone()))
            .mount(&server)
            .await;
        let update = state.clone();
        request("PATCH", PULL)
            .and(body_json(json!({"title":"New title","body":"New body"})))
            .respond_with(move |req: &Request| {
                let data: Value = req.body_json().unwrap();
                let mut pr = update.lock().unwrap();
                pr["title"] = data["title"].clone();
                pr["body"] = data["body"].clone();
                if lost_result { lost() } else { ok(pr.clone()) }
            })
            .expect(1)
            .mount(&server)
            .await;
        let first = github
            .publish(&repo(), BRANCH, Some(7), HEAD, "New title", "New body")
            .await;
        if lost_result {
            assert!(matches!(first, Err(Fault::Retry(..))), "{first:?}");
        } else {
            assert_eq!(first.unwrap().number, 7);
        }
        let recovered = github
            .publish(&repo(), BRANCH, Some(7), HEAD, "New title", "New body")
            .await
            .unwrap();
        assert_eq!((recovered.number, recovered.draft), (7, true));
        assert_eq!(state.lock().unwrap()["title"], "New title");
        assert_eq!(writes(&server).await.len(), 1);
    }
}

#[tokio::test]
async fn publication_does_not_write_when_existing_identity_or_draft_is_lost() {
    for (field, value, block) in [
        ("/state", json!("closed"), false),
        ("/merged", json!(true), false),
        ("/draft", json!(false), false),
        ("/base/ref", json!("other"), true),
        ("/head/sha", json!(OTHER_HEAD), false),
        ("missing", Value::Null, true),
        ("multiple", Value::Null, true),
    ] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        let known = if field == "multiple" {
            get(&server, CREATE, json!([{"number":7},{"number":8}])).await;
            None
        } else {
            let response = if field == "missing" {
                status(404)
            } else {
                let mut current = pr();
                *current.pointer_mut(field).unwrap() = value;
                ok(current)
            };
            request("GET", PULL)
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            Some(7)
        };
        let result = github
            .publish(&repo(), BRANCH, known, HEAD, "Title", "body")
            .await;
        assert!(
            matches!(
                (block, &result),
                (true, Err(Fault::Block(_))) | (false, Err(Fault::Changed))
            ),
            "{field}: {result:?}"
        );
        assert!(writes(&server).await.is_empty(), "{field}");
    }
}

#[tokio::test]
async fn publication_rejects_head_changed_by_the_time_metadata_is_observed() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    next(&server, request("GET", PULL), ok(pr())).await;
    request("PATCH", PULL)
        .and(body_json(json!({"title":"New","body":"body"})))
        .respond_with(ok(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    let mut after = pr();
    after["head"]["sha"] = json!(OTHER_HEAD);
    after["mergeable"] = json!(false);
    get(&server, PULL, after).await;
    assert!(matches!(
        github
            .publish(&repo(), BRANCH, Some(7), HEAD, "New", "body")
            .await,
        Err(Fault::Changed)
    ));
    assert_eq!(writes(&server).await.len(), 1);
}

fn draft_mutation(draft: bool) -> (&'static str, MockBuilder) {
    let mutation = if draft {
        "convertPullRequestToDraft"
    } else {
        "markPullRequestReadyForReview"
    };
    (
        mutation,
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(move |request: &Request| {
                let data: Value = request.body_json().unwrap();
                data["query"].as_str().unwrap().contains(mutation)
                    && data["variables"]["id"] == "PR_7"
            }),
    )
}

fn draft_response(mutation: &str, current: &Value) -> ResponseTemplate {
    ok(
        json!({"data":{(mutation):{"pullRequest":{"headRefOid":current["head"]["sha"],"baseRefOid":current["base"]["sha"],"isDraft":current["draft"]}}}}),
    )
}

async fn read_pr(server: &MockServer, current: &Arc<Mutex<Value>>) {
    let current = current.clone();
    request("GET", PULL)
        .respond_with(move |_: &Request| ok(current.lock().unwrap().clone()))
        .mount(server)
        .await;
}

#[tokio::test]
async fn draft_round_trip_reuses_remote_state_after_a_lost_readiness_result() {
    for lose_response in [false, true] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        let state = Arc::new(Mutex::new(pr()));
        read_pr(&server, &state).await;
        for draft in [false, true] {
            let (name, mock) = draft_mutation(draft);
            let write = state.clone();
            mock.respond_with(move |_: &Request| {
                let mut state = write.lock().unwrap();
                state["draft"] = json!(draft);
                if lose_response && !draft {
                    lost()
                } else {
                    draft_response(name, &state)
                }
            })
            .expect(1)
            .mount(&server)
            .await;
        }
        let observed = draft_pr(true);
        let ready = github.set_draft(&repo(), BRANCH, &observed, false).await;
        if lose_response {
            assert!(matches!(ready, Err(Fault::Retry(..))), "{ready:?}");
        } else {
            ready.unwrap();
        }
        assert_eq!(state.lock().unwrap()["draft"], false);
        github
            .set_draft(&repo(), BRANCH, &observed, false)
            .await
            .unwrap();
        for _ in 0..2 {
            github
                .set_draft(&repo(), BRANCH, &observed, true)
                .await
                .unwrap();
        }
        assert_eq!(state.lock().unwrap()["draft"], true);
        assert_eq!(writes(&server).await.len(), 2);
    }
}

#[tokio::test]
async fn readiness_checks_revisions_and_pr_state_before_mutating() {
    for (field, value) in [
        ("/head/sha", json!(OTHER_HEAD)),
        ("/base/sha", json!(OTHER_HEAD)),
        ("/state", json!("closed")),
        ("/merged", json!(true)),
        ("/mergeable", json!(false)),
    ] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        let mut current = pr();
        *current.pointer_mut(field).unwrap() = value;
        get(&server, PULL, current).await;
        let outcome = github
            .set_draft(&repo(), BRANCH, &draft_pr(true), false)
            .await;
        assert!(
            matches!(outcome, Err(Fault::Changed)),
            "{field}: {outcome:?}"
        );
        assert!(writes(&server).await.is_empty(), "{field}");
    }
}

#[tokio::test]
async fn revision_change_during_readiness_is_compensated_back_to_draft() {
    for changed in ["head", "base"] {
        let server = MockServer::start().await;
        let github = github(&server).await;
        let state = Arc::new(Mutex::new(pr()));
        read_pr(&server, &state).await;
        let (name, ready) = draft_mutation(false);
        let write = state.clone();
        ready
            .respond_with(move |_: &Request| {
                let mut pr = write.lock().unwrap();
                pr["draft"] = json!(false);
                pr[changed]["sha"] = json!(OTHER_HEAD);
                draft_response(name, &pr)
            })
            .expect(1)
            .mount(&server)
            .await;
        let (name, restore) = draft_mutation(true);
        let write = state.clone();
        restore
            .respond_with(move |_: &Request| {
                let mut pr = write.lock().unwrap();
                pr["draft"] = json!(true);
                draft_response(name, &pr)
            })
            .expect(1)
            .mount(&server)
            .await;
        assert!(matches!(
            github
                .set_draft(&repo(), BRANCH, &draft_pr(true), false)
                .await,
            Err(Fault::Changed)
        ));
        assert_eq!(state.lock().unwrap()["draft"], true);
        assert_eq!(state.lock().unwrap()[changed]["sha"], OTHER_HEAD);
    }
}

#[tokio::test]
async fn readiness_retry_restores_draft_after_failed_compensation() {
    let server = MockServer::start().await;
    let github = github(&server).await;
    let state = Arc::new(Mutex::new(pr()));
    read_pr(&server, &state).await;
    let (name, ready) = draft_mutation(false);
    let write = state.clone();
    ready
        .respond_with(move |_: &Request| {
            let mut pr = write.lock().unwrap();
            pr["draft"] = json!(false);
            pr["head"]["sha"] = json!(OTHER_HEAD);
            draft_response(name, &pr)
        })
        .expect(1)
        .mount(&server)
        .await;
    next(&server, draft_mutation(true).1, status(503)).await;
    let (name, restore) = draft_mutation(true);
    let write = state.clone();
    restore
        .respond_with(move |_: &Request| {
            let mut pr = write.lock().unwrap();
            pr["draft"] = json!(true);
            draft_response(name, &pr)
        })
        .mount(&server)
        .await;
    let observed = draft_pr(true);
    assert!(matches!(
        github.set_draft(&repo(), BRANCH, &observed, false).await,
        Err(Fault::Retry(..))
    ));
    assert_eq!(state.lock().unwrap()["draft"], false);
    let still_ready = draft_response(name, &state.lock().unwrap());
    next(&server, draft_mutation(true).1, still_ready).await;
    assert!(matches!(
        github.set_draft(&repo(), BRANCH, &observed, false).await,
        Err(Fault::Retry(..))
    ));
    assert!(
        github
            .set_draft(&repo(), BRANCH, &observed, false)
            .await
            .is_err()
    );
    let draft_after_retry = state.lock().unwrap()["draft"].clone();
    github
        .set_draft(&repo(), BRANCH, &observed, true)
        .await
        .unwrap();
    assert_eq!(state.lock().unwrap()["draft"], true);
    assert_eq!(
        draft_after_retry, true,
        "replaying readiness left the changed PR ready until an explicit draft request"
    );
}
