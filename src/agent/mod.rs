//! Docker Sandbox lifecycle and typed Codex App Server sessions.

use crate::engine::types::Result;
use async_trait::async_trait;
use codex::{DynamicToolCall, DynamicToolSpec, RateLimitSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{path::PathBuf, time::Duration};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub mod codex;
pub mod sandbox;
mod session;
pub use session::Codex;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Role {
    Developer,
    Reviewer,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentSettings {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Agent {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub developer: AgentSettings,
    pub reviewer: AgentSettings,
}

impl Agent {
    pub fn settings(&self, role: Role) -> AgentSettings {
        let role = match role {
            Role::Developer => &self.developer,
            Role::Reviewer => &self.reviewer,
        };
        AgentSettings {
            model: role.model.clone().or_else(|| self.model.clone()),
            reasoning_effort: role
                .reasoning_effort
                .clone()
                .or_else(|| self.reasoning_effort.clone()),
        }
    }
}

pub enum RunEvent {
    Thread(String, oneshot::Sender<()>),
    Tool(DynamicToolCall),
    FilesChanged,
    Steered(String),
}

pub struct Steering {
    pub id: String,
    pub input: String,
}

pub struct Request {
    pub issue: String,
    pub steering: Option<mpsc::Receiver<Steering>>,
    pub attempt_id: String,
    pub agent: AgentSettings,
    pub role: Role,
    pub workspace: PathBuf,
    pub sandbox_id: String,
    pub events: mpsc::Sender<RunEvent>,
    pub prompt: String,
    pub instructions: &'static str,
    pub output_schema: Value,
    pub tools: Vec<DynamicToolSpec>,
    pub resume: Option<String>,
    pub recover: bool,
    pub timeout: Duration,
    pub idle: Duration,
    pub cancel: CancellationToken,
}

pub struct Run {
    pub session: Option<String>,
    pub output: String,
}

#[async_trait]
pub trait Runner: Send + Sync {
    async fn execute(&self, request: Request) -> Result<Run>;
    async fn close(&self, _sandbox_id: &str) {}
    fn rate_limits(&self) -> Vec<RateLimitSnapshot> {
        Vec::new()
    }
}
