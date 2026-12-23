use super::*;
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, header_regex, method, path, query_param},
};

use std::sync::{Arc, Mutex};
use wiremock::{
    MockBuilder,
    matchers::{body_json, body_partial_json},
};

mod authentication;
mod discovery;
mod discussion;
mod publication;
mod reviews;

const PEM: &[u8] = include_bytes!("../../../../tests/fixtures/github-app-test.pem");
const OTHER_HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

fn app(uri: &str, repos: &[Repo]) -> Github {
    Github::app(123, PEM, repos, uri).unwrap()
}

async fn github(server: &MockServer) -> Github {
    Mock::given(method("GET"))
        .and(path("/app"))
        .and(header_regex(
            "authorization",
            r"(?i)^bearer [^.]+\.[^.]+\.[^.]+$",
        ))
        .respond_with(ok(json!({
            "id":123,"slug":"looma","node_id":"A123","name":"Looma","owner":account("owner","User"),
            "external_url":"https://example.invalid","html_url":"https://example.invalid",
            "permissions":{},"events":[]
        })))
        .expect(0..=1)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/app/installations/42/access_tokens"))
        .and(body_json(json!({"repositories":["repo"]})))
        .respond_with(token("fixture-token"))
        .expect(1)
        .mount(server)
        .await;
    app(&server.uri(), &[repo()])
}

fn token(value: &str) -> ResponseTemplate {
    ResponseTemplate::new(201)
        .set_body_json(json!({"token":value,"expires_at":"2099-01-01T00:00:00Z","permissions":{}}))
}

fn request(verb: &str, route: &str) -> MockBuilder {
    Mock::given(method(verb)).and(path(format!("/repos/org/repo/{route}")))
}

fn ok(body: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(body)
}

fn lost() -> ResponseTemplate {
    ResponseTemplate::new(200).insert_header("connection", "close")
}

fn status(code: u16) -> ResponseTemplate {
    ResponseTemplate::new(code).set_body_json(json!({"message":"fixture error"}))
}

async fn next(server: &MockServer, request: MockBuilder, response: ResponseTemplate) {
    request
        .respond_with(response)
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(server)
        .await;
}

async fn writes(server: &MockServer) -> Vec<Request> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method != "GET" && r.url.path() != "/app/installations/42/access_tokens")
        .collect()
}

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BRANCH: &str = "looma/x";
fn repo() -> Repo {
    Repo {
        key: "repo".into(),
        linear_team_id: "t".into(),
        linear_project_id: "p".into(),
        github_repo: "org/repo".into(),
        installation_id: 42,
        clone_url: "".into(),
        base_branch: "main".into(),
        required_checks: vec!["CI".into()],
        mixins: vec![],
    }
}

fn pr() -> Value {
    json!({"id":7,"url":"https://api.github.com/repos/org/repo/pulls/7","number":7,"node_id":"PR_7","draft":true,"state":"open","merged":false,"mergeable":true,"html_url":"https://github.com/org/repo/pull/7",
 "head":{"repo":{"id":1,"name":"repo","url":"https://api.github.com/repos/org/repo","full_name":"org/repo"},"ref":BRANCH,"sha":HEAD},"base":{"repo":{"id":1,"name":"repo","url":"https://api.github.com/repos/org/repo","full_name":"org/repo"},"ref":"main","sha":BASE}})
}

async fn get(server: &MockServer, route: &str, body: Value) {
    request("GET", route)
        .respond_with(ok(body))
        .mount(server)
        .await;
}

fn draft_pr(draft: bool) -> Pr {
    Pr {
        number: 7,
        url: "https://github.com/org/repo/pull/7".into(),
        head: HEAD.into(),
        base: BASE.into(),
        merged: false,
        closed: false,
        merge_sha: None,
        mergeable: Some(true),
        checks: Checks::Passed,
        draft,
    }
}

fn account(login: &str, kind: &str) -> Value {
    let mut author = json!({"login":login,"id":5,"node_id":"U5","type":kind,"site_admin":false,"gravatar_id":""});
    for field in [
        "avatar_url",
        "url",
        "html_url",
        "followers_url",
        "following_url",
        "gists_url",
        "starred_url",
        "subscriptions_url",
        "organizations_url",
        "repos_url",
        "events_url",
        "received_events_url",
    ] {
        author[field] = json!("https://example.invalid");
    }
    author
}
