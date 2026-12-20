use crate::{config::hash, domain::*, output::*};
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
pub struct Evidence {
    pub id: String,
    pub round: u32,
    pub at: i64,
    pub provider: Provider,
    pub review: Review,
    pub findings: Vec<(String, String)>,
    pub specification: String,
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
    pub author: Option<String>,
    pub marker: String,
    pub question: String,
    pub comment_id: Option<String>,
    pub answer: Option<Comment>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub issue: Issue,
    pub repository: String,
    pub target: String,
    pub remote: String,
    pub generation: u32,
    pub work: Work,
    pub digest: String,
    pub phase: Phase,
    pub next: i64,
    pub retries: u32,
    pub ci_rounds: u32,
    pub round: u32,
    pub epoch: u32,
    pub reason: Option<String>,
    pub session: Option<(Provider, String)>,
    pub dev: Option<Development>,
    pub evidence: Option<Evidence>,
    pub head: Option<String>,
    pub base: Option<String>,
    pub merge_base: Option<String>,
    pub pr: Option<Pr>,
    #[serde(default)]
    pub published_head: Option<String>,
    pub since: i64,
    pub pending: Option<Notice>,
    pub feedback: Option<String>,
    pub ready: Vec<String>,
    pub desired: Option<String>,
    pub merged_at: Option<i64>,
    pub cleaned: bool,
    pub completed: Option<(Role, Run)>,
    pub interrupted: bool,
    pub stage: String,
    #[serde(default)]
    pub clarification: Option<Clarification>,
    #[serde(default)]
    pub attempt: Option<(Role, String)>,
    #[serde(default)]
    pub legacy: bool,
}
pub fn spec(i: &Issue) -> String {
    hash(format!(
        "{:?}",
        (&i.title, &i.description, &i.project, &i.team)
    ))
}
impl Job {
    pub fn new(issue: Issue, r: &Repo, generation: u32, work: Work, digest: String) -> Self {
        Self {
            issue,
            repository: r.key.clone(),
            target: r.base_branch.clone(),
            remote: r.github_repo.clone(),
            generation,
            work,
            digest,
            phase: Phase::Claimed,
            next: 0,
            retries: 0,
            ci_rounds: 0,
            round: 0,
            epoch: 0,
            reason: None,
            session: None,
            dev: None,
            evidence: None,
            head: None,
            base: None,
            merge_base: None,
            pr: None,
            published_head: None,
            since: 0,
            pending: None,
            feedback: None,
            ready: vec![],
            desired: None,
            merged_at: None,
            cleaned: false,
            completed: None,
            interrupted: false,
            stage: "reserve".into(),
            clarification: None,
            attempt: None,
            legacy: false,
        }
    }
    pub fn notice(&mut self, body: String) -> String {
        let marker = format!("looma-{}", Uuid::new_v4());
        self.pending = Some(Notice {
            marker: marker.clone(),
            body: format!(
                "{marker}\n\n**Looma · {} · generation {}**\n\n{body}",
                self.issue.identifier, self.generation
            ),
        });
        marker
    }
    pub fn rework(&mut self) {
        self.completed = None;
        self.attempt = None;
        self.clarification = None;
        self.evidence = self
            .evidence
            .take()
            .filter(|e| e.review.verdict != Verdict::Approved);
        self.phase = Phase::Developing;
        self.dev = None;
        self.since = 0;
    }
    pub fn approved(&self, p: &Pr) -> bool {
        self.evidence.as_ref().is_some_and(|e| {
            e.specification == spec(&self.issue)
                && e.review.verdict == Verdict::Approved
                && e.review.head_sha == p.head
                && e.review.base_sha == p.base
                && e.findings.iter().all(|(_, s)| s != "open")
        }) && self.head.as_ref() == Some(&p.head)
            && self.base.as_ref() == Some(&p.base)
            && p.mergeable == Some(true)
            && !p.closed
            && !p.merged
            && p.checks == Checks::Passed
    }
}
