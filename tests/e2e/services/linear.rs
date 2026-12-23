use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path},
};

const DATE: &str = "2026-01-08T16:33:12Z";
const STATES: [(&str, &str); 7] = [
    ("Backlog", "backlog"),
    ("Todo", "unstarted"),
    ("In Progress", "started"),
    ("In Review", "started"),
    ("Blocked", "started"),
    ("Done", "completed"),
    ("Canceled", "canceled"),
];

fn state(name: &str) -> Value {
    json!({"id":name,"name":name,"type":STATES.iter().find(|(n,_)| *n == name).unwrap().1})
}

fn page(nodes: Vec<Value>) -> Value {
    json!({"nodes":nodes,"pageInfo":{"hasNextPage":false,"endCursor":null}})
}

#[derive(Debug, Default)]
pub struct Data {
    pub issues: BTreeMap<String, Value>,
    pub comments: Vec<Value>,
    pub activities: Vec<Value>,
    pub reactions: Vec<Value>,
    pub sessions: BTreeMap<String, String>,
    pub events: Vec<String>,
    pub errors: Vec<String>,
}

pub struct Linear {
    pub server: MockServer,
    pub data: Arc<Mutex<Data>>,
}

impl Linear {
    pub async fn start(token: &str) -> Self {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token":token,"token_type":"Bearer","expires_in":3600,
                "scope":"read,write,app:assignable,app:mentionable"
            })))
            .mount(&server)
            .await;
        let data = Arc::new(Mutex::new(Data::default()));
        let context = data.clone();
        let auth = format!("Bearer {token}");
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(move |req: &Request| {
                let mut data = context.lock().unwrap();
                if req
                    .headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    != Some(&auth)
                {
                    data.errors.push("invalid Linear API credentials".into());
                    return ResponseTemplate::new(401);
                }
                match data.graphql(&req.body_json::<Value>().unwrap()) {
                    Some(reply) => ResponseTemplate::new(200).set_body_json(json!({"data":reply})),
                    None => ResponseTemplate::new(400).set_body_json(json!({"errors":[{
                        "message":"unhandled fixture request","extensions":{"code":"BAD_USER_INPUT"}
                    }]})),
                }
            })
            .mount(&server)
            .await;
        Self { server, data }
    }
}

impl Data {
    fn graphql(&mut self, req: &Value) -> Option<Value> {
        let query = req["query"].as_str().unwrap();
        let operation = query
            .split_whitespace()
            .nth(1)
            .unwrap()
            .split(['(', '{'])
            .next()
            .unwrap();
        let vars = &req["variables"];
        let id = vars["id"].as_str().unwrap_or_default();
        let input = &vars["input"];
        let mutation = |id| json!({"success":true,"node":{"id":id}});
        let result = match operation {
            "Viewer" => {
                return Some(
                    json!({"viewer":{"id":"bot","active":true,"app":true},"organization":{"id":"org"}}),
                );
            }
            "ProjectScope" => {
                json!({"id":id,"archivedAt":null,"page":page(vec![json!({"id":"team"})])})
            }
            "States" => json!({"page":page(STATES.iter().map(|(name,_)| state(name)).collect())}),
            "Issues" | "Current" => {
                json!({"nodes":self.issues.get(id).into_iter().collect::<Vec<_>>()})
            }
            "Transition" => {
                let issue = self.issues.get_mut(id)?;
                issue["state"] = state(vars["target"].as_str().unwrap());
                self.events.push(format!("{id} → {}", vars["target"]));
                json!({"success":true,"node":issue})
            }
            "Comments" => {
                json!({"page":page(self.comments.iter().filter(|c| c["issueId"] == id).cloned().collect())})
            }
            "Replies" => {
                let mut root = self.comments.iter().find(|c| c["id"] == id)?.clone();
                root["page"] = page(
                    self.comments
                        .iter()
                        .filter(|c| c["parentId"] == id)
                        .cloned()
                        .collect(),
                );
                root
            }
            "Publish" => {
                let id = input["id"].as_str().unwrap_or("app-comment");
                self.comment(
                    id,
                    input["issueId"].as_str()?,
                    None,
                    "bot",
                    input["body"].as_str()?,
                );
                mutation(id)
            }
            "CreateActivity" => {
                if !self
                    .sessions
                    .values()
                    .any(|id| input["agentSessionId"] == *id)
                {
                    self.errors
                        .push(format!("unknown Linear session in {input}"));
                    return None;
                }
                self.activities.push(input.clone());
                mutation("activity")
            }
            "React" => {
                self.reactions.push(input.clone());
                mutation("reaction")
            }
            _ => {
                self.errors.push(format!("unhandled Linear request: {req}"));
                return None;
            }
        };
        Some(json!({"result":result}))
    }

