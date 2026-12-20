//! Linear GraphQL. Keep writes single-shot so the workflow can reconcile an
//! uncertain response before trying again.
use crate::{
    config::MissingStatus,
    domain::{Blocker, Comment, Fault, Issue, Repo, Result, Tracker},
};
use async_trait::async_trait;
use reqwest::{
    Client,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, time::Duration};

pub struct Linear {
    client: Client,
    endpoint: String,
    label: String,
}

// Keep initial nested pages small for Linear's per-query complexity limit.
const ISSUES: &str = r#"
query Issues($filter:IssueFilter!, $after:String) {
  issues(filter:$filter, first:20, after:$after) {
    pageInfo { hasNextPage endCursor }
    nodes {
      id identifier title description priority createdAt updatedAt
      team { id } project { id } state { id } assignee { id }
      labels(first:10) { nodes { name } pageInfo { hasNextPage endCursor } }
      inverseRelations(first:5) {
        pageInfo { hasNextPage endCursor }
        nodes {
          type issue {
            id state { type }
            labels(first:10) { nodes { name } pageInfo { hasNextPage endCursor } }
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
          id state { type }
          labels(first:10) { nodes { name } pageInfo { hasNextPage endCursor } }
        }
      }
    }
  }
}"#;

const LABELS: &str = r#"
query Labels($id:String!, $after:String) {
  issue(id:$id) {
    labels(first:50, after:$after) {
      nodes { name } pageInfo { hasNextPage endCursor }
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

impl Linear {
    pub fn new(token: String, label: String) -> Result<Self> {
        let mut headers = HeaderMap::new();
        let mut key = HeaderValue::from_str(&token)
            .map_err(|_| Fault::Block("invalid Linear credential".into()))?;
        key.set_sensitive(true);
        headers.insert(AUTHORIZATION, key);
        let client = Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| Fault::Block("Linear HTTP setup failed".into()))?;
        Ok(Self {
            client,
            endpoint: "https://api.linear.app/graphql".into(),
            label,
        })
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
        let teams = self
            .pages(q, variables, "/project/teams", Some(&project["teams"]))
            .await?;
        if !teams.iter().any(|t| t["id"] == team) {
            return Err(Fault::Block("team outside configured project".into()));
        }
        Ok(())
    }

    /// Used only for explicitly confirmed workflow setup in the CLI.
    pub async fn ensure_workflow_status(&self, team: &str, status: &MissingStatus) -> Result<bool> {
        let states = self.states(team).await?;
        let mut matching = states
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(&status.name));
        if let Some((name, id)) = matching.next() {
            if name == &status.name && !id.is_empty() && matching.next().is_none() {
                return Ok(false);
            }
            return Err(Fault::Block(
                "an existing Linear status conflicts with the requested name".into(),
            ));
        }

        let q = r#"mutation CreateWorkflowStatus($input:WorkflowStateCreateInput!) {
          workflowStateCreate(input:$input) {
            success workflowState { id name type team { id } }
          }
        }"#;
        let category = json!(status.category);
        let data = self
            .query(
                q,
                json!({"input": {
                    "teamId": team,
                    "name": status.name,
                    "type": category,
                    "color": "#5E6AD2"
                }}),
            )
            .await?;
        let created = &data["workflowStateCreate"];
        let state = &created["workflowState"];
        if created["success"] != true
            || state["name"] != status.name
            || state["type"] != category
            || state["team"]["id"] != team
            || text(state, "/id")?.is_empty()
        {
            return Err(malformed());
        }
        Ok(true)
    }

    async fn query(&self, query: &str, variables: Value) -> Result<Value> {
        let response = self
            .client
            .post(&self.endpoint)
            .json(&json!({"query":query,"variables":variables}))
            .send()
            .await
            .map_err(|_| Fault::Retry("Linear transport failed".into(), None))?;
        let code = response.status().as_u16();
        let after = response
            .headers()
            .get("retry-after")
            .and_then(|h| h.to_str().ok()?.parse().ok());
        match code {
            429 => return Err(Fault::RateLimited(after)),
            408 | 500.. => return Err(Fault::Retry(format!("Linear HTTP {code}"), after)),
            200 | 400 => {}
            _ => return Err(Fault::Block(format!("Linear HTTP {code}"))),
        }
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
        if code != 200 || !root["data"].is_object() {
            return Err(malformed());
        }
        Ok(root["data"].take())
    }

    // Embedded connections use their first page from the parent query.
    async fn pages(
        &self,
        query: &str,
        mut vars: Value,
        path: &str,
        initial: Option<&Value>,
    ) -> Result<Vec<Value>> {
        let mut seen = HashSet::new();
        let mut nodes = vec![];
        let mut page = initial.cloned();
        loop {
            let connection = match page.take() {
                Some(p) => p,
                None => {
                    let mut data = self.query(query, vars.clone()).await?;
                    data.pointer_mut(path).ok_or_else(malformed)?.take()
                }
            };
            nodes.extend(
                connection["nodes"]
                    .as_array()
                    .ok_or_else(malformed)?
                    .iter()
                    .cloned(),
            );
            let info = &connection["pageInfo"];
            if !info["hasNextPage"].as_bool().ok_or_else(malformed)? {
                return Ok(nodes);
            }
            let cursor = text(info, "/endCursor")?;
            if cursor.is_empty() || !seen.insert(cursor.clone()) {
                return Err(malformed());
            }
            vars["after"] = cursor.into();
        }
    }

    async fn labels(&self, node: &Value) -> Result<Vec<String>> {
        self.pages(
            LABELS,
            json!({"id":node["id"]}),
            "/issue/labels",
            Some(&node["labels"]),
        )
        .await?
        .iter()
        .map(|n| text(n, "/name"))
        .collect()
    }

    async fn normalize(&self, node: Value) -> Result<Issue> {
        let id = text(&node, "/id")?;
        let mut blockers = vec![];
        for relation in self
            .pages(
                RELATIONS,
                json!({"id":id}),
                "/issue/inverseRelations",
                Some(&node["inverseRelations"]),
            )
            .await?
        {
            if text(&relation, "/type")? == "blocks" {
                let input = &relation["issue"];
                blockers.push(Blocker {
                    id: text(input, "/id")?,
                    completed: text(input, "/state/type")? == "completed",
                    looma_managed: self.labels(input).await?.contains(&self.label),
                });
            }
        }
        let priority = node["priority"]
            .as_f64()
            .filter(|v| v.fract() == 0. && (0.0..=4.0).contains(v))
            .ok_or_else(malformed)? as u32;
        Ok(Issue {
            id,
            identifier: text(&node, "/identifier")?,
            title: text(&node, "/title")?,
            description: serde_json::from_value::<Option<String>>(
                node.get("description").ok_or_else(malformed)?.clone(),
            )
            .map_err(|_| malformed())?
            .unwrap_or_default(),
            state: text(&node, "/state/id")?,
            priority,
            project: optional_id(&node, "project")?.unwrap_or_default(),
            team: text(&node, "/team/id")?,
            labels: self.labels(&node).await?,
            assignee: optional_id(&node, "assignee")?,
            blockers,
            updated: text(&node, "/updatedAt")?,
            created: text(&node, "/createdAt")?,
        })
    }
}

#[async_trait]
impl Tracker for Linear {
    async fn states(&self, team: &str) -> Result<Vec<(String, String)>> {
        let q = r#"query States($team:String!, $after:String) {
          team(id:$team) {
            states(first:100, after:$after) {
              nodes { id name } pageInfo { hasNextPage endCursor }
            }
          }
        }"#;
        self.pages(q, json!({"team":team}), "/team/states", None)
            .await?
            .iter()
            .map(|n| Ok((text(n, "/name")?, text(n, "/id")?)))
            .collect()
    }

    async fn issues(&self, repo: &Repo) -> Result<Vec<Issue>> {
        let filter = json!({"team":{"id":{"eq":repo.linear_team_id}},"project":{"id":{"eq":repo.linear_project_id}},"labels":{"some":{"name":{"eq":self.label}}}});
        let mut items = vec![];
        for node in self
            .pages(
                ISSUES,
                json!({"filter":filter,"after":null}),
                "/issues",
                None,
            )
            .await?
        {
            let issue = self.normalize(node).await?;
            if issue.team == repo.linear_team_id
                && issue.project == repo.linear_project_id
                && issue.labels.contains(&self.label)
            {
                items.push(issue);
            }
        }
        Ok(items)
    }

    async fn issue(&self, id: &str) -> Result<Option<Issue>> {
        // Querying the connection returns an empty set for lost visibility or archival.
        let mut list = self
            .pages(ISSUES, json!({"filter":{"id":{"eq":id}}}), "/issues", None)
            .await?;
        let Some(node) = list.pop() else {
            return Ok(None);
        };
        if !list.is_empty() || node["id"] != id {
            return Err(malformed());
        }
        self.normalize(node).await.map(Some)
    }

    async fn comments(&self, id: &str) -> Result<Vec<Comment>> {
        let viewer = text(
            &self
                .query("query Viewer { viewer { id } }", json!({}))
                .await?,
            "/viewer/id",
        )?;
        let q = r#"query Comments($id:String!, $after:String) {
          issue(id:$id) {
            comments(first:100, after:$after) {
              nodes { id body user { id } } pageInfo { hasNextPage endCursor }
            }
          }
        }"#;
        let mut history = self
            .pages(q, json!({"id":id}), "/issue/comments", None)
            .await?;
        history.reverse(); // Linear defaults to newest first.
        history
            .iter()
            .map(|n| {
                Ok(Comment {
                    id: text(n, "/id")?,
                    body: text(n, "/body")?,
                    ours: optional_id(n, "user")?.as_ref() == Some(&viewer),
                })
            })
            .collect()
    }

    async fn comment(&self, id: &str, marker: &str, body: &str) -> Result<String> {
        if marker.is_empty() || body.lines().next() != Some(marker) {
            return Err(Fault::Block("invalid publication marker".into()));
        }
        let existing = self.comments(id).await?;
        let mut matching = existing
            .iter()
            .filter(|c| c.ours && c.body.lines().next() == Some(marker));
        if let Some(found) = matching.next() {
            if matching.next().is_some() {
                return Err(Fault::Block("ambiguous Linear publication".into()));
            }
            return Ok(found.id.clone());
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
        // Linear has no compare-and-swap. Reconcile ambiguous writes by
        // checking the current state on both sides of every mutation.
        let issue = self.issue(id).await?.ok_or(Fault::Changed)?;
        if !issue.labels.contains(&self.label) {
            return Err(Fault::Changed);
        }
        if issue.state == target {
            return Ok(());
        }
        if issue.state != expected {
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
        if update["issue"]["state"]["id"] != target
            || self.issue(id).await?.ok_or(Fault::Changed)?.state != target
        {
            return Err(Fault::Changed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
