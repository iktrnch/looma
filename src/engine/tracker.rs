use super::types::{Fault, Result};
use crate::linear::{self, LinearClient};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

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
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Comment {
    pub id: String,
    pub body: String,
    pub ours: bool,
    pub author_id: Option<String>,
    pub parent_id: Option<String>,
    pub created_at: Option<String>,
}
#[async_trait]
pub trait Tracker: Send + Sync {
    fn actor_id(&self) -> &str;
    async fn reply(&self, issue: &str, parent: &str, author: &str) -> Result<Option<Comment>>;
    async fn comments(&self, issue: &str) -> Result<Vec<Comment>>;
    async fn states(&self, team: &str) -> Result<Vec<(String, String)>>; // (name,id)
    async fn activity(
        &self,
        issue: &str,
        content: linear::ActivityContent<'_>,
        ephemeral: bool,
    ) -> Option<bool>;
    async fn recover_session(&self, issue: &str, session: &str) -> Result<bool>;
    async fn respond_to_prompt(&self, session: &str, body: &str);
    async fn acknowledge_comment(&self, comment: &str) -> Result<()>;
    async fn issue(&self, id: &str) -> Result<Option<Issue>>;
    async fn comment(&self, id: &str, marker: &str, body: &str) -> Result<String>; // dedupe own, marker included in body
    async fn transition(&self, id: &str, expected: &str, target: &str) -> Result<()>;
}

impl From<linear::LinearError> for Fault {
    fn from(error: linear::LinearError) -> Self {
        match error {
            linear::LinearError::Changed => Self::Changed,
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

    async fn activity(
        &self,
        issue: &str,
        content: linear::ActivityContent<'_>,
        ephemeral: bool,
    ) -> Option<bool> {
        self.issue_activity(issue, content, ephemeral).await
    }

    async fn recover_session(&self, issue: &str, session: &str) -> Result<bool> {
        Ok(LinearClient::recover_session(self, issue, session).await?)
    }

    async fn respond_to_prompt(&self, session: &str, body: &str) {
        self.post_activity(session, linear::ActivityContent::Response { body }, false)
            .await;
    }

    async fn acknowledge_comment(&self, comment: &str) -> Result<()> {
        Ok(LinearClient::acknowledge_comment(self, comment).await?)
    }

    async fn issue(&self, id: &str) -> Result<Option<Issue>> {
        LinearClient::issue(self, id)
            .await?
            .map(Issue::try_from)
            .transpose()
    }

    async fn reply(&self, issue: &str, parent: &str, author: &str) -> Result<Option<Comment>> {
        Ok(self
            .authorized_reply(issue, parent, author)
            .await?
            .map(|reply| project_comment(reply, self.actor_id())))
    }

    async fn comments(&self, issue: &str) -> Result<Vec<Comment>> {
        Ok(LinearClient::comments(self, issue)
            .await?
            .into_iter()
            .map(|comment| project_comment(comment, self.actor_id()))
            .collect())
    }

    async fn comment(&self, id: &str, marker: &str, body: &str) -> Result<String> {
        Ok(self.publish_comment(id, marker, body).await?)
    }

    async fn transition(&self, id: &str, expected: &str, target: &str) -> Result<()> {
        Ok(self
            .transition_delegated_issue(id, expected, target)
            .await?)
    }
}

fn project_comment(comment: linear::Comment, actor: &str) -> Comment {
    let author = comment.user.map(|user| user.id);
    Comment {
        ours: author.as_deref() == Some(actor),
        author_id: author
            .or_else(|| comment.external_user.map(|user| user.id))
            .or_else(|| comment.bot_actor.and_then(|actor| actor.id)),
        id: comment.id,
        body: comment.body,
        parent_id: comment.parent_id,
        created_at: Some(comment.created_at),
    }
}
