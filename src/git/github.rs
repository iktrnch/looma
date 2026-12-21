//! GitHub.com REST. The only mutating routes create a pull request or
//! update its title and body. Retries belong to the durable workflow.
use super::repository::job_branch_parts;
use crate::{
    config::Repo,
    engine::{
        store::now,
        types::{Fault, Result},
    },
};
use async_trait::async_trait;
use octocrab::{
    Octocrab,
    models::{IssueState, Status, StatusState, pulls::PullRequest},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::HashMap, future::Future, time::Duration};
use tokio::time::timeout;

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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Feedback {
    pub id: String,
    pub body: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub state: Option<String>,
}

#[derive(Deserialize)]
struct FeedbackEntry {
    id: u64,
    body: Option<String>,
    path: Option<String>,
    line: Option<u64>,
    state: Option<String>,
    user: Option<FeedbackAuthor>,
}

#[derive(Deserialize)]
struct FeedbackAuthor {
    #[serde(rename = "type")]
    kind: String,
}

#[async_trait]
pub trait Forge: Send + Sync {
    async fn feedback(&self, repo: &Repo, number: u64) -> Result<Vec<Feedback>>;
    async fn doctor(&self, repo: &Repo) -> Result<()>;
    async fn discover(&self, repo: &Repo, branch: &str, number: Option<u64>) -> Result<Option<Pr>>;
    async fn publish(&self, repo: &Repo, branch: &str, title: &str, body: &str) -> Result<Pr>;
}

pub struct Github {
    client: Octocrab,
    deadline: Duration,
}

fn malformed() -> Fault {
    Fault::Retry("invalid GitHub response".into(), None)
}
fn transport() -> Fault {
    Fault::Retry("GitHub transport failed".into(), None)
}

fn sha(value: &str) -> Result<&str> {
    if value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(value)
    } else {
        Err(malformed())
    }
}

#[derive(Deserialize)]
struct Number {
    number: u64,
}

#[derive(Deserialize)]
struct CheckPage {
    total_count: usize,
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize)]
struct CheckRun {
    name: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct Comparison {
    status: String,
    behind_by: u32,
}

fn validate_branch(repo: &Repo, branch: &str) -> Result<()> {
    if branch == repo.base_branch
        || !job_branch_parts(branch).is_some_and(|(_, n)| {
            !n.is_empty()
                && !n.contains("..")
                && n.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        })
    {
        return Err(Fault::Block("unexpected PR branch".into()));
    }
    Ok(())
}

impl Github {
    pub fn new(token: String) -> Result<Self> {
        Self::at(token, "https://api.github.com")
    }

    fn at(token: String, uri: &str) -> Result<Self> {
        let client = Octocrab::builder()
            .personal_token(token)
            .base_uri(uri)
            .and_then(|builder| builder.build())
            .map_err(|_| Fault::Block("GitHub HTTP setup failed".into()))?;
        Ok(Self {
            client,
            deadline: Duration::from_secs(30),
        })
    }

    async fn response<T>(&self, request: impl Future<Output = octocrab::Result<T>>) -> Result<T> {
        timeout(self.deadline, request)
            .await
            .map_err(|_| transport())?
            .map_err(|error| {
                let octocrab::Error::GitHub { source, .. } = error else {
                    return transport();
                };
                let status = source.status_code.as_u16();
                let number = |key: &str| {
                    source
                        .headers
                        .as_ref()?
                        .get(key)?
                        .to_str()
                        .ok()?
                        .parse::<u64>()
                        .ok()
                };
                let after = number("retry-after");
                match status {
                    429 | 403
                        if status == 429
                            || after.is_some()
                            || number("x-ratelimit-remaining") == Some(0) =>
                    {
                        Fault::RateLimited(after.or_else(|| {
                            source
                                .rate_limit_reset
                                .map(|t| t.saturating_sub(now() as u64))
                        }))
                    }
                    408 | 409 | 422 | 500.. => Fault::Retry(format!("GitHub HTTP {status}"), after),
                    _ => Fault::Block(format!("GitHub HTTP {status}")),
                }
            })
    }

