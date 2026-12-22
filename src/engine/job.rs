use super::types::{Development, Finding};
use crate::{
    agent::Role,
    config::{Repo, hash},
    engine::tracker::{Comment, Issue},
    git::{
        Work,
        github::{Checks, Pr},
    },
    linear::SessionPrompt,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Claimed,
    Developing,
    Publishing,
    AwaitingCI,
    Reviewing,
    ReadyForHuman,
    WaitingForHuman,
    Blocked,
    Cancelled,
    Merged,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Notice {
    pub marker: String,
    pub body: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Clarification {
    pub role: Role,
    pub session: String,
    pub marker: String,
    pub question: String,
    pub comment_id: Option<String>,
    pub answer: Option<Comment>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Answer {
    pub question: String,
    // Older checkpoints only stored a snapshot of the answer body.
    pub reply_id: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    #[serde(default)]
    pub app_server: bool,
    #[serde(default)]
    pub reviewer_thread: Option<String>,
    #[serde(default)]
    pub answers: Vec<Answer>,
    #[serde(default)]
    pub prompts: Vec<SessionPrompt>,
    #[serde(default)]
    pub findings: Vec<Finding>,
    #[serde(default)]
    pub external_rework: bool,
    #[serde(default)]
    pub published_attempt: bool,
    #[serde(default)]
    pub last_ready: Option<(String, String)>,
    pub issue: Issue,
    pub repository: String,
    pub target: String,
    pub remote: String,
    pub work: Work,
    pub phase: Phase,
    pub ci_rounds: u32,
    pub round: u32,
    pub reason: Option<String>,
    pub session: Option<String>,
    pub dev: Option<Development>,
    pub approved_spec: Option<String>,
    pub head: Option<String>,
    pub base: Option<String>,
    pub pr: Option<Pr>,
    #[serde(default)]
    pub published_head: Option<String>,
    pub since: i64,
    pub pending: Option<Notice>,
    pub feedback: Option<String>,
    pub desired: Option<String>,
    pub merged_at: Option<i64>,
    pub cleaned: bool,
    #[serde(default)]
    pub clarification: Option<Clarification>,
    #[serde(default)]
    pub attempt: Option<(Role, String)>,
}
pub fn spec(i: &Issue) -> String {
    hash(format!(
        "{:?}",
        (&i.title, &i.description, &i.project, &i.team)
    ))
}
impl Job {
    pub fn new(issue: Issue, r: &Repo, work: Work) -> Self {
        Self {
            app_server: false,
            reviewer_thread: None,
            answers: Vec::new(),
            prompts: Vec::new(),
            findings: Vec::new(),
            external_rework: false,
            published_attempt: false,
            last_ready: None,
            issue,
            repository: r.key.clone(),
            target: r.base_branch.clone(),
            remote: r.github_repo.clone(),
            work,
            phase: Phase::Claimed,
            ci_rounds: 0,
            round: 0,
            reason: None,
            session: None,
            dev: None,
            approved_spec: None,
            head: None,
            base: None,
            pr: None,
            published_head: None,
            since: 0,
            pending: None,
            feedback: None,
            desired: None,
            merged_at: None,
            cleaned: false,
            clarification: None,
            attempt: None,
        }
    }
    pub fn thread(&mut self, role: Role) -> &mut Option<String> {
        match role {
            Role::Developer => &mut self.session,
            Role::Reviewer => &mut self.reviewer_thread,
        }
    }
    pub fn notice(&mut self, body: String) -> String {
        let marker = format!("looma-{}", Uuid::new_v4());
        self.pending = Some(Notice {
            marker: marker.clone(),
            body: format!(
                "{marker}\n\n**Looma · {}**\n\n{body}",
                self.issue.identifier
            ),
        });
        marker
    }
    pub fn rework(&mut self) {
        self.attempt = None;
        self.external_rework = false;
        self.clarification = None;
        self.approved_spec = None;
        self.phase = Phase::Developing;
        self.dev = None;
        self.since = 0;
    }
    pub fn approved(&self, p: &Pr) -> bool {
        self.approved_spec.as_deref() == Some(&spec(&self.issue))
            && self.head.as_ref() == Some(&p.head)
            && self.base.as_ref() == Some(&p.base)
            && p.mergeable == Some(true)
            && !p.closed
            && !p.merged
            && p.checks == Checks::Passed
    }
}
