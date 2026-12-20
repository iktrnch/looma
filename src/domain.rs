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
    #[error("temporary completed turn: {0}")]
    TurnRetry(String, Option<u64>),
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
    #[serde(default)]
    pub linear_project_id: String,
    pub github_repo: String,
    #[serde(skip)]
    pub clone_url: String,
    pub base_branch: String,
    pub required_checks: Vec<String>,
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
    pub updated: String,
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
    fn actor_id(&self) -> Option<&str> {
        None
    }
    async fn reply(&self, _: &str, _: &str, _: &str) -> Result<Option<Comment>> {
        Ok(None)
    }
    async fn states(&self, team: &str) -> Result<Vec<(String, String)>>; // (name,id)
    async fn issues(&self, repo: &Repo, todo: &str) -> Result<Vec<Issue>>;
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
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Role {
    Developer,
    Reviewer,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct Agent {
    pub model: Option<String>,
}
pub struct Request {
    pub attempt_id: String,
    pub agent: Agent,
    pub role: Role,
    pub workspace: PathBuf,
    pub sandbox_id: String,
    pub review_round: u32,
    pub session_updates: tokio::sync::watch::Sender<Option<String>>,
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
    async fn cancel_attempt(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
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
    #[serde(default)]
    pub sandbox: Option<String>,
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
