use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppIdentity {
    pub user_id: String,
    pub organization_id: String,
}

#[derive(Debug, Deserialize)]
pub struct EntityId {
    pub id: String,
}

#[derive(Debug, Deserialize)]
pub struct Issue {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub description: Option<String>,
    pub priority: f64,
    pub state: WorkflowState,
    pub project: Option<EntityId>,
    pub team: EntityId,
    pub delegate: Option<EntityId>,
    pub assignee: Option<EntityId>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(skip)]
    pub incoming_relations: Vec<IssueRelation>,
}

#[derive(Debug, Deserialize)]
pub struct IssueRelation {
    #[serde(rename = "type")]
    pub kind: IssueRelationType,
    pub issue: RelatedIssue,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum IssueRelationType {
    Blocks,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub struct RelatedIssue {
    pub id: String,
    pub state: WorkflowState,
}

#[derive(Debug, Deserialize)]
pub struct IssueStatus {
    pub id: String,
    pub delegate: Option<EntityId>,
    pub state: EntityId,
}

#[derive(Debug, Deserialize)]
pub struct WorkflowState {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Deserialize)]
pub struct Project {
    pub id: String,
    #[serde(rename = "archivedAt", deserialize_with = "Deserialize::deserialize")]
    pub archived_at: Option<String>,
    #[serde(skip)]
    pub teams: Vec<EntityId>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    pub id: String,
    pub body: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub issue_id: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub parent_id: Option<String>,
    pub created_at: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub archived_at: Option<String>,
    pub user: Option<CommentUser>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub bot_actor: Option<BotActor>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub external_user: Option<EntityId>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub on_behalf_of: Option<EntityId>,
}

#[derive(Debug, Deserialize)]
pub struct BotActor {
    pub id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CommentUser {
    pub id: String,
    pub app: bool,
    pub active: bool,
}

#[derive(Debug)]
pub struct CommentThread {
    pub root: Comment,
    pub replies: Vec<Comment>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentCreate<'a> {
    pub issue_id: &'a str,
    pub body: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<&'a str>,
    pub do_not_subscribe_to_issue: bool,
}

/// Agent-authored activity content.
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ActivityContent<'a> {
    Thought {
        body: &'a str,
    },
    Action {
        action: &'a str,
        parameter: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<&'a str>,
    },
    Response {
        body: &'a str,
    },
    Error {
        body: &'a str,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityCreate<'a> {
    pub agent_session_id: &'a str,
    pub content: ActivityContent<'a>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Page<T> {
    pub nodes: Vec<T>,
    pub page_info: PageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PageInfo {
    pub has_next_page: bool,
    pub end_cursor: Option<String>,
}

#[derive(Serialize)]
pub(super) struct GraphqlRequest<'a, V> {
    pub query: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variables: Option<V>,
}

#[derive(Deserialize)]
pub(super) struct GraphqlResponse<'a> {
    #[serde(default)]
    pub errors: Vec<GraphqlError>,
    #[serde(borrow)]
    pub data: Option<&'a serde_json::value::RawValue>,
}

#[derive(Deserialize)]
pub(super) struct GraphqlError {
    pub extensions: Option<ErrorExtensions>,
}

#[derive(Deserialize)]
pub(super) struct ErrorExtensions {
    pub code: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ViewerResponse {
    pub viewer: CommentUser,
    pub organization: EntityId,
}

#[derive(Serialize)]
pub(super) struct PageVariables<'a> {
    pub id: &'a str,
    pub after: Option<String>,
}

#[derive(Serialize)]
pub(super) struct MutationVariables<T> {
    pub input: T,
}

#[derive(Serialize)]
pub(super) struct IssueStatusVariables<'a> {
    pub id: &'a str,
    pub target: &'a str,
}

#[derive(Deserialize)]
pub(super) struct QueryField<T> {
    pub result: T,
}

#[derive(Deserialize)]
pub(super) struct Connection<T> {
    pub page: Page<T>,
}

#[derive(Deserialize)]
pub(super) struct NodePage<T, P> {
    #[serde(flatten)]
    pub node: T,
    pub page: Page<P>,
}

#[derive(Deserialize)]
pub(super) struct MutationResult<T> {
    pub success: bool,
    pub node: Option<T>,
}

#[derive(Serialize, Default, Clone, Copy)]
pub(super) struct IssueFilter<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Equals<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team: Option<IdFilter<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<IdFilter<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<IdFilter<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegate: Option<IdFilter<'a>>,
}

impl<'a> IssueFilter<'a> {
    pub fn by_id(id: &'a str) -> Self {
        Self {
            id: Some(Equals { eq: id }),
            ..Default::default()
        }
    }
}

#[derive(Serialize, Clone, Copy)]
pub(super) struct Equals<'a> {
    pub eq: &'a str,
}

#[derive(Serialize, Clone, Copy)]
pub(super) struct IdFilter<'a> {
    pub id: Equals<'a>,
}

impl<'a> IdFilter<'a> {
    pub fn new(eq: &'a str) -> Self {
        Self { id: Equals { eq } }
    }
}

#[derive(Serialize)]
pub(super) struct IssueFilterVariables<'a> {
    pub filter: IssueFilter<'a>,
}

#[derive(Serialize)]
pub(super) struct IssuePageVariables<'a> {
    pub filter: IssueFilter<'a>,
    pub after: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Nodes<T> {
    pub nodes: Vec<T>,
}
