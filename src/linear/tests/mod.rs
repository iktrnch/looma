use super::*;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockBuilder, MockServer, ResponseTemplate,
    matchers::{body_partial_json, body_string_contains, header, path},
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

mod authentication;
mod comments;
mod queries;
mod sessions;
mod transitions;
mod webhooks;

fn operation(name: &str) -> MockBuilder {
    Mock::given(path("/graphql")).and(body_string_contains(name.to_owned()))
}

fn result(value: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"data":{"result":value}}))
}

fn accepted_mutation(id: &str) -> ResponseTemplate {
    result(json!({"success":true,"node":{"id":id}}))
}

fn next_page(nodes: Value, cursor: Option<&str>) -> Value {
    json!({"nodes":nodes,"pageInfo":{"hasNextPage":true,"endCursor":cursor}})
}

// A remote write may be committed even when its result never reaches the caller.
fn lost_response() -> ResponseTemplate {
    ResponseTemplate::new(200).insert_header("connection", "close")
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
