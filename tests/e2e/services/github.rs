use super::Server;
use crate::git::git;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const REPO: &str = "offline/project";
const URL: &str = "https://example.invalid/offline/project";
const DATE: &str = "2026-01-08T16:33:12Z";

pub struct Github {
    pub server: Server,
    pub data: Arc<Mutex<Data>>,
}

#[derive(Debug)]
pub struct Data {
    pub remote: PathBuf,
    pub prs: BTreeMap<u64, Value>,
    pub checks: BTreeMap<String, String>,
    pub reviews: Vec<(u64, Value)>,
    pub comments: Vec<(u64, Value)>,
    pub reactions: Vec<Value>,
    pub outbox: Vec<(&'static str, Value)>,
    pub events: Vec<String>,
    pub errors: Vec<String>,
    pub lose_create: bool,
    pub lost_created: Option<u64>,
    pub hold_create: Option<Arc<tokio::sync::Notify>>,
    token: String,
}

impl Github {
    pub async fn start(remote: &Path, token: String) -> Self {
        let data = Arc::new(Mutex::new(Data {
            remote: remote.to_owned(),
            token,
            prs: BTreeMap::new(),
            checks: BTreeMap::new(),
            reviews: vec![],
            comments: vec![],
            reactions: vec![],
            outbox: vec![],
            events: vec![],
            errors: vec![],
            lose_create: false,
            lost_created: None,
            hold_create: None,
        }));
        let server = Server::start(Router::new().fallback(http).with_state(data.clone())).await;
        Self { server, data }
    }
}

async fn http(
    State(data): State<Arc<Mutex<Data>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    let state = data.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut data = state.lock().unwrap();
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let app_auth = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
            .is_some_and(|jwt| jwt.split('.').count() == 3);
        if app_auth && method == Method::GET && uri.path() == "/app" {
            return Ok(json!({
                "id":123,"slug":"looma","node_id":"A123","name":"Looma","owner":author(false),
                "external_url":URL,"html_url":URL,"permissions":{},"events":[]
            }));
        }
        if app_auth
            && uri.path() == "/app/installations/42/access_tokens"
            && method == Method::POST
            && body["repositories"] == json!(["project"])
        {
            return Ok(
                json!({"token":data.token,"expires_at":"2099-01-01T00:00:00Z","permissions":{}}),
            );
        }
        if !auth.eq_ignore_ascii_case(&format!("Bearer {}", data.token))
            && auth != format!("token {}", data.token)
        {
            data.errors.push(format!(
                "unexpected GitHub authorization for {method} {}",
                uri.path()
            ));
            return Err(StatusCode::UNAUTHORIZED);
        }
        data.request(&method, &uri, &body)
    })
    .await
    .unwrap();
    match result {
        Ok(Value::Null) => {
            let held = data.lock().unwrap().hold_create.clone();
            if let Some(held) = held {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(25), held.notified()).await;
            }
            (StatusCode::OK, [("connection", "close")]).into_response()
        }
        Ok(value) => super::json_response(value),
        Err(status) => (
            status,
            super::json_response(json!({"message":"fixture rejected request"})),
        )
            .into_response(),
    }
}

impl Data {
    pub fn current(&self, number: u64) -> Value {
        let mut pr = self.prs[&number].clone();
        let branch = pr["head"]["ref"].as_str().unwrap();
        pr["head"]["sha"] = json!(git(
            &self.remote,
            &["rev-parse", &format!("refs/heads/{branch}")]
        ));
        if pr["state"] == "open" {
            pr["base"]["sha"] = json!(git(&self.remote, &["rev-parse", "refs/heads/main"]));
        }
        pr
    }

