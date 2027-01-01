//! GitHub App authentication, pull requests, required checks and reviews.
pub(crate) mod onboarding;
use super::{Message, Thread, repository::job_branch_parts};
use crate::{
    config::{GithubConfig, Repo},
    engine::types::{Fault, Result, Review, Verdict},
};
use async_trait::async_trait;
use base64::Engine as _;
use octocrab::{
    Octocrab,
    models::{
        AppId, Author, InstallationId, IssueState, Status, StatusState,
        pulls::{PullRequest, ReviewAction},
        repos::DiffEntry,
    },
    secrecy::ExposeSecret,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::HashMap, fmt::Write, future::Future, time::Duration};
use tokio::{sync::OnceCell, time::timeout};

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
    #[serde(default)]
    pub draft: bool,
    pub merge_sha: Option<String>,
    pub mergeable: Option<bool>,
    pub checks: Checks,
}
#[async_trait]
pub(crate) trait Forge: Send + Sync {
    async fn authorize_message(
        &self,
        repo: &Repo,
        number: u64,
        message: &mut Message,
    ) -> Result<bool>;
    async fn respond_to_message(
        &self,
        repo: &Repo,
        number: u64,
        message: &Message,
        reply: Option<&str>,
        actionable: bool,
    ) -> Result<()>;
    async fn git_authorization(&self, repo: &Repo) -> Result<String>;
    async fn doctor(&self, repo: &Repo) -> Result<()>;
    async fn discover(&self, repo: &Repo, branch: &str, number: Option<u64>) -> Result<Option<Pr>>;
    async fn publish(
        &self,
        repo: &Repo,
        branch: &str,
        known: Option<u64>,
        head: &str,
        title: &str,
        body: &str,
    ) -> Result<Pr>;
    async fn set_draft(&self, repo: &Repo, branch: &str, pr: &Pr, draft: bool) -> Result<()>;
    async fn submit_review(
        &self,
        repo: &Repo,
        branch: &str,
        pr: &Pr,
        marker: &str,
        review: &Review,
    ) -> Result<()>;
}

