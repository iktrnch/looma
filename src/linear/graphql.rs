use super::{LinearClient, LinearError, Result, accepted, malformed, types::*};
use reqwest::{
    Client, Response,
    header::{AUTHORIZATION, HeaderValue},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::HashSet, future::Future};

macro_rules! comment_fields {
    () => {
        "id issueId parentId body createdAt archivedAt
         user { id app active } botActor { id } externalUser { id } onBehalfOf { id }"
    };
}
macro_rules! relation_page {
    () => {
        "nodes { type issue { id state { id name type } } } pageInfo { hasNextPage endCursor }"
    };
}
const ISSUES: &str = concat!(
    "query Issues($filter:IssueFilter!, $after:String) {
      result: issues(filter:$filter, first:20, after:$after) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id identifier title description priority createdAt
          team { id } project { id } state { id name type } assignee { id } delegate { id }
          page: inverseRelations(first:5) {",
    relation_page!(),
    "}
        }
      }
    }"
);

impl LinearClient {
    async fn execute<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: impl Serialize,
    ) -> Result<T> {
        let request = GraphqlRequest {
            query,
            variables: Some(variables),
        };
        let authorization = self.authorization(None).await?;
        let send = |auth| send(&self.client, &self.endpoint, auth, &request);
        let response = send(&authorization).await?;
        let response = if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            send(&self.authorization(Some(&authorization)).await?).await?
        } else {
            response
        };
        Ok(decode::<QueryField<T>>(response).await?.result)
    }

    async fn mutate<T: DeserializeOwned>(
        &self,
        query: &str,
        variables: impl Serialize,
    ) -> Result<T> {
        let result: MutationResult<T> = self.execute(query, variables).await?;
        result.node.filter(|_| result.success).ok_or_else(malformed)
    }

    async fn page<T: DeserializeOwned>(
        &self,
        query: &str,
        id: &str,
        after: Option<String>,
    ) -> Result<Page<T>> {
        Ok(self
            .execute::<Connection<T>>(query, PageVariables { id, after })
            .await?
            .page)
    }

    pub async fn project(&self, id: &str) -> Result<Project> {
        const QUERY: &str = "query ProjectScope($id:String!, $after:String) {
          result: project(id:$id) {
            id archivedAt page: teams(first:100,after:$after) { nodes { id } pageInfo { hasNextPage endCursor } }
          }
        }";
        let fetch =
            |after| self.execute::<NodePage<Project, EntityId>>(QUERY, PageVariables { id, after });
        let first = fetch(None).await?;
        let mut project = first.node;
        project.teams = pages(Some(first.page), async |after| Ok(fetch(after).await?.page)).await?;
        Ok(project)
    }

    pub async fn workflow_states(&self, team_id: &str) -> Result<Vec<WorkflowState>> {
        const QUERY: &str = "query States($id:String!, $after:String) {
          result: team(id:$id) {
            page: states(first:100,after:$after) { nodes { id name type } pageInfo { hasNextPage endCursor } }
          }
        }";
        pages(None, |after| self.page(QUERY, team_id, after)).await
    }

    /// Lists issues delegated to the authenticated app. Filters may further narrow the result.
    pub async fn delegated_issues(
        &self,
        team_id: Option<&str>,
        project_id: Option<&str>,
        state_id: Option<&str>,
    ) -> Result<Vec<Issue>> {
        let filter = IssueFilter {
            team: team_id.map(IdFilter::new),
            project: project_id.map(IdFilter::new),
            state: state_id.map(IdFilter::new),
            delegate: Some(IdFilter::new(&self.identity.user_id)),
            ..Default::default()
        };
        let nodes = self.issue_pages(filter).await?;
        let mut issues = Vec::new();
        for node in nodes {
            issues.push(self.issue_with_relations(node).await?);
        }
        Ok(issues)
    }

    pub async fn issue(&self, id: &str) -> Result<Option<Issue>> {
        // The connection returns no results when the issue is archived or loses visibility.
        let mut nodes = self.issue_pages(IssueFilter::by_id(id)).await?;
        let Some(node) = nodes.pop() else {
            return Ok(None);
        };
        if !nodes.is_empty() || node.node.id != id {
            return Err(malformed());
        }
        self.issue_with_relations(node).await.map(Some)
    }

    async fn issue_pages(
        &self,
        filter: IssueFilter<'_>,
    ) -> Result<Vec<NodePage<Issue, IssueRelation>>> {
        pages(None, |after| {
            self.execute(ISSUES, IssuePageVariables { filter, after })
        })
        .await
    }

    async fn issue_with_relations(&self, node: NodePage<Issue, IssueRelation>) -> Result<Issue> {
        const QUERY: &str = concat!(
            "query Incoming($id:String!, $after:String) {
              result: issue(id:$id) { page: inverseRelations(first:50,after:$after) {",
            relation_page!(),
            "} } }"
        );
        let mut issue = node.node;
        issue.incoming_relations =
            pages(Some(node.page), |after| self.page(QUERY, &issue.id, after)).await?;
        Ok(issue)
    }

    pub async fn issue_status(&self, id: &str) -> Result<Option<IssueStatus>> {
        const QUERY: &str = "query Current($filter:IssueFilter!) {
          result: issues(filter:$filter,first:1) { nodes { id delegate { id } state { id } } }
        }";
        let vars = IssueFilterVariables {
            filter: IssueFilter::by_id(id),
        };
        Ok(self
            .execute::<Nodes<_>>(QUERY, vars)
            .await?
            .nodes
            .into_iter()
            .next())
    }

    pub async fn update_issue_status(&self, id: &str, state_id: &str) -> Result<IssueStatus> {
        const QUERY: &str = "mutation Transition($id:String!, $target:String!) {
          result: issueUpdate(id:$id,input:{stateId:$target}) { success node: issue { id delegate { id } state { id } } }
        }";
        self.mutate(
            QUERY,
            IssueStatusVariables {
                id,
                target: state_id,
            },
        )
        .await
    }

    /// Returns the issue's comments and replies. Use parent_id to group threads.
    pub async fn comments(&self, issue_id: &str) -> Result<Vec<Comment>> {
        const QUERY: &str = concat!(
            "query Comments($id:String!, $after:String) {
              result: issue(id:$id) { page: comments(first:100,after:$after) { nodes {",
            comment_fields!(),
            "} pageInfo { hasNextPage endCursor } } } }"
        );
        pages(None, |after| self.page(QUERY, issue_id, after)).await
    }

    pub async fn comment_thread(&self, id: &str) -> Result<CommentThread> {
        const QUERY: &str = concat!(
            "query Replies($id:String!, $after:String) {
              result: comment(id:$id) {",
            comment_fields!(),
            " page: children(first:100,after:$after) { nodes {",
            comment_fields!(),
            "} pageInfo { hasNextPage endCursor } } } }"
        );
        let fetch =
            |after| self.execute::<NodePage<Comment, Comment>>(QUERY, PageVariables { id, after });
        let first = fetch(None).await?;
        let replies = pages(Some(first.page), async |after| Ok(fetch(after).await?.page)).await?;
        Ok(CommentThread {
            root: first.node,
            replies,
        })
    }

    /// Set parent_id to publish a reply in an existing thread.
    pub async fn create_comment(&self, input: CommentCreate<'_>) -> Result<EntityId> {
        const QUERY: &str = "mutation Publish($input:CommentCreateInput!) {
          result: commentCreate(input:$input) { success node: comment { id } }
        }";
        self.mutate(QUERY, MutationVariables { input }).await
    }

    pub async fn create_agent_activity(&self, input: ActivityCreate<'_>) -> Result<EntityId> {
        const QUERY: &str = "mutation CreateActivity($input:AgentActivityCreateInput!) {
          result: agentActivityCreate(input:$input) { success node: agentActivity { id } }
        }";
        self.mutate(QUERY, MutationVariables { input }).await
    }
}

pub(super) async fn send(
    client: &Client,
    endpoint: &str,
    authorization: &HeaderValue,
    request: &GraphqlRequest<'_, impl Serialize>,
) -> Result<Response> {
    client
        .post(endpoint)
        .header(AUTHORIZATION, authorization)
        .json(request)
        .send()
        .await
        .map_err(|_| LinearError::Retry("Linear transport failed".into(), None))
}

pub(super) async fn decode<T: DeserializeOwned>(response: Response) -> Result<T> {
    let after = accepted(&response, true)?;
    let success = response.status().is_success();
    let bytes = response.bytes().await.map_err(|_| malformed())?;
    let root: GraphqlResponse<'_> = serde_json::from_slice(&bytes).map_err(|_| malformed())?;
    // Reject even partial data on GraphQL errors. Error messages can echo sensitive input.
    for error in &root.errors {
        match error.extensions.as_ref().and_then(|e| e.code.as_deref()) {
            Some("RATELIMITED") => return Err(LinearError::RateLimited(after)),
            Some(
                "AUTHENTICATION_ERROR"
                | "FORBIDDEN"
                | "GRAPHQL_VALIDATION_FAILED"
                | "BAD_USER_INPUT",
            ) => {
                return Err(LinearError::Block(
                    "Linear rejected request or credentials".into(),
                ));
            }
            _ => {}
        }
    }
    if !root.errors.is_empty() {
        return Err(LinearError::Retry("Linear GraphQL error".into(), after));
    }
    if !success {
        return Err(malformed());
    }
    serde_json::from_str(root.data.ok_or_else(malformed)?.get()).map_err(|_| malformed())
}

async fn pages<T, Fetch>(
    mut initial: Option<Page<T>>,
    mut fetch: impl FnMut(Option<String>) -> Fetch,
) -> Result<Vec<T>>
where
    Fetch: Future<Output = Result<Page<T>>>,
{
    let mut seen = HashSet::new();
    let mut nodes = Vec::new();
    let mut cursor = None;
    loop {
        let page = match initial.take() {
            Some(page) => page,
            None => fetch(cursor.take()).await?,
        };
        nodes.extend(page.nodes);
        if !page.page_info.has_next_page {
            return Ok(nodes);
        }
        cursor = Some(
            page.page_info
                .end_cursor
                .filter(|cursor| !cursor.is_empty() && seen.insert(cursor.clone()))
                .ok_or_else(malformed)?,
        );
    }
}
