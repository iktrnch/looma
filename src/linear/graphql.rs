use super::{LinearClient, LinearError, Result, accepted, malformed, types::*};
use reqwest::{
    Client, Response,
    header::{AUTHORIZATION, HeaderValue},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};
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
    "query Issues($id:ID!) {
      result: issues(filter:{id:{eq:$id}}, first:2) {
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

    pub async fn teams(&self) -> Result<Vec<NamedResource>> {
        const QUERY:&str = "query SetupTeams($after:String) {
          result: teams(first:100,after:$after) { nodes { id name } pageInfo { hasNextPage endCursor } }
        }";
        pages(None, |after| {
            self.execute(QUERY, serde_json::json!({"after":after}))
        })
        .await
    }

    pub async fn projects(&self, team_id: &str) -> Result<Vec<NamedResource>> {
        const QUERY:&str = "query SetupProjects($id:String!, $after:String) {
          result: team(id:$id) {
            page: projects(first:100,after:$after) { nodes { id name } pageInfo { hasNextPage endCursor } }
          }
        }";
        pages(None, |after| self.page(QUERY, team_id, after)).await
    }

    pub async fn workflow_states(&self, team_id: &str) -> Result<Vec<WorkflowState>> {
        const QUERY: &str = "query States($id:String!, $after:String) {
          result: team(id:$id) {
            page: states(first:100,after:$after) { nodes { id name type } pageInfo { hasNextPage endCursor } }
          }
        }";
        pages(None, |after| self.page(QUERY, team_id, after)).await
    }

    pub async fn issue(&self, id: &str) -> Result<Option<Issue>> {
        // The connection returns no results when the issue is archived or loses visibility.
        let nodes = self
            .execute::<Nodes<NodePage<Issue, IssueRelation>>>(ISSUES, IssueById { id })
            .await?
            .nodes;
        let mut nodes = nodes.into_iter();
        let Some(node) = nodes.next() else {
            return Ok(None);
        };
        if node.node.id != id || nodes.next().is_some() {
            return Err(malformed());
        }
        const QUERY: &str = concat!(
            "query Incoming($id:String!, $after:String) {
              result: issue(id:$id) { page: inverseRelations(first:50,after:$after) {",
            relation_page!(),
            "} } }"
        );
        let mut issue = node.node;
        issue.incoming_relations =
            pages(Some(node.page), |after| self.page(QUERY, id, after)).await?;
        Ok(Some(issue))
    }

    pub async fn issue_status(&self, id: &str) -> Result<Option<IssueStatus>> {
        const QUERY: &str = "query Current($id:ID!) {
          result: issues(filter:{id:{eq:$id}},first:1) { nodes { id delegate { id } state { id } } }
        }";
        Ok(self
            .execute::<Nodes<_>>(QUERY, IssueById { id })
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
        let fetch = |after| async move {
            let result: Box<RawValue> = self.execute(QUERY, PageVariables { id, after }).await?;
            serde_json::from_str::<Option<NodePage<Comment, Comment>>>(result.get())
                .map_err(|_| malformed())?
                .ok_or_else(|| {
                    LinearError::Block("Linear clarification thread is unavailable".into())
                })
        };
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
    pub async fn acknowledge_comment(&self, comment: &str) -> Result<()> {
        const QUERY: &str = "mutation React($input:ReactionCreateInput!) {
          result: reactionCreate(input:$input) { success node: reaction { id } }
        }";
        let request = self.mutate::<EntityId>(
            QUERY,
            serde_json::json!({"input":{"commentId":comment,"emoji":"👍"}}),
        );
        tokio::time::timeout(std::time::Duration::from_secs(3), request)
            .await
            .map_err(|_| LinearError::Retry("comment reaction timed out".into(), None))??;
        Ok(())
    }

    /// None means there is no known session. Some reports whether Linear accepted the activity.
    pub async fn issue_activity(
        &self,
        issue: &str,
        content: ActivityContent<'_>,
        ephemeral: bool,
    ) -> Option<bool> {
        let session = self.sessions.lock().await.get(issue).cloned();
        let Some(session) = session else {
            if !ephemeral {
                tracing::info!(
                    issue_id = issue,
                    "Linear activity unavailable without a session association"
                );
            }
            return None;
        };
        let delivered = self.post_activity(&session, content, ephemeral).await;
        if !delivered {
            tracing::warn!(issue_id = issue, session_id = %session, "Linear session activity delivery failed");
        }
        Some(delivered)
    }

    pub(crate) async fn post_activity(
        &self,
        session: &str,
        content: ActivityContent<'_>,
        ephemeral: bool,
    ) -> bool {
        let request = self.create_agent_activity(ActivityCreate {
            agent_session_id: session,
            content,
            ephemeral,
        });
        match tokio::time::timeout(std::time::Duration::from_secs(3), request).await {
            Ok(Ok(_)) => return true,
            Ok(Err(error)) => {
                tracing::warn!(session, %error, "Could not publish Linear session activity")
            }
            Err(_) => tracing::warn!(session, "Linear session activity timed out"),
        }
        false
    }

    pub async fn authorized_reply(
        &self,
        issue: &str,
        parent: &str,
        author: &str,
    ) -> Result<Option<Comment>> {
        use time::{OffsetDateTime, format_description::well_known::Rfc3339};
        fn comment_time(value: &str) -> Result<OffsetDateTime> {
            OffsetDateTime::parse(value, &Rfc3339)
                .map_err(|_| LinearError::Retry("invalid Linear comment timestamp".into(), None))
        }

        if author.is_empty() || author == self.identity().user_id {
            return Ok(None);
        }
        let thread = self.comment_thread(parent).await?;
        let root = thread.root;
        if root.id != parent
            || root.issue_id.as_deref() != Some(issue)
            || root.parent_id.is_some()
            || root.archived_at.is_some()
            || !root
                .user
                .is_some_and(|user| user.id == self.identity().user_id)
        {
            return Err(LinearError::Block(
                "Linear clarification thread is unavailable or does not belong to this issue"
                    .into(),
            ));
        }
        let created = comment_time(&root.created_at)?;
        let mut best: Option<(OffsetDateTime, Comment)> = None;
        for reply in thread.replies.into_iter().filter(|reply| {
            reply.parent_id.as_deref() == Some(parent)
                && reply.issue_id.as_deref() == Some(issue)
                && reply
                    .user
                    .as_ref()
                    .is_some_and(|user| user.id == author && !user.app && user.active)
                && reply.bot_actor.is_none()
                && reply.external_user.is_none()
                && reply.on_behalf_of.is_none()
        }) {
            let at = comment_time(&reply.created_at)?;
            if at > created
                && reply.id != parent
                && !reply.body.trim().is_empty()
                && best
                    .as_ref()
                    .is_none_or(|(previous, comment)| (at, &reply.id) < (*previous, &comment.id))
            {
                best = Some((at, reply));
            }
        }
        Ok(best.map(|(_, reply)| reply))
    }

    pub async fn publish_comment(&self, id: &str, marker: &str, body: &str) -> Result<String> {
        if let Some(existing) = self.comments(id).await?.into_iter().find(|comment| {
            comment
                .user
                .as_ref()
                .is_some_and(|user| user.id == self.identity().user_id)
                && comment.body.lines().next() == Some(marker)
        }) {
            return Ok(existing.id);
        }
        // Linear accepts a caller-provided UUIDv4. Reuse it even before the write is visible.
        let hash = Sha256::digest(format!("{id}\0{marker}"));
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash[..16]);
        let uuid = uuid::Builder::from_random_bytes(bytes)
            .into_uuid()
            .to_string();
        let comment = self
            .create_comment(CommentCreate {
                issue_id: id,
                body,
                parent_id: None,
                id: Some(&uuid),
                do_not_subscribe_to_issue: true,
            })
            .await?;
        if comment.id != uuid {
            return Err(LinearError::Retry(
                "Linear returned an unexpected comment ID".into(),
                None,
            ));
        }
        Ok(uuid)
    }

    pub async fn transition_delegated_issue(
        &self,
        id: &str,
        expected: &str,
        target: &str,
    ) -> Result<()> {
        // Linear has no compare-and-swap. Verify the live state before updating it.
        let current = self.issue_status(id).await?.ok_or(LinearError::Changed)?;
        if current.id != id
            || !current
                .delegate
                .is_some_and(|user| user.id == self.identity().user_id)
        {
            return Err(LinearError::Changed);
        }
        match current.state.id.as_str() {
            state if state == target => return Ok(()),
            state if state == expected => {}
            _ => return Err(LinearError::Changed),
        }
        let updated = self.update_issue_status(id, target).await?;
        if updated.id != id {
            return Err(LinearError::Retry(
                "Linear returned an unexpected issue ID".into(),
                None,
            ));
        }
        (updated.state.id == target)
            .then_some(())
            .ok_or(LinearError::Changed)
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
                code @ ("AUTHENTICATION_ERROR"
                | "FORBIDDEN"
                | "GRAPHQL_VALIDATION_FAILED"
                | "BAD_USER_INPUT"),
            ) => return Err(LinearError::Block(format!("Linear GraphQL {code}"))),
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
