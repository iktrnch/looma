//! Linear GraphQL. Keep writes single-shot so the workflow can reconcile an
//! uncertain response before trying again.
use crate::{
    config::Repo,
    engine::types::{Fault, Result},
};
use async_trait::async_trait;
use reqwest::{
    Client, Response,
    header::{AUTHORIZATION, HeaderValue},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::Mutex;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    nodes: Vec<T>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearIssue {
    id: String,
    identifier: String,
    title: String,
    description: Option<String>,
    priority: f64,
    state: Node,
    project: Option<Node>,
    team: Node,
    delegate: Option<Node>,
    assignee: Option<Node>,
    inverse_relations: Value,
    created_at: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct Issue {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub description: String,
    pub state: String,
    pub priority: u32,
    pub project: String,
    pub team: String,
    #[serde(default)]
    pub delegate: Option<String>,
    pub assignee: Option<String>,
    pub blockers: Vec<Blocker>,
    pub created: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Blocker {
    pub id: String,
    pub completed: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Comment {
    pub id: String,
    pub body: String,
    pub ours: bool,
}
#[async_trait]
pub trait Tracker: Send + Sync {
    fn actor_id(&self) -> &str;
    async fn reply(&self, issue: &str, parent: &str, author: &str) -> Result<Option<Comment>>;
    async fn comments(&self, issue: &str) -> Result<Vec<Comment>>;
    async fn states(&self, team: &str) -> Result<Vec<(String, String)>>; // (name,id)
    async fn issues(&self, repo: &Repo, todo: &str) -> Result<Vec<Issue>>;
    async fn issue(&self, id: &str) -> Result<Option<Issue>>;
    async fn comment(&self, id: &str, marker: &str, body: &str) -> Result<String>; // dedupe own, marker included in body
    async fn transition(&self, id: &str, expected: &str, target: &str) -> Result<()>;
}

pub struct Linear {
    client: Client,
    endpoint: String,
    oauth: OAuth,
    credential: Mutex<Credential>,
    actor: String,
}

struct OAuth {
    endpoint: String,
    client_id: String,
    client_secret: String,
}

struct Credential {
    authorization: HeaderValue,
    renew_at: Instant,
}

const APP_SCOPES: &[&str] = &[
    "read",
    "issues:create",
    "comments:create",
    "app:assignable",
    "app:mentionable",
];
const VIEWER: &str = "query Viewer { viewer { id app active } }";

impl OAuth {
    async fn authenticate(&self, client: &Client) -> Result<Credential> {
        #[derive(Deserialize)]
        struct Grant {
            access_token: String,
            token_type: String,
            expires_in: u64,
            scope: String,
        }

        let requested_at = Instant::now();
        let response = client
            .post(&self.endpoint)
            .basic_auth(&self.client_id, Some(&self.client_secret))
            .form(&[
                ("grant_type", "client_credentials"),
                ("scope", &APP_SCOPES.join(",")),
            ])
            .send()
            .await
            .map_err(|_| Fault::Retry("Linear OAuth transport failed".into(), None))?;
        accepted(&response, false)?;
        let grant: Grant = response.json().await.map_err(|_| malformed())?;
        let granted = grant
            .scope
            .split(|c: char| c == ',' || c.is_ascii_whitespace());
        let granted: HashSet<_> = granted.collect();
        if !grant.token_type.eq_ignore_ascii_case("Bearer")
            || grant.access_token.is_empty()
            || grant.access_token.chars().any(char::is_whitespace)
            || !APP_SCOPES.iter().all(|scope| granted.contains(scope))
        {
            return Err(Fault::Block(
                "Linear OAuth did not return the required application scopes and bearer token"
                    .into(),
            ));
        }
        let renew_at = requested_at
            .checked_add(Duration::from_secs(
                grant.expires_in - (grant.expires_in / 10).min(300),
            ))
            .filter(|time| *time > Instant::now())
            .ok_or_else(malformed)?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", grant.access_token))
            .map_err(|_| malformed())?;
        authorization.set_sensitive(true);
        Ok(Credential {
            authorization,
            renew_at,
        })
    }
}

// Keep initial nested pages small for Linear's per-query complexity limit.
const ISSUES: &str = r#"
query Issues($filter:IssueFilter!, $after:String) {
  issues(filter:$filter, first:20, after:$after) {
    pageInfo { hasNextPage endCursor }
    nodes {
      id identifier title description priority createdAt
      team { id } project { id } state { id } assignee { id } delegate { id }
      inverseRelations(first:5) {
        pageInfo { hasNextPage endCursor }
        nodes {
          type issue {
            id state { type } delegate { id }
          }
        }
      }
    }
  }
}"#;

const RELATIONS: &str = r#"
query Incoming($id:String!, $after:String) {
  issue(id:$id) {
    inverseRelations(first:50, after:$after) {
      pageInfo { hasNextPage endCursor }
      nodes {
        type issue {
          id state { type } delegate { id }
        }
      }
    }
  }
}"#;

fn malformed() -> Fault {
    Fault::Retry("invalid Linear response".into(), None)
}

fn text(node: &Value, path: &str) -> Result<String> {
    node.pointer(path)
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(malformed)
}

fn optional_id(node: &Value, key: &str) -> Result<Option<String>> {
    match node.get(key).ok_or_else(malformed)? {
        Value::Null => Ok(None),
        item => text(item, "/id").map(Some),
    }
}

fn accepted(response: &Response, graphql: bool) -> Result<Option<u64>> {
    let code = response.status().as_u16();
    let after = response
        .headers()
        .get("retry-after")
        .and_then(|h| h.to_str().ok()?.parse().ok());
    match code {
        200 => Ok(after),
        400 if graphql => Ok(after),
        429 => Err(Fault::RateLimited(after)),
        408 | 500.. => Err(Fault::Retry(format!("Linear HTTP {code}"), after)),
        _ => Err(Fault::Block(format!("Linear HTTP {code}"))),
    }
}

fn comment_time(node: &Value) -> Result<OffsetDateTime> {
    OffsetDateTime::parse(&text(node, "/createdAt")?, &Rfc3339).map_err(|_| malformed())
}

impl Linear {
    pub async fn new(client_id: String, client_secret: String) -> Result<Self> {
        Self::new_at(
            "https://api.linear.app/graphql".into(),
            OAuth {
                endpoint: "https://api.linear.app/oauth/token".into(),
                client_id,
                client_secret,
            },
        )
        .await
    }

    fn http_client() -> Result<Client> {
        Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| Fault::Block("Linear HTTP setup failed".into()))
    }

    async fn new_at(endpoint: String, oauth: OAuth) -> Result<Self> {
        let client = Self::http_client()?;
        let credential = oauth.authenticate(&client).await?;
        let actor = Self::viewer(&client, &endpoint, &credential).await?;
        Ok(Self {
            client,
            endpoint,
            oauth,
            credential: Mutex::new(credential),
            actor,
        })
    }

    async fn viewer(client: &Client, endpoint: &str, credential: &Credential) -> Result<String> {
        let user = Self::graphql(
            Self::send(
                client,
                endpoint,
                &credential.authorization,
                VIEWER,
                &json!({}),
            )
            .await?,
        )
        .await?;
        let viewer = &user["viewer"];
        let id = text(viewer, "/id")?;
        if viewer["app"] != true || viewer["active"] != true || id.is_empty() {
            return Err(Fault::Block(
                "Linear viewer must be an active application account".into(),
            ));
        }
        Ok(id)
    }

    async fn authorization(&self, rejected: Option<&HeaderValue>) -> Result<HeaderValue> {
        let mut credential = self.credential.lock().await;
        if credential.renew_at <= Instant::now() || rejected == Some(&credential.authorization) {
            let renewed = self.oauth.authenticate(&self.client).await?;
            if Self::viewer(&self.client, &self.endpoint, &renewed).await? != self.actor {
                return Err(Fault::Block(
                    "Linear OAuth renewal changed the application identity".into(),
                ));
            }
            *credential = renewed;
        }
        Ok(credential.authorization.clone())
    }

    pub async fn project(&self, id: &str, team: &str) -> Result<()> {
        let q = r#"query ProjectScope($id:String!,$after:String){
            project(id:$id){id archivedAt teams(first:100,after:$after){nodes{id} pageInfo{hasNextPage endCursor}}}
        }"#;
        let variables = json!({"id":id,"after":null});
        let data = self.query(q, variables.clone()).await?;
        let project = &data["project"];
        if project["id"] != id || project.get("archivedAt") != Some(&Value::Null) {
            return Err(Fault::Block("expected active Linear project ID".into()));
        }
        let teams: Vec<Node> = self
            .pages(
                q,
                variables,
                "/project/teams",
                Some(project["teams"].clone()),
            )
            .await?;
        if !teams.iter().any(|t| t.id == team) {
            return Err(Fault::Block("team outside configured project".into()));
        }
        Ok(())
    }

    async fn query(&self, query: &str, variables: Value) -> Result<Value> {
        let authorization = self.authorization(None).await?;
        let send = |auth| Self::send(&self.client, &self.endpoint, auth, query, &variables);
        let response = send(&authorization).await?;
        let response = if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            send(&self.authorization(Some(&authorization)).await?).await?
        } else {
            response
        };
        Self::graphql(response).await
    }

    async fn send(
        client: &Client,
        endpoint: &str,
        authorization: &HeaderValue,
        query: &str,
        variables: &Value,
    ) -> Result<Response> {
        client
            .post(endpoint)
            .header(AUTHORIZATION, authorization)
            .json(&json!({"query":query,"variables":variables}))
            .send()
            .await
            .map_err(|_| Fault::Retry("Linear transport failed".into(), None))
    }

    async fn graphql(response: Response) -> Result<Value> {
        let after = accepted(&response, true)?;
        let success = response.status().is_success();
        let mut root: Value = response.json().await.map_err(|_| malformed())?;
        // Never consume partial data on GraphQL errors. Error messages may echo sensitive input.
        if let Some(errors) = root.get("errors") {
            for error in errors.as_array().ok_or_else(malformed)? {
                match error["extensions"]["code"].as_str() {
                    Some("RATELIMITED") => return Err(Fault::RateLimited(after)),
                    Some(
                        "AUTHENTICATION_ERROR"
                        | "FORBIDDEN"
                        | "GRAPHQL_VALIDATION_FAILED"
                        | "BAD_USER_INPUT",
                    ) => {
                        return Err(Fault::Block(
                            "Linear rejected request or credentials".into(),
                        ));
                    }
                    _ => {}
                }
            }
            if errors != &json!([]) {
                return Err(Fault::Retry("Linear GraphQL error".into(), after));
            }
        }
        if !success || !root["data"].is_object() {
            return Err(malformed());
        }
        Ok(root["data"].take())
    }

    async fn pages<T: DeserializeOwned>(
        &self,
        query: &str,
        mut vars: Value,
        path: &str,
        mut initial: Option<Value>,
    ) -> Result<Vec<T>> {
        let mut seen = HashSet::new();
        let mut nodes = Vec::new();
        loop {
            let value = match initial.take() {
                Some(value) => value,
                None => self
                    .query(query, vars.clone())
                    .await?
                    .pointer_mut(path)
                    .ok_or_else(malformed)?
                    .take(),
            };
            let page: Page<T> = serde_json::from_value(value).map_err(|_| malformed())?;
            nodes.extend(page.nodes);
            if !page.page_info.has_next_page {
                return Ok(nodes);
            }
            let cursor = page
                .page_info
                .end_cursor
                .filter(|cursor| !cursor.is_empty() && seen.insert(cursor.clone()))
                .ok_or_else(malformed)?;
            vars["after"] = cursor.into();
        }
    }

    async fn normalize(&self, node: LinearIssue) -> Result<Issue> {
        let relations: Vec<Value> = self
            .pages(
                RELATIONS,
                json!({"id":node.id}),
                "/issue/inverseRelations",
                Some(node.inverse_relations),
            )
            .await?;
        let blockers = relations
            .iter()
            .filter(|r| r["type"] == "blocks")
            .map(|r| {
                Ok(Blocker {
                    id: text(r, "/issue/id")?,
                    completed: text(r, "/issue/state/type")? == "completed",
                })
            })
            .collect::<Result<_>>()?;
        if node.id.is_empty()
            || !(0.0..=4.0).contains(&node.priority)
            || node.priority.fract() != 0.0
        {
            return Err(malformed());
        }
        Ok(Issue {
            id: node.id,
            identifier: node.identifier,
            title: node.title,
            description: node.description.unwrap_or_default(),
            state: node.state.id,
            priority: node.priority as u32,
            project: node.project.map_or_else(String::new, |p| p.id),
            team: node.team.id,
            delegate: node.delegate.map(|user| user.id),
            assignee: node.assignee.map(|user| user.id),
            blockers,
            created: node.created_at,
        })
    }
}

#[async_trait]
impl Tracker for Linear {
    fn actor_id(&self) -> &str {
        &self.actor
    }

    async fn states(&self, team: &str) -> Result<Vec<(String, String)>> {
        let q = r#"query States($team:String!, $after:String) {
          team(id:$team) {
            states(first:100, after:$after) {
              nodes { id name } pageInfo { hasNextPage endCursor }
            }
          }
        }"#;
        self.pages::<Value>(q, json!({"team":team}), "/team/states", None)
            .await?
            .iter()
            .map(|n| Ok((text(n, "/name")?, text(n, "/id")?)))
            .collect()
    }

    async fn issues(&self, repo: &Repo, todo: &str) -> Result<Vec<Issue>> {
        let mut filter = json!({
            "team": {"id": {"eq": repo.linear_team_id}},
            "state": {"id": {"eq": todo}},
            "delegate": {"id": {"eq": self.actor}}
        });
        if !repo.linear_project_id.is_empty() {
            filter["project"] = json!({"id":{"eq":repo.linear_project_id}});
        }
        let nodes = self
            .pages(
                ISSUES,
                json!({"filter":filter,"after":null}),
                "/issues",
                None,
            )
            .await?;
        let mut items = Vec::new();
        for node in nodes {
            items.push(self.normalize(node).await?);
        }
        Ok(items)
    }

    async fn issue(&self, id: &str) -> Result<Option<Issue>> {
        // Querying the connection returns an empty set for lost visibility or archival.
        let mut list: Vec<LinearIssue> = self
            .pages(ISSUES, json!({"filter":{"id":{"eq":id}}}), "/issues", None)
            .await?;
        let Some(node) = list.pop() else {
            return Ok(None);
        };
        if !list.is_empty() || node.id != id {
            return Err(malformed());
        }
        self.normalize(node).await.map(Some)
    }

    async fn reply(&self, issue: &str, parent: &str, authorized: &str) -> Result<Option<Comment>> {
        if authorized.is_empty() || authorized == self.actor {
            return Ok(None);
        }
        let q = r#"query Replies($id:String!, $after:String) {
          comment(id:$id) {
            id issueId parentId createdAt archivedAt user { id }
            children(first:100, after:$after) {
              nodes {
                id issueId parentId body createdAt user { id app active }
                botActor { id } externalUser { id } onBehalfOf { id }
              }
              pageInfo { hasNextPage endCursor }
            }
          }
        }"#;
        let variables = json!({"id":parent,"after":null});
        let data = self.query(q, variables.clone()).await?;
        let root = &data["comment"];
        if root["id"] != parent
            || root["issueId"] != issue
            || root.get("parentId") != Some(&Value::Null)
            || root.get("archivedAt") != Some(&Value::Null)
            || optional_id(root, "user")?.as_deref() != Some(&self.actor)
        {
            return Err(Fault::Block(
                "Linear clarification thread is unavailable or does not belong to this issue"
                    .into(),
            ));
        }
        let created = comment_time(root)?;
        let replies: Vec<Value> = self
            .pages(
                q,
                variables,
                "/comment/children",
                Some(root["children"].clone()),
            )
            .await?;
        let mut best = None::<(OffsetDateTime, Comment)>;
        for node in replies {
            if node["parentId"] != parent
                || node["issueId"] != issue
                || node["user"]["id"] != authorized
                || node["user"]["app"] != false
                || node["user"]["active"] != true
                || ["botActor", "externalUser", "onBehalfOf"]
                    .iter()
                    .any(|key| node.get(key) != Some(&Value::Null))
            {
                continue;
            }
            let at = comment_time(&node)?;
            let id = text(&node, "/id")?;
            let body = text(&node, "/body")?;
            if at > created
                && id != parent
                && !body.trim().is_empty()
                && best
                    .as_ref()
                    .is_none_or(|(start, reply)| (at, &id) < (*start, &reply.id))
            {
                best = Some((
                    at,
                    Comment {
                        id,
                        body,
                        ours: false,
                    },
                ));
            }
        }
        Ok(best.map(|(_, reply)| reply))
    }

    async fn comments(&self, id: &str) -> Result<Vec<Comment>> {
        let query = r#"query Comments($id:String!, $after:String) {
          issue(id:$id) {
            comments(first:100, after:$after) {
              nodes { id body user { id } } pageInfo { hasNextPage endCursor }
            }
          }
        }"#;
        self.pages::<Value>(query, json!({"id":id}), "/issue/comments", None)
            .await?
            .iter()
            .map(|node| {
                Ok(Comment {
                    id: text(node, "/id")?,
                    body: text(node, "/body")?,
                    ours: node["user"]["id"] == self.actor,
                })
            })
            .collect()
    }

    async fn comment(&self, id: &str, marker: &str, body: &str) -> Result<String> {
        let existing = self.comments(id).await?;
        if let Some(comment) = existing
            .iter()
            .find(|comment| comment.ours && comment.body.lines().next() == Some(marker))
        {
            return Ok(comment.id.clone());
        }
        // The API accepts a caller-provided UUIDv4. Reuse its bits on replay
        // even if the previous write has not appeared in the comment list yet.
        let hash = Sha256::digest(format!("{id}\0{marker}"));
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash[..16]);
        let uuid = uuid::Builder::from_random_bytes(bytes)
            .into_uuid()
            .to_string();
        let q = r#"mutation Publish($input:CommentCreateInput!) {
            commentCreate(input:$input) { success comment { id } }
        }"#;
        let result = self
            .query(
                q,
                json!({"input":{"id":uuid,"issueId":id,"body":body,"doNotSubscribeToIssue":true}}),
            )
            .await?;
        if result["commentCreate"]["success"] != true
            || result["commentCreate"]["comment"]["id"] != uuid
        {
            return Err(malformed());
        }
        Ok(uuid)
    }

    async fn transition(&self, id: &str, expected: &str, target: &str) -> Result<()> {
        // Linear has no compare-and-swap. Verify the live state before updating it.
        let scope = "query Current($filter:IssueFilter!) { issues(filter:$filter,first:1) { nodes { id delegate { id } state { id } } } }";
        let data = self
            .query(scope, json!({"filter":{"id":{"eq":id}}}))
            .await?;
        let current = &data["issues"]["nodes"][0];
        if current["id"] != id || current["delegate"]["id"] != self.actor {
            return Err(Fault::Changed);
        }
        if current["state"]["id"] == target {
            return Ok(());
        }
        if current["state"]["id"] != expected {
            return Err(Fault::Changed);
        }
        let q = r#"mutation Transition($id:String!, $target:String!) {
          issueUpdate(id:$id,input:{stateId:$target}) { success issue { id state { id } } }
        }"#;
        let result = self.query(q, json!({"id":id,"target":target})).await?;
        let update = &result["issueUpdate"];
        if update["success"] != true || update["issue"]["id"] != id {
            return Err(malformed());
        }
        if update["issue"]["state"]["id"] != target {
            return Err(Fault::Changed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
