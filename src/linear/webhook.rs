use super::{ActivityContent, BotActor, LinearClient, LinearError};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use time::OffsetDateTime;

#[derive(Debug, thiserror::Error)]
pub enum WebhookError {
    #[error("Linear webhook signing secret is missing")]
    MissingSecret,
    #[error("invalid Linear webhook signature")]
    InvalidSignature,
    #[error("missing Linear-Delivery header")]
    MissingDelivery,
    #[error("invalid Linear webhook payload")]
    InvalidPayload,
    #[error("Linear webhook timestamp is outside the 60-second window")]
    StaleTimestamp,
    #[error("Linear webhook belongs to a different organization")]
    WrongOrganization,
}

#[derive(Debug)]
pub struct VerifiedLinearEvent {
    pub delivery_id: String,
    pub metadata: WebhookMetadata,
    pub event: LinearEvent,
}

/// A verified change that can affect issue work.
#[derive(Debug)]
pub enum IssueNotification {
    IssueChanged {
        issue: Box<IssueSnapshot>,
        removed: bool,
        state_changed: bool,
        human_routing_change: bool,
    },
    CommentChanged {
        issue_id: String,
        author_id: String,
        parent_id: Option<String>,
        comment_id: String,
    },
    SessionPrompted {
        issue_id: String,
        prompt: SessionPrompt,
    },
    SessionCreated {
        issue_id: String,
    },
    StopRequested {
        issue_id: String,
    },
}

#[derive(Clone, Deserialize, Serialize)]
pub struct SessionPrompt {
    pub id: String,
    pub session_id: String,
    pub author_id: String,
    pub body: String,
}