    async fn get<T: DeserializeOwned>(&self, r: &Repo, path: &str) -> Result<T> {
        self.response(
            self.client
                .get(format!("/repos/{}/{path}", r.github_repo), None::<&()>),
        )
        .await
    }

    async fn find(&self, r: &Repo, branch: &str) -> Result<Option<u64>> {
        let owner = r.github_repo.split_once('/').ok_or_else(malformed)?.0;
        // Include closed PRs and detect retargeting rather than creating a
        // second PR against a different base.
        let results: Vec<Number> = self
            .get(
                r,
                &format!("pulls?head={owner}:{branch}&state=all&per_page=2"),
            )
            .await?;
        match results.as_slice() {
            [] => Ok(None),
            [pr] => Ok(Some(pr.number)),
            _ => Err(Fault::Block("multiple PRs for job branch".into())),
        }
    }

    async fn pull(&self, r: &Repo, branch: &str, number: u64) -> Result<PullRequest> {
        let data: PullRequest = self.get(r, &format!("pulls/{number}")).await?;
        let matches = |name: &str, repo: Option<&octocrab::models::Repository>, expected: &str| {
            name == expected
                && repo
                    .and_then(|r| r.full_name.as_deref())
                    .is_some_and(|name| name.eq_ignore_ascii_case(&r.github_repo))
        };
        if data.number != number
            || !matches(&data.head.ref_field, data.head.repo.as_ref(), branch)
            || !matches(
                &data.base.ref_field,
                data.base.repo.as_ref(),
                &r.base_branch,
            )
        {
            return Err(Fault::Block("GitHub PR identity changed".into()));
        }
        Ok(data)
    }

    async fn checks(&self, r: &Repo, base: &str, head: &str) -> Result<Checks> {
        // A green check on a head that predates a base change is insufficient.
        let comparison: Comparison = self
            .get(r, &format!("compare/{base}...{head}?per_page=1"))
            .await?;
        if comparison.behind_by > 0 {
            return Ok(Checks::Behind(format!(
                "Operator must update the job branch to include {} at {base}, verify the local workspace and remote heads agree, then requeue",
                r.base_branch
            )));
        }
        if comparison.status != "ahead" {
            return Err(Fault::Block("PR contains no new commits".into()));
        }

        let mut runs = vec![];
        for page in 1..=100 {
            let response: CheckPage = self
                .get(
                    r,
                    &format!("commits/{head}/check-runs?filter=latest&per_page=100&page={page}"),
                )
                .await?;
            let count = response.check_runs.len();
            runs.extend(response.check_runs);
            if runs.len() >= response.total_count {
                break;
            }
            if count != 100 || page == 100 {
                return Err(malformed());
            }
        }
        // GitHub returns commit statuses newest first. Only the latest
        // status for each context counts. When a check and a status share
        // a required name, both must pass.
        let mut statuses = HashMap::new();
        for page in 1..=100 {
            let items: Vec<Status> = self
                .get(
                    r,
                    &format!("commits/{head}/statuses?per_page=100&page={page}"),
                )
                .await?;
            let count = items.len();
            for status in items {
                if let Some(context) = status.context {
                    statuses.entry(context).or_insert(status.state);
                }
            }
            if count < 100 {
                break;
            }
            if page == 100 {
                return Err(malformed());
            }
        }
        Ok(required(&r.required_checks, head, &runs, &statuses))
    }
}

fn required(
    names: &[String],
    head: &str,
    runs: &[CheckRun],
    statuses: &HashMap<String, StatusState>,
) -> Checks {
    let mut pending = false;
    let mut failures = vec![];
    for name in names {
        let mut found = false;
        let mut failed = false;
        for run in runs.iter().filter(|run| run.name == *name) {
            found = true;
            if run.head_sha != head || run.status != "completed" {
                pending = true;
            } else {
                match run.conclusion.as_deref() {
                    Some("success") => {}
                    Some("failure") => failed = true,
                    _ => pending = true,
                }
            }
        }
        if let Some(state) = statuses.get(name) {
            found = true;
            match state {
                StatusState::Success => {}
                StatusState::Failure => failed = true,
                _ => pending = true,
            }
        }
        if failed {
            failures.push(name.clone())
        }
        pending |= !found;
    }
    if !failures.is_empty() {
        Checks::Failed(failures)
    } else if pending {
        Checks::Pending
    } else {
        Checks::Passed
    }
}

#[async_trait]
impl Forge for Github {
    async fn feedback(&self, r: &Repo, number: u64) -> Result<Vec<Feedback>> {
        let mut feedback = Vec::new();
        for (kind, path) in [
            ("issue", format!("issues/{number}/comments")),
            ("inline", format!("pulls/{number}/comments")),
            ("review", format!("pulls/{number}/reviews")),
        ] {
            for page in 1.. {
                let entries: Vec<FeedbackEntry> = self
                    .get(r, &format!("{path}?per_page=100&page={page}"))
                    .await?;
                let last = entries.len() < 100;
                feedback.extend(
                    entries
                        .into_iter()
                        .filter(|entry| entry.user.as_ref().is_some_and(|user| user.kind == "User"))
                        .map(|entry| Feedback {
                            id: format!("{kind}-{}", entry.id),
                            body: entry.body.unwrap_or_default(),
                            path: entry.path,
                            line: entry.line,
                            state: entry.state,
                        }),
                );
                if last {
                    break;
                }
            }
        }
        Ok(feedback)
    }

