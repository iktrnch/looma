use super::types::{Fault, Result};
use crate::{
    config::Repo,
    linear::{self, LinearClient},
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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

impl From<linear::LinearError> for Fault {
    fn from(error: linear::LinearError) -> Self {
        match error {
            linear::LinearError::Block(message) => Self::Block(message),
            linear::LinearError::Retry(message, after) => Self::Retry(message, after),
            linear::LinearError::RateLimited(after) => Self::RateLimited(after),
        }
    }
}

impl TryFrom<linear::Issue> for Issue {
    type Error = Fault;

    fn try_from(issue: linear::Issue) -> Result<Self> {
        if issue.id.is_empty()
            || !(0.0..=4.0).contains(&issue.priority)
            || issue.priority.fract() != 0.0
        {
            return Err(Fault::Retry("invalid Linear issue".into(), None));
        }
        Ok(Self {
            id: issue.id,
            identifier: issue.identifier,
            title: issue.title,
            description: issue.description.unwrap_or_default(),
            state: issue.state.id,
            priority: issue.priority as u32,
            project: issue.project.map_or_else(String::new, |project| project.id),
            team: issue.team.id,
            delegate: issue.delegate.map(|delegate| delegate.id),
            assignee: issue.assignee.map(|assignee| assignee.id),
            blockers: issue
                .incoming_relations
                .into_iter()
                .filter(|relation| relation.kind == linear::IssueRelationType::Blocks)
                .map(|relation| Blocker {
                    id: relation.issue.id,
                    completed: relation.issue.state.kind == "completed",
                })
                .collect(),
            created: issue.created_at,
        })
    }
}

#[async_trait]
impl Tracker for LinearClient {
    fn actor_id(&self) -> &str {
        &self.identity().user_id
    }

    async fn states(&self, team: &str) -> Result<Vec<(String, String)>> {
        Ok(self
            .workflow_states(team)
            .await?
            .into_iter()
            .map(|s| (s.name, s.id))
            .collect())
    }

    async fn issues(&self, repo: &Repo, todo: &str) -> Result<Vec<Issue>> {
        self.delegated_issues(
            Some(&repo.linear_team_id),
            Some(repo.linear_project_id.as_str()).filter(|id| !id.is_empty()),
            Some(todo),
        )
        .await?
        .into_iter()
        .map(Issue::try_from)
        .collect()
    }

    async fn issue(&self, id: &str) -> Result<Option<Issue>> {
        LinearClient::issue(self, id)
            .await?
            .map(Issue::try_from)
            .transpose()
    }

    async fn reply(&self, issue: &str, parent: &str, author: &str) -> Result<Option<Comment>> {
        use time::{OffsetDateTime, format_description::well_known::Rfc3339};
        fn comment_time(value: &str) -> Result<OffsetDateTime> {
            OffsetDateTime::parse(value, &Rfc3339)
                .map_err(|_| Fault::Retry("invalid Linear comment timestamp".into(), None))
        }

        if author.is_empty() || author == self.actor_id() {
            return Ok(None);
        }
        let thread = self.comment_thread(parent).await?;
        let root = thread.root;
        if root.id != parent
            || root.issue_id.as_deref() != Some(issue)
            || root.parent_id.is_some()
            || root.archived_at.is_some()
            || !root.user.is_some_and(|user| user.id == self.actor_id())
        {
            return Err(Fault::Block(
                "Linear clarification thread is unavailable or does not belong to this issue"
                    .into(),
            ));
        }
        let created = comment_time(&root.created_at)?;
        let mut best = None;
        for reply in thread.replies {
            if reply.parent_id.as_deref() != Some(parent)
                || reply.issue_id.as_deref() != Some(issue)
                || !reply
                    .user
                    .is_some_and(|user| user.id == author && !user.app && user.active)
                || reply.bot_actor.is_some()
                || reply.external_user.is_some()
                || reply.on_behalf_of.is_some()
            {
                continue;
            }
            let at = comment_time(&reply.created_at)?;
            if at > created
                && reply.id != parent
                && !reply.body.trim().is_empty()
                && best
                    .as_ref()
                    .is_none_or(|(previous, id, _)| (at, &reply.id) < (*previous, id))
            {
                best = Some((at, reply.id, reply.body));
            }
        }
        Ok(best.map(|(_, id, body)| Comment {
            id,
            body,
            ours: false,
        }))
    }

    async fn comments(&self, issue: &str) -> Result<Vec<Comment>> {
        Ok(LinearClient::comments(self, issue)
            .await?
            .into_iter()
            .map(|comment| Comment {
                id: comment.id,
                body: comment.body,
                ours: comment.user.is_some_and(|user| user.id == self.actor_id()),
            })
            .collect())
    }

    async fn comment(&self, id: &str, marker: &str, body: &str) -> Result<String> {
        if let Some(existing) = Tracker::comments(self, id)
            .await?
            .into_iter()
            .find(|comment| comment.ours && comment.body.lines().next() == Some(marker))
        {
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
            .create_comment(linear::CommentCreate {
                issue_id: id,
                body,
                parent_id: None,
                id: Some(&uuid),
                do_not_subscribe_to_issue: true,
            })
            .await?;
        if comment.id != uuid {
            return Err(Fault::Retry(
                "Linear returned an unexpected comment ID".into(),
                None,
            ));
        }
        Ok(uuid)
    }

    async fn transition(&self, id: &str, expected: &str, target: &str) -> Result<()> {
        // Linear has no compare-and-swap. Verify the live state before updating it.
        let current = self.issue_status(id).await?.ok_or(Fault::Changed)?;
        if current.id != id
            || !current
                .delegate
                .is_some_and(|user| user.id == self.actor_id())
        {
            return Err(Fault::Changed);
        }
        if current.state.id == target {
            return Ok(());
        }
        if current.state.id != expected {
            return Err(Fault::Changed);
        }
        let updated = self.update_issue_status(id, target).await?;
        if updated.id != id {
            return Err(Fault::Retry(
                "Linear returned an unexpected issue ID".into(),
                None,
            ));
        }
        if updated.state.id != target {
            return Err(Fault::Changed);
        }
        Ok(())
    }
}