impl std::fmt::Debug for SessionPrompt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionPrompt")
            .field("id", &self.id)
            .field("session_id", &self.session_id)
            .field("author_id", &self.author_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookMetadata {
    pub organization_id: String,
    pub webhook_id: String,
    pub webhook_timestamp: f64,
    pub created_at: String,
    pub actor: Option<WebhookActor>,
    pub url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WebhookActor {
    pub id: Option<String>,
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum LinearEvent {
    Issue(IssueEvent),
    Comment(CommentEvent),
    #[serde(rename = "AgentSessionEvent")]
    Session(Box<AgentSessionEvent>),
    /// Authenticated delivery for an event category outside these bindings.
    #[serde(other)]
    Unsupported,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum EntityAction {
    Create,
    Update,
    Remove,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueEvent {
    pub action: EntityAction,
    pub data: IssueSnapshot,
    pub updated_from: Option<IssueChanges>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueSnapshot {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub description: Option<String>,
    pub assignee_id: Option<String>,
    pub delegate_id: Option<String>,
    pub state_id: String,
    pub team_id: String,
    pub project_id: Option<String>,
    pub priority: f64,
    pub created_at: String,
    pub updated_at: String,
    pub archived_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentEvent {
    pub action: EntityAction,
    pub data: WebhookComment,
    pub updated_from: Option<CommentChanges>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookComment {
    pub id: String,
    pub issue_id: Option<String>,
    pub parent_id: Option<String>,
    pub user_id: Option<String>,
    pub user: Option<WebhookUser>,
    pub bot_actor: Option<BotActor>,
    pub body: String,
    // Also used in sessions, whose embedded comment snapshots may omit timestamps.
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub edited_at: Option<String>,
    pub archived_at: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueChanges {
    /// The outer option records field presence. The inner option records its old value.
    #[serde(default, deserialize_with = "previous")]
    pub delegate_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "previous")]
    pub assignee_id: Option<Option<String>>,
    pub state_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentChanges {
    pub body: Option<String>,
    #[serde(default, deserialize_with = "previous")]
    pub edited_at: Option<Option<String>>,
}

fn previous<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<Option<String>>, D::Error> {
    Option::deserialize(de).map(Some)
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SessionAction {
    Created,
    Prompted,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSessionEvent {
    pub action: SessionAction,
    pub app_user_id: String,
    pub agent_session: WebhookSession,
    pub agent_activity: Option<WebhookActivity>,
    pub prompt_context: Option<String>,
    pub previous_comments: Option<Vec<WebhookComment>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookSession {
    pub id: String,
    pub issue_id: Option<String>,
    pub issue: Option<SessionIssue>,
    pub comment_id: Option<String>,
    pub comment: Option<WebhookComment>,
    pub source_comment_id: Option<String>,
    pub creator_id: Option<String>,
    pub creator: Option<WebhookUser>,
    pub status: AgentSessionStatus,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookActivity {
    pub id: String,
    pub agent_session_id: String,
    pub user_id: String,
    pub user: WebhookUser,
    pub content: PromptContent,
    pub signal: Option<ActivitySignal>,
    pub created_at: String,
}

#[derive(Debug, Deserialize)]
pub struct WebhookUser {
    pub id: String,
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SessionIssue {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub description: Option<String>,
    pub url: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AgentSessionStatus {
    Active,
    AwaitingInput,
    Complete,
    Error,
    Pending,
    Stale,
    Stopping,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PromptContent {
    Prompt {
        body: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ActivitySignal {
    Stop,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct WebhookPayload {
    #[serde(flatten)]
    metadata: WebhookMetadata,
    #[serde(flatten)]
    event: LinearEvent,
}

impl LinearClient {
    /// Authenticate the original request bytes before trusting any payload fields.
    pub fn verify_webhook(
        &self,
        signature: &str,
        delivery_id: &str,
        body: &[u8],
    ) -> Result<VerifiedLinearEvent, WebhookError> {
        let secret = self
            .webhook_secret
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or(WebhookError::MissingSecret)?;
        let mut tag = [0; 32];
        hex::decode_to_slice(signature, &mut tag).map_err(|_| WebhookError::InvalidSignature)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
            .expect("HMAC accepts keys of any size");
        mac.update(body);
        mac.verify_slice(&tag)
            .map_err(|_| WebhookError::InvalidSignature)?;

        let WebhookPayload { metadata, event } =
            serde_json::from_slice(body).map_err(|_| WebhookError::InvalidPayload)?;
        let now = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
        if (now as f64 - metadata.webhook_timestamp).abs() > 60_000.0 {
            return Err(WebhookError::StaleTimestamp);
        }
        if metadata.organization_id != self.identity().organization_id {
            return Err(WebhookError::WrongOrganization);
        }
        if delivery_id.trim().is_empty() {
            return Err(WebhookError::MissingDelivery);
        }
        Ok(VerifiedLinearEvent {
            delivery_id: delivery_id.into(),
            metadata,
            event,
        })
    }
}

impl LinearClient {
    async fn save_session(&self, issue: &str, session: &str) -> super::Result<()> {
        let pool = self
            .session_store
            .as_ref()
            .ok_or_else(|| LinearError::Block("Linear session store is unavailable".into()))?;
        sqlx::query("INSERT INTO linear_sessions(issue_id,session_id) VALUES(?,?) ON CONFLICT(issue_id) DO UPDATE SET session_id=excluded.session_id")
            .bind(issue).bind(session).execute(pool).await.map_err(|error| {
                tracing::warn!(issue_id = issue, session_id = session, %error, "Could not persist Linear session");
                LinearError::Retry("Could not persist Linear session".into(), None)
            })?;
        Ok(())
    }

    pub(crate) async fn recover_session(&self, issue: &str, session: &str) -> super::Result<bool> {
        let mut sessions = self.sessions.lock().await;
        if let Some(current) = sessions.get(issue) {
            return Ok(current == session);
        }
        self.save_session(issue, session).await?;
        sessions.insert(issue.into(), session.into());
        Ok(true)
    }

    pub(super) async fn notification(
        &self,
        verified: VerifiedLinearEvent,
    ) -> super::Result<Option<IssueNotification>> {
        use IssueNotification::*;
        let app = self.identity().user_id.as_str();
        let ours = verified
            .metadata
            .actor
            .and_then(|actor| actor.id)
            .as_deref()
            == Some(app);
        Ok(match verified.event {
            LinearEvent::Issue(event) if event.action != EntityAction::Unknown => {
                let state_changed = event
                    .updated_from
                    .as_ref()
                    .and_then(|old| old.state_id.as_ref())
                    .is_some_and(|old| old != &event.data.state_id);
                let delegate_changed = event
                    .updated_from
                    .as_ref()
                    .and_then(|old| old.delegate_id.as_ref())
                    .is_some_and(|old| old != &event.data.delegate_id);
                Some(IssueChanged {
                    issue: Box::new(event.data),
                    removed: event.action == EntityAction::Remove,
                    state_changed,
                    human_routing_change: !ours && (state_changed || delegate_changed),
                })
            }
            LinearEvent::Comment(event) if !ours && event.data.bot_actor.is_none() => {
                let changed = match event.action {
                    EntityAction::Create => true,
                    EntityAction::Update => event
                        .updated_from
                        .is_some_and(|old| old.body.is_some() || old.edited_at.is_some()),
                    _ => false,
                };
                let (Some(author_id), Some(issue_id)) = (event.data.user_id, event.data.issue_id)
                else {
                    return Ok(None);
                };
                (changed && author_id != app).then_some(CommentChanged {
                    issue_id,
                    author_id,
                    parent_id: event.data.parent_id,
                    comment_id: event.data.id,
                })
            }
            LinearEvent::Session(event) if event.app_user_id == app => {
                let AgentSessionEvent {
                    action,
                    agent_session,
                    agent_activity,
                    ..
                } = *event;
                let issue_id = agent_session
                    .issue_id
                    .or_else(|| agent_session.issue.map(|issue| issue.id));
                let session_id = agent_session.id;
                match action {
                    SessionAction::Created => {
                        let Some(issue_id) = issue_id else {
                            return Ok(None);
                        };
                        let mut sessions = self.sessions.try_lock().map_err(|_| {
                            LinearError::Retry("Linear session acknowledgement busy".into(), None)
                        })?;
                        if sessions.get(&issue_id) != Some(&session_id) {
                            // Publish the acknowledgement before workflow activities can see the session.
                            let acknowledged = self
                                .post_activity(
                                    &session_id,
                                    ActivityContent::Thought {
                                        body: "Looma received the request.",
                                    },
                                    true,
                                )
                                .await;
                            if !acknowledged {
                                return Err(LinearError::Retry(
                                    "Linear session acknowledgement failed".into(),
                                    None,
                                ));
                            }
                            self.save_session(&issue_id, &session_id).await?;
                            sessions.insert(issue_id.clone(), session_id);
                        }
                        Some(SessionCreated { issue_id })
                    }
                    SessionAction::Prompted => {
                        let Some(activity) = agent_activity
                            .filter(|a| a.agent_session_id == session_id && a.user_id != app)
                        else {
                            return Ok(None);
                        };
                        if activity.signal == Some(ActivitySignal::Stop) {
                            if let Some(issue_id) = issue_id
                                && self.recover_session(&issue_id, &session_id).await?
                            {
                                return Ok(Some(StopRequested { issue_id }));
                            }
                        } else if activity.signal.is_none()
                            && let PromptContent::Prompt { body } = activity.content
                        {
                            if let Some(issue_id) = issue_id
                                && !body.trim().is_empty()
                            {
                                return Ok(Some(SessionPrompted {
                                    issue_id,
                                    prompt: SessionPrompt {
                                        id: activity.id,
                                        session_id,
                                        author_id: activity.user_id,
                                        body,
                                    },
                                }));
                            }
                            self.post_activity(&session_id, ActivityContent::Response {
                                body: "Send a message from the sidebar of a Linear issue to continue.",
                            }, false).await;
                        }
                        None
                    }
                    _ => None,
                }
            }
            _ => None,
        })
    }
}