    async fn doctor(&self, repo: &Repo) -> Result<()> {
        let _: Vec<Number> = self.get(repo, "pulls?per_page=1").await?;
        Ok(())
    }

    async fn discover(&self, r: &Repo, branch: &str, number: Option<u64>) -> Result<Option<Pr>> {
        validate_branch(r, branch)?;
        let number = match number {
            Some(n) => n,
            None => match self.find(r, branch).await? {
                Some(n) => n,
                None => return Ok(None),
            },
        };
        let data = self.pull(r, branch, number).await?;
        let head = sha(&data.head.sha)?;
        let base = sha(&data.base.sha)?;
        let merged = data.merged.ok_or_else(malformed)?;
        let closed = data.state.ok_or_else(malformed)? == IssueState::Closed;
        if merged && !closed {
            return Err(malformed());
        }
        let merge_sha = if merged {
            Some(sha(data.merge_commit_sha.as_deref().ok_or_else(malformed)?)?.into())
        } else {
            None
        };
        let mergeable = data.mergeable;
        let checks = if closed || mergeable == Some(false) {
            Checks::Pending
        } else {
            self.checks(r, base, head).await?
        };
        // CI pagination can take several requests. Discard evidence about
        // a replaced candidate or a PR closed during that interval.
        if checks != Checks::Pending {
            let current = self.pull(r, branch, number).await?;
            if current.head.sha != head
                || current.base.sha != base
                || current.state != Some(IssueState::Open)
                || current.merged != Some(false)
                || current.mergeable != mergeable
            {
                return Err(Fault::Changed);
            }
        }
        Ok(Some(Pr {
            number,
            url: format!("https://github.com/{}/pull/{number}", r.github_repo),
            head: head.into(),
            base: base.into(),
            merged,
            closed,
            mergeable,
            merge_sha,
            checks,
        }))
    }

    async fn publish(&self, r: &Repo, branch: &str, title: &str, body: &str) -> Result<Pr> {
        validate_branch(r, branch)?;
        let number = if let Some(number) = self.find(r, branch).await? {
            let existing = self.pull(r, branch, number).await?;
            if existing.state == Some(IssueState::Open)
                && existing.merged == Some(false)
                && (existing.title.as_deref() != Some(title)
                    || existing.body.as_deref() != Some(body))
            {
                let _: Value = self
                    .response(self.client.patch(
                        format!("/repos/{}/pulls/{number}", r.github_repo),
                        Some(&json!({"title":title,"body":body})),
                    ))
                    .await?;
            }
            number
        } else {
            let created: Number = self
                .response(self.client.post(
                    format!("/repos/{}/pulls", r.github_repo),
                    Some(&json!({"title":title,"body":body,"head":branch,"base":r.base_branch})),
                ))
                .await?;
            created.number
        };
        self.discover(r, branch, Some(number))
            .await?
            .ok_or_else(malformed)
    }
}

#[cfg(test)]
mod tests;