    fn request(&mut self, method: &Method, uri: &Uri, body: &Value) -> Result<Value, StatusCode> {
        let route = uri
            .path()
            .strip_prefix("/repos/offline/project/")
            .unwrap_or(uri.path());
        match (
            method.as_str(),
            route.split('/').collect::<Vec<_>>().as_slice(),
        ) {
            ("GET", ["pulls"]) => {
                let url = reqwest::Url::parse(&format!("http://localhost{uri}")).unwrap();
                let branch = url
                    .query_pairs()
                    .find(|(name, _)| name == "head")
                    .map(|(_, v)| v.into_owned());
                Ok(json!(
                    self.prs
                        .values()
                        .filter(|p| branch.as_ref().is_none_or(
                            |b| *b == format!("offline:{}", p["head"]["ref"].as_str().unwrap())
                        ))
                        .collect::<Vec<_>>()
                ))
            }
            ("POST", ["pulls"]) => {
                let number = self.prs.len() as u64 + 1;
                let base = git(&self.remote, &["rev-parse", "refs/heads/main"]);
                assert_eq!(body["base"], "main");
                assert_eq!(body["draft"], true);
                self.prs.insert(number, json!({
                    "id":number,"number":number,"url":URL,"html_url":URL,"node_id":number.to_string(),
                    "draft":true,"merged":false,"mergeable":true,"state":"open","user":author(true),
                    "title":body["title"],"body":body["body"],
                    "head":{"ref":body["head"],"repo":repository()},
                    "base":{"ref":body["base"],"sha":base,"repo":repository()}
                }));
                let pr = self.current(number);
                self.events
                    .push(format!("created PR {number} at {}", pr["head"]["sha"]));
                if std::mem::take(&mut self.lose_create) {
                    self.lost_created = Some(number);
                    return Ok(Value::Null);
                }
                Ok(pr)
            }
            ("GET", ["pulls", n]) => Ok(self.current(number(n))),
            ("PATCH", ["pulls", n]) => {
                let pr = self.prs.get_mut(&number(n)).unwrap();
                pr["title"] = body["title"].clone();
                pr["body"] = body["body"].clone();
                Ok(pr.clone())
            }
            ("GET", ["compare", span]) => {
                let (base, head) = span.split_once("...").unwrap();
                let counts = git(
                    &self.remote,
                    &[
                        "rev-list",
                        "--left-right",
                        "--count",
                        &format!("{base}...{head}"),
                    ],
                );
                let mut counts = counts.split_whitespace();
                let behind: u32 = counts.next().unwrap().parse().unwrap();
                let ahead: u32 = counts.next().unwrap().parse().unwrap();
                let status = match (behind, ahead) {
                    (0, 0) => "identical",
                    (0, _) => "ahead",
                    (_, 0) => "behind",
                    _ => "diverged",
                };
                Ok(json!({"status":status,"behind_by":behind}))
            }
            ("GET", ["commits", head, "check-runs"]) => {
                let runs = self.checks.get(*head).iter().map(|conclusion| json!({
                    "name":"build","head_sha":head,"status":"completed","conclusion":conclusion
                })).collect::<Vec<_>>();
                Ok(json!({"total_count":runs.len(),"check_runs":runs}))
            }
            ("GET", ["commits", _, "statuses"]) => Ok(json!([])),
            ("POST", ["", "graphql"]) => {
                let pr_number = number(body["variables"]["id"].as_str().unwrap());
                let draft = body["query"]
                    .as_str()
                    .unwrap()
                    .contains("convertPullRequestToDraft");
                let mutation = if draft {
                    "convertPullRequestToDraft"
                } else {
                    "markPullRequestReadyForReview"
                };
                self.prs.get_mut(&pr_number).unwrap()["draft"] = json!(draft);
                let pr = self.current(pr_number);
                self.events.push(format!(
                    "PR {pr_number} draft={draft} at {}",
                    pr["head"]["sha"]
                ));
                Ok(
                    json!({"data":{mutation:{"pullRequest":{"isDraft":draft,"headRefOid":pr["head"]["sha"],"baseRefOid":pr["base"]["sha"]}}}}),
                )
            }
            ("GET", ["collaborators", user, "permission"]) => {
                Ok(json!({"permission":if *user=="human" {"write"} else {"read"}}))
            }
            ("GET", ["pulls", n, "files"]) => {
                let pr = self.current(number(n));
                let span = format!(
                    "{}...{}",
                    pr["base"]["sha"].as_str().unwrap(),
                    pr["head"]["sha"].as_str().unwrap()
                );
                let patch = git(
                    &self.remote,
                    &["diff", "--no-color", &span, "--", "feature.txt"],
                );
                let Some((_, hunk)) = patch.split_once("\n@@") else {
                    return Ok(json!([]));
                };
                Ok(
                    json!([{"filename":"feature.txt","status":"added","additions":1,"deletions":0,
                    "changes":1,"contents_url":URL,"patch":format!("@@{hunk}")}]),
                )
            }
            ("GET", ["pulls", n, "reviews"]) => Ok(json!(
                self.reviews
                    .iter()
                    .filter(|(pr, _)| *pr == number(n))
                    .map(|(_, r)| r)
                    .collect::<Vec<_>>()
            )),
            ("POST", ["pulls", n, "reviews"]) => {
                let n = number(n);
                let review = json!({
                    "id":self.reviews.len()+100,"node_id":"R","html_url":URL,"user":author(true),
                    "commit_id":body["commit_id"],"body":body["body"],"state":"COMMENTED","comments":body["comments"]
                });
                assert_eq!(body["event"], "COMMENT");
                self.reviews.push((n, review.clone()));
                let event = self.event("submitted", true, n);
                let mut event = event;
                event["review"] = review.clone();
                self.outbox.push(("pull_request_review", event));
                Ok(review)
            }
            ("GET", ["issues", n, "comments"]) => Ok(json!(
                self.comments
                    .iter()
                    .filter(|(pr, _)| *pr == number(n))
                    .map(|(_, comment)| comment)
                    .collect::<Vec<_>>()
            )),
            ("POST", ["issues", n, "comments"]) => {
                let (event, _) = self.comment(number(n), body["body"].as_str().unwrap(), true);
                let comment = event["comment"].clone();
                self.outbox.push(("issue_comment", event));
                Ok(comment)
            }
            ("POST", ["issues", "comments", id, "reactions"]) => {
                self.reactions
                    .push(json!({"id":number(id),"content":body["content"]}));
                Ok(json!({"id":1}))
            }
            _ => {
                self.errors
                    .push(format!("unhandled GitHub {method} {uri} {body}"));
                Err(StatusCode::NOT_FOUND)
            }
        }
    }