    pub fn issue(&mut self, id: &str, status: &str, description: &str) {
        self.issues.insert(id.into(), json!({
            "id":id,"identifier":format!("E2E-{id}"),"title":format!("Implement {id}"),"description":description,
            "assignee":{"id":"human"},"delegate":null,"state":state(status),"priority":2,
            "team":{"id":"team"},"project":{"id":"project"},"createdAt":DATE,"page":page(vec![])
        }));
    }

    pub fn issue_event(&mut self, id: &str, status: Option<&str>) -> Value {
        let issue = self.issues.get_mut(id).unwrap();
        let previous = if let Some(status) = status {
            let old = issue["state"]["id"].clone();
            issue["state"] = state(status);
            json!({"stateId":old})
        } else {
            issue["delegate"] = json!({"id":"bot"});
            json!({"delegateId":null})
        };
        let mut event = template(1);
        event["data"] = json!({
            "id":id,"identifier":issue["identifier"],"title":issue["title"],"priority":2,
            "stateId":issue["state"]["id"],"delegateId":"bot","assigneeId":"human",
            "description":issue["description"],"teamId":"team","projectId":"project",
            "createdAt":DATE,"updatedAt":DATE
        });
        event["updatedFrom"] = previous;
        event
    }

    pub fn session_event(&mut self, issue: &str, prompt: Option<(&str, bool)>) -> Value {
        let mut event = template(if prompt.is_some() { 5 } else { 4 });
        let session = self
            .sessions
            .entry(issue.into())
            .or_insert_with(|| format!("session-{issue}"));
        event["agentSession"]["issueId"] = json!(issue);
        event["agentSession"]["issue"] = Value::Null;
        event["agentSession"]["id"] = json!(session);
        event["agentActivity"]["agentSessionId"] = json!(session);
        event["agentActivity"]["id"] = json!(uuid::Uuid::new_v4().to_string());
        if let Some((body, stop)) = prompt {
            event["agentActivity"]["content"]["body"] = json!(body);
            event["agentActivity"]["signal"] = if stop { json!("stop") } else { Value::Null };
        }
        event
    }

    pub fn comment(
        &mut self,
        id: &str,
        issue: &str,
        parent: Option<&str>,
        author: &str,
        body: &str,
    ) -> Value {
        let date = if parent.is_some() {
            "2026-01-08T16:34:12Z"
        } else {
            DATE
        };
        self.comments.push(json!({
            "id":id,"issueId":issue,"parentId":parent,"body":body,"createdAt":date,
            "archivedAt":null,"botActor":null,"externalUser":null,"onBehalfOf":null,
            "user":{"id":author,"app":author=="bot","active":true}
        }));
        let mut event = template(2);
        event["data"] = self.comments.last().unwrap().clone();
        event["data"]["userId"] = json!(author);
        event["actor"]["id"] = json!(author);
        event
    }
}

fn template(index: usize) -> Value {
    let templates: Vec<Value> =
        serde_json::from_str(include_str!("../../fixtures/linear_webhooks.json")).unwrap();
    templates[index].clone()
}