pub(super) struct Github {
    app: Octocrab,
    app_login: OnceCell<String>,
    clients: HashMap<u64, Octocrab>,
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
struct PublishedComment {
    user: Option<Author>,
    body: Option<String>,
    in_reply_to_id: Option<u64>,
}

fn matches_publication(
    user: Option<&Author>,
    body: Option<&str>,
    login: &str,
    marker: &str,
) -> bool {
    user.is_some_and(|user| user.r#type == "Bot" && user.login.eq_ignore_ascii_case(login))
        && body.and_then(|body| body.lines().last()) == Some(marker)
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
    pub(super) fn new(config: &GithubConfig, repos: &[Repo]) -> Result<Self> {
        let pem = std::fs::read(&config.private_key)
            .map_err(|_| Fault::Block("could not read GitHub App private key".into()))?;
        Self::app(config.app_id, &pem, repos, "https://api.github.com")
    }

    pub(super) fn app(id: u64, pem: &[u8], repos: &[Repo], uri: &str) -> Result<Self> {
        let setup = |_| Fault::Block("GitHub App authentication setup failed".into());
        let app = Octocrab::builder()
            .base_uri(uri)
            .map_err(setup)?
            .app_from_rsa_pem(AppId(id), pem)
            .map_err(setup)?
            .build()
            .map_err(setup)?;
        let mut names = HashMap::<u64, Vec<String>>::new();
        for r in repos {
            let (_, name) = r.github_repo.split_once('/').ok_or_else(malformed)?;
            let group = names.entry(r.installation_id).or_default();
            if !group
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(name))
            {
                group.push(name.to_owned());
            }
        }
        let clients = names
            .into_iter()
            .map(|(id, names)| {
                app.installation_builder(InstallationId(id))
                    .repositories(names)
                    .build()
                    .map(|client| (id, client))
                    .map_err(setup)
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            app,
            app_login: OnceCell::new(),
            clients,
            deadline: Duration::from_secs(30),
        })
    }

    async fn app_login(&self) -> Result<&str> {
        let login = self
            .app_login
            .get_or_try_init(|| async {
                let app = self.response(self.app.apps().get()).await?;
                app.slug
                    .filter(|slug| !slug.is_empty())
                    .map(|slug| format!("{slug}[bot]"))
                    .ok_or_else(malformed)
            })
            .await?;
        Ok(login)
    }

    fn client(&self, r: &Repo) -> &Octocrab {
        &self.clients[&r.installation_id]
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
                            source.rate_limit_reset.map(|t| {
                                let now = time::OffsetDateTime::now_utc().unix_timestamp().max(0);
                                t.saturating_sub(now as u64)
                            })
                        }))
                    }
                    408 | 409 | 422 | 500.. => Fault::Retry(format!("GitHub HTTP {status}"), after),
                    _ => Fault::Block(format!("GitHub HTTP {status}")),
                }
            })
    }

    async fn get<T: DeserializeOwned>(&self, r: &Repo, path: &str) -> Result<T> {
        self.response(
            self.client(r)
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

    async fn change_draft(&self, r: &Repo, id: &str, draft: bool) -> Result<Value> {
        let mutation = if draft {
            "convertPullRequestToDraft"
        } else {
            "markPullRequestReadyForReview"
        };
        let data: Value = self.response(self.client(r).graphql(&json!({
            "query": format!("mutation($id: ID!) {{ {mutation}(input: {{pullRequestId: $id}}) {{ pullRequest {{ isDraft headRefOid baseRefOid }} }} }}"),
            "variables": {"id": id}
        }))).await?;
        let pr = &data[mutation]["pullRequest"];
        if pr["isDraft"].as_bool().ok_or_else(malformed)? != draft {
            return Err(if draft {
                Fault::Retry("GitHub did not restore the PR to draft".into(), None)
            } else {
                Fault::Changed
            });
        }
        Ok(pr.clone())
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

        if r.required_checks.is_empty() {
            return Ok(Checks::Passed);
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
                    Some("failure" | "cancelled" | "timed_out" | "action_required") => {
                        failed = true
                    }
                    _ => pending = true,
                }
            }
        }
        if let Some(state) = statuses.get(name) {
            found = true;
            match state {
                StatusState::Success => {}
                StatusState::Failure | StatusState::Error => failed = true,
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
    async fn authorize_message(
        &self,
        r: &Repo,
        number: u64,
        message: &mut Message,
    ) -> Result<bool> {
        let login = &message.author;
        if login.is_empty()
            || !login
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        {
            return Ok(false);
        }
        let permission: Value = self
            .get(r, &format!("collaborators/{login}/permission"))
            .await?;
        if !matches!(
            permission["permission"].as_str(),
            Some("write" | "maintain" | "admin")
        ) {
            return Ok(false);
        }
        if let Thread::Inline { parent, review, .. } = message.thread {
            let route = parent
                .map(|id| format!("pulls/comments/{id}"))
                .or_else(|| review.map(|id| format!("pulls/{number}/reviews/{id}")));
            if let Some(route) = route
                && let Ok(parent) = self.get::<Value>(r, &route).await
                && let Some(body) = parent["body"].as_str().filter(|body| !body.is_empty())
            {
                let author = parent["user"]["login"].as_str().unwrap_or("unknown");
                message.parent = Some(format!("{author}: {body}"));
            }
        }
        Ok(true)
    }

    async fn respond_to_message(
        &self,
        r: &Repo,
        number: u64,
        message: &Message,
        reply: Option<&str>,
        actionable: bool,
    ) -> Result<()> {
        if let Some(body) = reply {
            let (route, parent) = match message.thread {
                Thread::Inline { id, parent, .. } => (
                    format!("pulls/{number}/comments"),
                    Some(parent.unwrap_or(id)),
                ),
                Thread::Comment(_) | Thread::Review(_) => {
                    (format!("issues/{number}/comments"), None)
                }
            };
            let login = self.app_login().await?;
            let marker = format!("<!-- looma-reply:{} -->", message.id);
            for page in 1.. {
                let comments: Vec<PublishedComment> = self
                    .get(r, &format!("{route}?per_page=100&page={page}"))
                    .await?;
                if comments.iter().any(|comment| {
                    comment.in_reply_to_id == parent
                        && matches_publication(
                            comment.user.as_ref(),
                            comment.body.as_deref(),
                            login,
                            &marker,
                        )
                }) {
                    break;
                }
                if comments.len() < 100 {
                    let route = match parent {
                        Some(id) => format!("{route}/{id}/replies"),
                        None => route,
                    };
                    let _: Value = self
                        .response(self.client(r).post(
                            format!("/repos/{}/{route}", r.github_repo),
                            Some(&json!({"body":format!("{body}\n\n{marker}")})),
                        ))
                        .await?;
                    break;
                }
            }
        }
        if actionable {
            let route = match message.thread {
                Thread::Comment(id) => format!("issues/comments/{id}/reactions"),
                Thread::Inline { id, .. } => format!("pulls/comments/{id}/reactions"),
                Thread::Review(_) => return Ok(()),
            };
            let result = self
                .response(self.client(r).post::<_, Value>(
                    format!("/repos/{}/{route}", r.github_repo),
                    Some(&json!({"content":"+1"})),
                ))
                .await;
            if let Err(error) = result {
                tracing::debug!(%error, "Could not acknowledge GitHub feedback");
            }
        }
        Ok(())
    }

    async fn git_authorization(&self, r: &Repo) -> Result<String> {
        let token = self.response(self.client(r).installation_token()).await?;
        let auth = base64::engine::general_purpose::STANDARD
            .encode(format!("x-access-token:{}", token.expose_secret()));
        Ok(format!("Authorization: Basic {auth}"))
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
                || current.draft != data.draft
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
            draft: data.draft.ok_or_else(malformed)?,
            mergeable,
            merge_sha,
            checks,
        }))
    }

    async fn publish(
        &self,
        r: &Repo,
        branch: &str,
        known: Option<u64>,
        head: &str,
        title: &str,
        body: &str,
    ) -> Result<Pr> {
        validate_branch(r, branch)?;
        let number = match known {
            Some(number) => Some(number),
            None => self.find(r, branch).await?,
        };
        let number = if let Some(number) = number {
            let existing = self.pull(r, branch, number).await?;
            if existing.state != Some(IssueState::Open)
                || existing.merged != Some(false)
                || existing.draft != Some(true)
                || existing.head.sha != head
            {
                return Err(Fault::Changed);
            }
            if existing.title.as_deref() != Some(title) || existing.body.as_deref() != Some(body) {
                let _: Value = self
                    .response(self.client(r).patch(
                        format!("/repos/{}/pulls/{number}", r.github_repo),
                        Some(&json!({"title":title,"body":body})),
                    ))
                    .await?;
            }
            number
        } else {
            let created: Number = self
                .response(self.client(r).post(
                    format!("/repos/{}/pulls", r.github_repo),
                    Some(&json!({"title":title,"body":body,"head":branch,"base":r.base_branch,"draft":true})),
                ))
                .await?;
            created.number
        };
        let pr = self
            .discover(r, branch, Some(number))
            .await?
            .ok_or_else(malformed)?;
        if pr.head != head || !pr.draft || pr.closed {
            return Err(Fault::Changed);
        }
        Ok(pr)
    }

    async fn set_draft(&self, r: &Repo, branch: &str, pr: &Pr, draft: bool) -> Result<()> {
        let current = self.pull(r, branch, pr.number).await?;
        if current.state != Some(IssueState::Open) || current.merged != Some(false) {
            return Err(Fault::Changed);
        }
        if !draft && (current.head.sha != pr.head || current.base.sha != pr.base) {
            if !current.draft.ok_or_else(malformed)? {
                let id = current.node_id.as_deref().ok_or_else(malformed)?;
                self.change_draft(r, id, true).await?;
            }
            return Err(Fault::Changed);
        }
        if !draft && current.mergeable != Some(true) {
            return Err(Fault::Changed);
        }
        if current.draft == Some(draft) {
            return Ok(());
        }
        let id = current.node_id.as_deref().ok_or_else(malformed)?;
        let result = self.change_draft(r, id, draft).await?;
        if !draft
            && (result["headRefOid"].as_str() != Some(&pr.head)
                || result["baseRefOid"].as_str() != Some(&pr.base))
        {
            self.change_draft(r, id, true).await?;
            return Err(Fault::Changed);
        }
        Ok(())
    }

    async fn submit_review(
        &self,
        r: &Repo,
        branch: &str,
        pr: &Pr,
        marker: &str,
        review: &Review,
    ) -> Result<()> {
        let route = format!("pulls/{}/reviews", pr.number);
        let marker = format!("<!-- looma-review:{marker} -->");
        let login = self.app_login().await?;
        for page in 1.. {
            let reviews: Vec<octocrab::models::pulls::Review> = self
                .get(r, &format!("{route}?per_page=100&page={page}"))
                .await?;
            if reviews.iter().any(|posted| {
                posted.commit_id.as_deref() == Some(&review.head_sha)
                    && matches_publication(
                        posted.user.as_ref(),
                        posted.body.as_deref(),
                        login,
                        &marker,
                    )
            }) {
                return Ok(());
            }
            if reviews.len() < 100 {
                break;
            }
        }
        let mut patches = HashMap::new();
        if !review.findings.is_empty() {
            for page in 1..=30 {
                let files: Vec<DiffEntry> = self
                    .get(
                        r,
                        &format!("pulls/{}/files?per_page=100&page={page}", pr.number),
                    )
                    .await?;
                let count = files.len();
                for file in files {
                    if review
                        .findings
                        .iter()
                        .any(|finding| finding.path == file.filename)
                    {
                        patches.insert(file.filename, file.patch);
                    }
                }
                if count < 100
                    || review
                        .findings
                        .iter()
                        .all(|f| patches.contains_key(&f.path))
                {
                    break;
                }
            }
        }
        let mut body = format!(
            "**Independent review · {:?}**\n\n{}\n\nBase: `{}`",
            review.verdict, review.summary, review.base_sha
        );
        for limitation in &review.limitations {
            let _ = write!(body, "\n\nLimitation: {limitation}");
        }
        let mut comments = Vec::new();
        for f in &review.findings {
            let detail = format!(
                "**{} · {:?} · {}**\n\n{}\n\n{}\n\nRequested change: {}",
                f.id.as_deref().unwrap_or_default(),
                f.severity,
                f.title,
                f.evidence,
                f.impact,
                f.requested_change
            );
            if patches
                .get(&f.path)
                .and_then(Option::as_deref)
                .is_some_and(|patch| includes_lines(patch, f.line_start, f.line_end))
            {
                let mut comment =
                    json!({"path":f.path,"line":f.line_end,"side":"RIGHT","body":detail});
                if f.line_start != f.line_end {
                    comment["start_line"] = json!(f.line_start);
                    comment["start_side"] = json!("RIGHT");
                }
                comments.push(comment);
            } else {
                let _ = write!(
                    body,
                    "\n\n`{}:{}–{}`\n\n{detail}",
                    f.path, f.line_start, f.line_end
                );
            }
        }
        let _ = write!(body, "\n\n{marker}");
        let current = self.pull(r, branch, pr.number).await?;
        if current.head.sha != review.head_sha
            || current.base.sha != review.base_sha
            || current.state != Some(IssueState::Open)
            || current.merged != Some(false)
            || current.draft != Some(true)
        {
            return Err(Fault::Changed);
        }
        // The app publishes new PRs itself. Native verdicts are available on human-authored legacy PRs.
        let event = match (&review.verdict, current.user.as_deref()) {
            (Verdict::Pass, Some(user)) if !user.login.ends_with("[bot]") => ReviewAction::Approve,
            (Verdict::Fail, Some(user)) if !user.login.ends_with("[bot]") => {
                ReviewAction::RequestChanges
            }
            _ => ReviewAction::Comment,
        };
        let _: Value = self.response(self.client(r).post(
            format!("/repos/{}/{route}", r.github_repo),
            Some(&json!({"commit_id":review.head_sha,"event":event,"body":body,"comments":comments})),
        )).await?;
        Ok(())
    }
}

fn includes_lines(patch: &str, start: u32, end: u32) -> bool {
    let mut line = None;
    let mut in_range = false;
    for record in patch.lines() {
        if record.starts_with("@@ ") {
            line = record
                .split_whitespace()
                .nth(2)
                .and_then(|range| range.strip_prefix('+'))
                .and_then(|range| range.split(',').next()?.parse::<u32>().ok());
            in_range = false;
        } else if record.starts_with([' ', '+'])
            && let Some(n) = line
        {
            in_range |= n == start;
            if in_range && n == end {
                return true;
            }
            line = n.checked_add(1);
        }
    }
    false
}

#[cfg(test)]
mod tests;
