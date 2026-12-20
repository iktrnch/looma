//! GitHub.com REST. The only mutating routes create a pull request or
//! update its title and body. Retries belong to the durable workflow.
use crate::domain::{Checks, Fault, Forge, Pr, Repo, Result, job_branch_parts};
use async_trait::async_trait;
use octocrab::Octocrab;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};
use tokio::time::timeout;

pub struct Github {
    client: Octocrab,
    deadline: Duration,
}

enum Operation<'a> {
    Read(&'a str),
    Create(Value),
    Edit(u64, Value),
}

fn malformed() -> Fault {
    Fault::Retry("invalid GitHub response".into(), None)
}
fn transport() -> Fault {
    Fault::Retry("GitHub transport failed".into(), None)
}

fn sha(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(malformed)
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
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Fault::Block("invalid GitHub token".into()));
        }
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

    async fn request(&self, repo: &Repo, op: Operation<'_>) -> Result<Value> {
        let prefix = format!("/repos/{}", repo.github_repo);
        timeout(self.deadline, async {
            let response = match op {
                Operation::Read(route) => self.client._get(format!("{prefix}/{route}")).await,
                Operation::Create(body) => {
                    self.client
                        ._post(format!("{prefix}/pulls"), Some(&body))
                        .await
                }
                Operation::Edit(number, body) => {
                    self.client
                        ._patch(format!("{prefix}/pulls/{number}"), Some(&body))
                        .await
                }
            }
            .map_err(|_| transport())?;
            let status = response.status().as_u16();
            let number = |key: &str| {
                response
                    .headers()
                    .get(key)?
                    .to_str()
                    .ok()?
                    .parse::<u64>()
                    .ok()
            };
            let after = number("retry-after");
            let limited = number("x-ratelimit-remaining") == Some(0);
            if status == 429 || status == 403 && (after.is_some() || limited) {
                let now = SystemTime::UNIX_EPOCH
                    .elapsed()
                    .unwrap_or_default()
                    .as_secs();
                return Err(Fault::RateLimited(after.or_else(|| {
                    number("x-ratelimit-reset").map(|t| t.saturating_sub(now))
                })));
            }
            match status {
                200 | 201 => {}
                408 | 409 | 422 | 500.. => {
                    return Err(Fault::Retry(format!("GitHub HTTP {status}"), after));
                }
                _ => return Err(Fault::Block(format!("GitHub HTTP {status}"))),
            }
            let text = self
                .client
                .body_to_string(response)
                .await
                .map_err(|_| transport())?;
            serde_json::from_str(&text).map_err(|_| malformed())
        })
        .await
        .map_err(|_| transport())?
    }

    async fn get(&self, r: &Repo, path: &str) -> Result<Value> {
        self.request(r, Operation::Read(path)).await
    }

    async fn find(&self, r: &Repo, branch: &str) -> Result<Option<u64>> {
        validate_branch(r, branch)?;
        let owner = r.github_repo.split_once('/').ok_or_else(malformed)?.0;
        // Include closed PRs and detect retargeting rather than creating a
        // second PR against a different base.
        let results = self
            .get(
                r,
                &format!("pulls?head={owner}:{branch}&state=all&per_page=2"),
            )
            .await?;
        match results.as_array().ok_or_else(malformed)?.as_slice() {
            [] => Ok(None),
            [pr] => pr["number"].as_u64().map(Some).ok_or_else(malformed),
            _ => Err(Fault::Block("multiple PRs for job branch".into())),
        }
    }

    async fn pull(&self, r: &Repo, branch: &str, number: u64) -> Result<Value> {
        validate_branch(r, branch)?;
        let data = self.get(r, &format!("pulls/{number}")).await?;
        let matches = |side: &str, name: &str| {
            data[side]["ref"] == name
                && data[side]["repo"]["full_name"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&r.github_repo))
        };
        if data["number"] != number || !matches("head", branch) || !matches("base", &r.base_branch)
        {
            return Err(Fault::Block("GitHub PR identity changed".into()));
        }
        Ok(data)
    }

    async fn checks(&self, r: &Repo, base: &str, head: &str) -> Result<Checks> {
        if r.required_checks.is_empty() {
            return Err(Fault::Block("no required checks".into()));
        }
        // A green check on a head that predates a base change is insufficient.
        let comparison = self
            .get(r, &format!("compare/{base}...{head}?per_page=1"))
            .await?;
        if comparison["behind_by"].as_u64().ok_or_else(malformed)? > 0 {
            return Ok(Checks::Behind(format!(
                "Operator must update the job branch to include {} at {base}, verify the local workspace and remote heads agree, then requeue",
                r.base_branch
            )));
        }
        if comparison["status"] != "ahead" {
            return Err(Fault::Block("PR contains no new commits".into()));
        }

        let mut runs = vec![];
        for page in 1..=100 {
            let response = self
                .get(
                    r,
                    &format!("commits/{head}/check-runs?filter=latest&per_page=100&page={page}"),
                )
                .await?;
            let total = response["total_count"].as_u64().ok_or_else(malformed)?;
            let items = response["check_runs"].as_array().ok_or_else(malformed)?;
            runs.extend_from_slice(items);
            if runs.len() as u64 == total {
                break;
            }
            if items.len() != 100 || page == 100 {
                return Err(malformed());
            }
        }
        // GitHub returns commit statuses newest first. Only the latest
        // status for each context counts. When a check and a status share
        // a required name, both must pass.
        let mut statuses = HashMap::new();
        for page in 1..=100 {
            let response = self
                .get(
                    r,
                    &format!("commits/{head}/statuses?per_page=100&page={page}"),
                )
                .await?;
            let items = response.as_array().ok_or_else(malformed)?;
            for value in items {
                let name = value["context"].as_str().ok_or_else(malformed)?;
                let state = value["state"].as_str().ok_or_else(malformed)?;
                statuses
                    .entry(name.to_owned())
                    .or_insert_with(|| state.to_owned());
            }
            if items.len() < 100 {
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
    runs: &[Value],
    statuses: &HashMap<String, String>,
) -> Checks {
    let mut pending = false;
    let mut failures = vec![];
    for name in names {
        let mut found = false;
        let mut failed = false;
        for run in runs.iter().filter(|run| run["name"] == *name) {
            found = true;
            if run["head_sha"] != head || run["status"] != "completed" {
                pending = true;
            } else {
                match run["conclusion"].as_str() {
                    Some("success") => {}
                    Some("failure") => failed = true,
                    _ => pending = true,
                }
            }
        }
        if let Some(state) = statuses.get(name) {
            found = true;
            match state.as_str() {
                "success" => {}
                "failure" => failed = true,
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
    async fn doctor(&self, repo: &Repo) -> Result<()> {
        let base = self
            .get(repo, &format!("branches/{}", repo.base_branch))
            .await?;
        let sha = sha(&base["commit"]["sha"])?;
        if base["name"] != repo.base_branch {
            return Err(Fault::Block("invalid GitHub target".into()));
        }
        self.get(repo, "pulls?per_page=1")
            .await?
            .as_array()
            .ok_or_else(malformed)?;
        self.get(repo, &format!("commits/{sha}/check-runs?per_page=1"))
            .await?["check_runs"]
            .as_array()
            .ok_or_else(malformed)?;
        self.get(repo, &format!("commits/{sha}/statuses?per_page=1"))
            .await?
            .as_array()
            .ok_or_else(malformed)?;
        Ok(())
    }

    async fn discover(&self, r: &Repo, branch: &str, number: Option<u64>) -> Result<Option<Pr>> {
        let number = match number {
            Some(n) => n,
            None => match self.find(r, branch).await? {
                Some(n) => n,
                None => return Ok(None),
            },
        };
        let data = self.pull(r, branch, number).await?;
        let head = sha(&data["head"]["sha"])?;
        let base = sha(&data["base"]["sha"])?;
        let merged = data["merged"].as_bool().ok_or_else(malformed)?;
        let closed = match data["state"].as_str() {
            Some("open") if !merged => false,
            Some("closed") => true,
            _ => return Err(malformed()),
        };
        let merge_sha = if merged {
            Some(sha(&data["merge_commit_sha"])?.into())
        } else {
            None
        };
        let mergeable = data["mergeable"].as_bool();
        let checks = if closed || mergeable == Some(false) {
            Checks::Pending
        } else {
            self.checks(r, base, head).await?
        };
        // CI pagination can take several requests. Discard evidence about
        // a replaced candidate or a PR closed during that interval.
        if checks != Checks::Pending {
            let current = self.pull(r, branch, number).await?;
            if current["head"]["sha"] != head
                || current["base"]["sha"] != base
                || current["state"] != "open"
                || current["merged"] != false
                || current["mergeable"] != data["mergeable"]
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
        let number = if let Some(number) = self.find(r, branch).await? {
            let existing = self.pull(r, branch, number).await?;
            if existing["state"] == "open"
                && existing["merged"] == false
                && (existing["title"] != title || existing["body"] != body)
            {
                self.request(
                    r,
                    Operation::Edit(number, json!({"title":title,"body":body})),
                )
                .await?;
            }
            number
        } else {
            let created = self
                .request(
                    r,
                    Operation::Create(
                        json!({"title":title,"body":body,"head":branch,"base":r.base_branch}),
                    ),
                )
                .await?;
            created["number"].as_u64().ok_or_else(malformed)?
        };
        self.discover(r, branch, Some(number))
            .await?
            .ok_or_else(malformed)
    }
}

#[cfg(test)]
mod tests;