    pub fn event(&self, action: &str, bot: bool, n: u64) -> Value {
        json!({
            "action":action,"repository":repository(),"installation":{"id":42,"node_id":"I42"},
            "sender":author(bot),"number":n,"pull_request":self.current(n)
        })
    }

    pub fn comment(&mut self, number: u64, body: &str, bot: bool) -> (Value, u64) {
        let id = self.comments.len() as u64 + 200;
        let comment = json!({
            "id":id,"node_id":"C","url":URL,"html_url":URL,"issue_url":URL,
            "user":author(bot),"body":body,"created_at":DATE,"updated_at":DATE
        });
        self.comments.push((number, comment.clone()));
        let event = json!({
            "action":"created","repository":repository(),"installation":{"id":42,"node_id":"I42"},
            "sender":author(bot),"comment":comment,
            "issue":{
                "id":number,"node_id":"I","url":URL,"repository_url":URL,"labels_url":URL,
                "comments_url":URL,"events_url":URL,"html_url":URL,"number":number,
                "state":"open","title":"Workflow exercise","user":author(true),"labels":[],"assignees":[],
                "locked":false,"comments":1,"pull_request":{"url":URL,"html_url":URL,"diff_url":URL,"patch_url":URL},
                "created_at":DATE,"updated_at":DATE
            }
        });
        (event, id)
    }

    pub fn ci(&mut self, n: u64, head: &str, conclusion: &str) -> Value {
        self.checks.insert(head.into(), conclusion.into());
        self.events
            .push(format!("CI {conclusion} for PR {n} {head}"));
        let mut event = self.event("completed", true, n);
        event["check_run"] =
            json!({"head_sha":head,"name":"build","status":"completed","conclusion":conclusion});
        event
    }

    pub fn merge(&mut self, n: u64) -> Value {
        let mut pr = self.current(n);
        assert_eq!(pr["draft"], false);
        let head = pr["head"]["sha"].as_str().unwrap().to_owned();
        let base = pr["base"]["sha"].as_str().unwrap();
        let tree = git(&self.remote, &["merge-tree", "--write-tree", base, &head]);
        let merged = git(
            &self.remote,
            &[
                "commit-tree",
                &tree,
                "-p",
                base,
                "-p",
                &head,
                "-m",
                "Human merge",
            ],
        );
        git(
            &self.remote,
            &["update-ref", "refs/heads/main", &merged, base],
        );
        pr["state"] = json!("closed");
        pr["merged"] = json!(true);
        pr["merge_commit_sha"] = json!(merged);
        self.prs.insert(n, pr);
        self.events.push(format!("human merged PR {n}"));
        self.event("closed", false, n)
    }
}

fn number(s: &str) -> u64 {
    s.parse().unwrap()
}

fn repository() -> Value {
    json!({"id":1,"name":"project","url":URL,"full_name":REPO})
}

fn author(bot: bool) -> Value {
    let mut author = if bot {
        json!({"login":"looma[bot]","id":6,"node_id":"U6","type":"Bot","site_admin":false,"gravatar_id":""})
    } else {
        json!({"login":"human","id":5,"node_id":"U5","type":"User","site_admin":false,"gravatar_id":""})
    };
    for field in [
        "avatar_url",
        "url",
        "html_url",
        "followers_url",
        "following_url",
        "gists_url",
        "starred_url",
        "subscriptions_url",
        "organizations_url",
        "repos_url",
        "events_url",
        "received_events_url",
    ] {
        author[field] = json!(URL);
    }
    author
}
