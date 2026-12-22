use crate::config::Repo;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use octocrab::models::webhook_events::{
    WebhookEvent, WebhookEventPayload,
    payload::{
        CheckRunWebhookEventAction, CheckSuiteWebhookEventAction, IssueCommentWebhookEventAction,
        PullRequestReviewCommentWebhookEventAction, PullRequestReviewWebhookEventAction,
        PullRequestWebhookEventAction,
    },
    verify_signature,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) enum Thread {
    Comment(u64),
    Inline {
        id: u64,
        parent: Option<u64>,
        review: Option<u64>,
    },
    Review(u64),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Message {
    #[serde(skip)]
    pub authorized: bool,
    pub id: String,
    pub thread: Thread,
    pub author: String,
    pub body: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub diff_hunk: Option<String>,
    pub parent: Option<String>,
}

#[derive(Debug)]
pub struct GithubNotification {
    pub(crate) repository: String,
    pub(crate) event: Event,
}

#[derive(Debug)]
pub(crate) enum Event {
    Pull(u64),
    Checks(String),
    Discussion(u64, Box<Message>),
}

fn classify(event: WebhookEvent) -> Option<Event> {
    let message =
        |number, thread: Thread, author: &octocrab::models::Author, body: Option<String>| {
            let sender = event.sender.as_ref()?;
            if sender.id != author.id || author.r#type != "User" || author.login.ends_with("[bot]")
            {
                return None;
            }
            let body = body.filter(|body| !body.trim().is_empty())?;
            let id = match thread {
                Thread::Comment(id) => format!("comment-{id}"),
                Thread::Inline { id, .. } => format!("inline-{id}"),
                Thread::Review(id) => format!("review-{id}"),
            };
            Some((
                number,
                Box::new(Message {
                    authorized: false,
                    id,
                    thread,
                    author: author.login.clone(),
                    body,
                    path: None,
                    line: None,
                    diff_hunk: None,
                    parent: None,
                }),
            ))
        };
    match event.specific {
        WebhookEventPayload::IssueComment(p)
            if p.issue.pull_request.is_some()
                && matches!(p.action, IssueCommentWebhookEventAction::Created) =>
        {
            let (pr, msg) = message(
                p.issue.number,
                Thread::Comment(p.comment.id.0),
                &p.comment.user,
                p.comment.body,
            )?;
            Some(Event::Discussion(pr, msg))
        }
        WebhookEventPayload::PullRequestReviewComment(p)
            if matches!(
                p.action,
                PullRequestReviewCommentWebhookEventAction::Created
            ) =>
        {
            let c = p.comment;
            let (pr, mut msg) = message(
                p.pull_request.number,
                Thread::Inline {
                    id: c.id.0,
                    parent: c.in_reply_to_id.map(|id| id.0),
                    review: c.pull_request_review_id.map(|id| id.0),
                },
                c.user.as_ref()?,
                Some(c.body),
            )?;
            msg.path = Some(c.path);
            msg.line = c.line.or(c.original_line);
            msg.diff_hunk = Some(c.diff_hunk);
            Some(Event::Discussion(pr, msg))
        }
        WebhookEventPayload::PullRequestReview(p)
            if matches!(p.action, PullRequestReviewWebhookEventAction::Submitted) =>
        {
            let (pr, msg) = message(
                p.pull_request.number,
                Thread::Review(p.review.id.0),
                p.review.user.as_ref()?,
                p.review.body,
            )?;
            Some(Event::Discussion(pr, msg))
        }
        WebhookEventPayload::PullRequest(p)
            if matches!(
                p.action,
                PullRequestWebhookEventAction::Synchronize | PullRequestWebhookEventAction::Closed
            ) =>
        {
            Some(Event::Pull(p.pull_request.number))
        }
        WebhookEventPayload::CheckRun(p)
            if matches!(p.action, CheckRunWebhookEventAction::Completed) =>
        {
            Some(Event::Checks(p.check_run["head_sha"].as_str()?.to_owned()))
        }
        WebhookEventPayload::CheckSuite(p)
            if matches!(p.action, CheckSuiteWebhookEventAction::Completed) =>
        {
            Some(Event::Checks(
                p.check_suite["head_sha"].as_str()?.to_owned(),
            ))
        }
        WebhookEventPayload::Status(p) => Some(Event::Checks(p.sha)),
        _ => None,
    }
}

#[derive(Clone)]
struct Hook {
    secret: std::sync::Arc<str>,
    repos: std::sync::Arc<[Repo]>,
    events: tokio::sync::mpsc::Sender<GithubNotification>,
}

pub fn github_webhook_router(
    secret: String,
    repos: Vec<Repo>,
    events: tokio::sync::mpsc::Sender<GithubNotification>,
) -> Router {
    Router::new()
        .route("/webhooks/github", post(delivery))
        .with_state(Hook {
            secret: secret.into(),
            repos: repos.into(),
            events,
        })
}

async fn delivery(State(hook): State<Hook>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let header = |name| {
        headers
            .get(name)
            .and_then(|h| h.to_str().ok())
            .unwrap_or_default()
    };
    if hook.secret.is_empty()
        || verify_signature(header("x-hub-signature-256"), hook.secret.as_bytes(), &body).is_err()
    {
        return StatusCode::NOT_FOUND;
    }
    let kind = header("x-github-event");
    if !matches!(
        kind,
        "issue_comment"
            | "pull_request_review_comment"
            | "pull_request_review"
            | "pull_request"
            | "check_run"
            | "check_suite"
            | "status"
    ) {
        return StatusCode::OK;
    }
    let Ok(payload) = WebhookEvent::try_from_header_and_body(kind, &body) else {
        return StatusCode::BAD_REQUEST;
    };
    let Some(repository) = payload
        .repository
        .as_ref()
        .and_then(|r| r.full_name.as_deref())
    else {
        return StatusCode::OK;
    };
    let install = payload.installation.as_ref().map(|install| install.id().0);
    if !hook.repos.iter().any(|r| {
        Some(r.installation_id) == install && r.github_repo.eq_ignore_ascii_case(repository)
    }) {
        return StatusCode::OK;
    }
    let repository = repository.to_owned();
    if let Some(event) = classify(payload)
        && hook
            .events
            .try_send(GithubNotification { repository, event })
            .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    StatusCode::OK
}

#[cfg(test)]
mod tests;
