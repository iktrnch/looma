use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum Fault {
    #[error("requires intervention: {0}")]
    Block(String),
    #[error("temporary: {0}")]
    Retry(String, Option<u64>),
    #[error("rate limited")]
    RateLimited(Option<u64>),
    #[error("cancelled")]
    Cancelled,
    #[error("remote changed")]
    Changed,
    #[error("session unavailable")]
    Resume,
}
pub type Result<T> = std::result::Result<T, Fault>;
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    pub key: String,
    pub linear_team_id: String,
    pub linear_project_id: String,
    pub github_repo: String,
    pub clone_url: String,
    pub base_branch: String,
    pub required_checks: Vec<String>,
    pub developer_prompt: PathBuf,
    pub reviewer_prompt: PathBuf,
    #[serde(default)]
    pub hooks: Hooks,
}
#[derive(Default, Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hooks {
    pub setup: Option<PathBuf>,
    pub before: Option<PathBuf>,
    pub after: Option<PathBuf>,
    pub cleanup: Option<PathBuf>,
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
    pub labels: Vec<String>,
    pub assignee: Option<String>,
    pub blockers: Vec<Blocker>,
    pub updated: String,
    pub created: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Blocker {
    pub id: String,
    pub completed: bool,
    #[serde(alias = "factory")]
    pub looma_managed: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Comment {
    pub id: String,
    pub body: String,
    pub ours: bool,
}
#[async_trait]
pub trait Tracker: Send + Sync {
    async fn states(&self, team: &str) -> Result<Vec<(String, String)>>; // (name,id)
    async fn issues(&self, repo: &Repo) -> Result<Vec<Issue>>;
    async fn issue(&self, id: &str) -> Result<Option<Issue>>;
    async fn comments(&self, id: &str) -> Result<Vec<Comment>>;
    async fn comment(&self, id: &str, marker: &str, body: &str) -> Result<String>; // dedupe own, marker included in body
    async fn transition(&self, id: &str, expected: &str, target: &str) -> Result<()>;
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Checks {
    Behind(String),
    Pending,
    Passed,
    Failed(Vec<String>),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pr {
    pub number: u64,
    pub url: String,
    pub head: String,
    pub base: String,
    pub merged: bool,
    pub closed: bool,
    pub merge_sha: Option<String>,
    pub mergeable: Option<bool>,
    pub checks: Checks,
}
#[async_trait]
pub trait Forge: Send + Sync {
    async fn doctor(&self, repo: &Repo) -> Result<()>;
    async fn discover(&self, repo: &Repo, branch: &str, number: Option<u64>) -> Result<Option<Pr>>;
    async fn publish(&self, repo: &Repo, branch: &str, title: &str, body: &str) -> Result<Pr>;
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Codex,
    Claude,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Role {
    Developer,
    Reviewer,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub provider: Provider,
    pub model: Option<String>,
    pub binary: PathBuf,
    pub api_key_env: Option<String>,
    pub codex_auth_dir: Option<PathBuf>,
}
pub struct Request {
    pub attempt_id: String,
    pub agent: Agent,
    pub role: Role,
    pub workspace: PathBuf,
    pub prompt: String,
    pub resume: Option<String>,
    pub timeout: Duration,
    pub idle: Duration,
    pub cancel: CancellationToken,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    pub session: Option<String>,
    pub output: serde_json::Value,
}
#[async_trait]
pub trait Runner: Send + Sync {
    async fn doctor(&self, agent: &Agent) -> Result<()>;
    async fn execute(&self, request: Request) -> Result<Run>;
}

pub(crate) const JOB_BRANCH_NAMESPACE: &str = "looma";

pub(crate) fn job_branch_parts(branch: &str) -> Option<(&str, &str)> {
    let (namespace, stem) = branch.split_once('/')?;
    // Recorded jobs retain their original remote branch and PR identity.
    matches!(namespace, JOB_BRANCH_NAMESPACE | "twillom").then_some((namespace, stem))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Work {
    pub path: PathBuf,
    pub branch: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Candidate {
    pub head: String,
    pub base: String,
    pub merge_base: String,
    pub diff: String,
}
