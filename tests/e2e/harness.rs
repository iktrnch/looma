use crate::{
    git::git,
    services::{Server, github::Github, linear::Linear, sandbox::Daemon},
};
use hmac::{Hmac, KeyInit, Mac};
use looma::{
    agent::{Codex, Runner, sandbox::Sandbox},
    config::Config,
    engine::Engine,
    git::{Git, github_webhook_router},
    linear::{LinearClient, webhook_router},
    scheduling::Store,
};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    cell::Cell,
    future::{Future, poll_fn},
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
};
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, sync::Arc, time::Duration};
use tempfile::TempDir;
use tokio::{
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub struct Harness {
    controller: Option<Controller>,
    feedback_sent: Cell<usize>,
    pub linear: Linear,
    pub github: Github,
    pub sandbox: Daemon,
    pub cfg: Config,
    store: Store,
    pub observer: sqlx::SqlitePool,
    pub client: reqwest::Client,
    pub tmp: TempDir,
}

struct Controller {
    server: Server,
    stop: CancellationToken,
    task: JoinHandle<()>,
    codex: Arc<Codex>,
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.stop.cancel();
        self.task.abort();
    }
}

impl Harness {
    pub async fn run(
        workers: usize,
        ci_rounds: u32,
        review_rounds: u32,
        scenario: impl AsyncFnOnce(&mut Self),
    ) {
        let mut harness = Self::new(workers, ci_rounds, review_rounds).await;
        let result = {
            let mut scenario = std::pin::pin!(scenario(&mut harness));
            poll_fn(
                |cx| match catch_unwind(AssertUnwindSafe(|| scenario.as_mut().poll(cx))) {
                    Ok(poll) => poll.map(Ok),
                    Err(panic) => std::task::Poll::Ready(Err(panic)),
                },
            )
            .await
        };
        if result.is_err() {
            harness.diagnostics().await;
        }
        harness.stop().await;
        if let Err(panic) = result {
            resume_unwind(panic);
        }
    }

    async fn new(workers: usize, ci_rounds: u32, review_rounds: u32) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("looma-e2e-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = tmp.path();
        for name in ["upstream", "trusted", "sandboxes"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let upstream = root.join("upstream");
        git(&upstream, &["init", "--template=", "-b", "main"]);
        fs::write(upstream.join("initial"), "seed\n").unwrap();
        git(&upstream, &["add", "initial"]);
        git(&upstream, &["commit", "-m", "seed"]);
        git(
            root,
            &["clone", "--bare", "--template=", "upstream", "remote.git"],
        );
        let remote = root.join("remote.git");
        let linear = Linear::start(&Uuid::new_v4().to_string()).await;
        let github = Github::start(&remote, Uuid::new_v4().to_string()).await;
        let sandbox = Daemon::start(root);
        let key = root.join("app.pem");
        fs::write(&key, include_bytes!("../fixtures/github-app-test.pem")).unwrap();
        let launcher = root.join("sbx");
        let fixture = root.join("codex_app_server.py");
        fs::write(&fixture, include_bytes!("../fixtures/codex_app_server.py")).unwrap();
        fs::write(
            &launcher,
            format!(
                "#!/bin/sh\nexec /usr/bin/python3 -I -u '{}' e2e \"$@\"\n",
                fixture.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();

        let mut cfg = Config::parse(include_str!("../../looma.example.toml")).unwrap();
        cfg.service.database = root.join("state.sqlite3");
        cfg.service.workspace_root = root.join("trusted");
        // Keep maintenance outside the webhook observation windows.
        cfg.service.poll_interval_seconds = 300;
        cfg.service.max_concurrent_issues = workers;
        cfg.service.command_timeout_seconds = 10;
        cfg.workflow.agent_timeout_seconds = 50;
        cfg.workflow.idle_timeout_seconds = 45;
        cfg.workflow.ci_timeout_seconds = 120;
        cfg.workflow.max_ci_rework_rounds = ci_rounds;
        cfg.workflow.max_review_rounds = review_rounds;
        cfg.sandbox.socket = sandbox.socket.clone();
        cfg.github.private_key = key;
        cfg.github.webhook_secret = Uuid::new_v4().to_string();
        cfg.linear.webhook_secret = Uuid::new_v4().to_string();
        cfg.linear.client_id = Uuid::new_v4().to_string();
        cfg.linear.client_secret = Uuid::new_v4().to_string();
        let repo = &mut cfg.repositories[0];
        repo.key = "project".into();
        repo.clone_url = remote.display().to_string();
        repo.github_repo = "offline/project".into();
        repo.installation_id = 42;
        repo.linear_team_id = "team".into();
        repo.linear_project_id = "project".into();
        repo.required_checks = vec!["build".into()];
        let mut harness = Self {
            controller: None,
            feedback_sent: Cell::new(0),
            linear,
            github,
            sandbox,
            store: Store::open(&cfg.service.database).await.unwrap(),
            observer: sqlx::SqlitePool::connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&cfg.service.database)
                    .read_only(true),
            )
            .await
            .unwrap(),
            cfg,
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(4))
                .build()
                .unwrap(),
            tmp,
        };
        harness.start().await;
        harness
    }

    async fn start(&mut self) {
        let cfg = &self.cfg;
        let sandbox = Sandbox::new(&cfg.sandbox.socket).unwrap();
        sandbox.check().await.unwrap();
        sandbox
            .check_credential(&cfg.sandbox.credential)
            .await
            .unwrap();
        let uri = self.linear.server.uri();
        let linear = Arc::new(
            LinearClient::with_endpoints(
                cfg.linear.client_id.clone(),
                cfg.linear.client_secret.clone(),
                format!("{uri}/graphql"),
                format!("{uri}/oauth/token"),
            )
            .await
            .unwrap()
            .with_webhook_secret(cfg.linear.webhook_secret.clone())
            .with_session_store(self.store.clone())
            .await
            .unwrap(),
        );
        let project = linear.project("project").await.unwrap();
        assert!(
            project.archived_at.is_none() && project.teams.iter().any(|team| team.id == "team")
        );
        let git = Git::for_local_sandbox(cfg, sandbox.clone(), &self.github.server.0).unwrap();
        let codex = Arc::new(Codex::with_launcher(sandbox, self.tmp.path().join("sbx")));
        let engine = Engine::with_git(
            cfg.clone(),
            self.store.clone(),
            linear.clone(),
            codex.clone(),
            vec![
                cfg.linear.client_secret.clone(),
                cfg.linear.webhook_secret.clone(),
                cfg.github.webhook_secret.clone(),
            ],
            git,
        )
        .await
        .unwrap_or_else(|error| panic!("{error:#}\n{:?}", self.github.data.lock().unwrap().errors));
        let server = Server::start(webhook_router(linear, engine.event_sender()).merge(
            github_webhook_router(
                cfg.github.webhook_secret.clone(),
                cfg.repositories.clone(),
                engine.github_event_sender(),
            ),
        ))
        .await;
        let stop = CancellationToken::new();
        let token = stop.clone();
        let task = tokio::spawn(async move { engine.run(token).await.unwrap() });
        self.controller = Some(Controller {
            server,
            stop,
            task,
            codex,
        });
    }

    async fn stop(&mut self) {
        let mut controller = self.controller.take().unwrap();
        controller.server.1.abort();
        let _ = timeout(Duration::from_secs(5), &mut controller.server.1)
            .await
            .unwrap();
        controller.stop.cancel();
        timeout(Duration::from_secs(10), &mut controller.task)
            .await
            .unwrap()
            .unwrap();
        let sandbox_ids = self.sandbox.data.lock().unwrap().created.clone();
        for id in sandbox_ids {
            timeout(Duration::from_secs(10), controller.codex.close(&id))
                .await
                .unwrap();
        }
    }

    pub async fn restart(&mut self) {
        self.stop().await;
        self.store.close().await;
        self.store = Store::open(&self.cfg.service.database).await.unwrap();
        self.start().await;
    }

    pub fn issue(
        &self,
        id: &str,
        status: &str,
        description: &str,
        developer: &[&str],
        reviewer: &[&str],
    ) {
        self.linear
            .data
            .lock()
            .unwrap()
            .issue(id, status, description);
        fs::write(
            self.tmp.path().join(format!("plan-{id}.json")),
            json!({"developer":developer,"reviewer":reviewer}).to_string(),
        )
        .unwrap();
    }

    pub async fn delegate(&self, issue: &str) {
        let event = self.linear.data.lock().unwrap().issue_event(issue, None);
        self.linear_hook(event).await;
        let event = self.linear.data.lock().unwrap().session_event(issue, None);
        self.linear_hook(event).await;
    }

    pub async fn move_issue(&self, issue: &str, status: &str) {
        let event = self
            .linear
            .data
            .lock()
            .unwrap()
            .issue_event(issue, Some(status));
        self.linear_hook(event).await;
    }

    pub async fn prompt(&self, issue: &str, text: &str, stop: bool) {
        let event = self
            .linear
            .data
            .lock()
            .unwrap()
            .session_event(issue, Some((text, stop)));
        self.linear_hook(event).await;
    }

    pub async fn reply(&self, issue: &str, parent: &str, id: &str, author: &str, text: &str) {
        let event = self
            .linear
            .data
            .lock()
            .unwrap()
            .comment(id, issue, Some(parent), author, text);
        self.linear_hook(event).await;
    }

    async fn linear_hook(&self, mut event: Value) {
        event["webhookTimestamp"] =
            json!(time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000);
        let body = event.to_string();
        let response = self
            .client
            .post(format!("{}/webhooks/linear", self.url()))
            .header("Linear-Delivery", Uuid::new_v4().to_string())
            .header(
                "Linear-Signature",
                signature(&self.cfg.linear.webhook_secret, &body),
            )
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "Linear webhook: {body}");
    }

    pub async fn github_hook(&self, kind: &str, event: &Value) {
        let body = event.to_string();
        let response = self
            .client
            .post(format!("{}/webhooks/github", self.url()))
            .header("X-GitHub-Event", kind)
            .header("X-GitHub-Delivery", &looma::config::hash(&body)[..32])
            .header(
                "X-Hub-Signature-256",
                format!(
                    "sha256={}",
                    signature(&self.cfg.github.webhook_secret, &body)
                ),
            )
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "GitHub webhook {kind}: {body}");
    }

    async fn feedback_events(&self) {
        let events = self.github.data.lock().unwrap().outbox[self.feedback_sent.get()..].to_vec();
        for (kind, event) in events {
            self.github_hook(kind, &event).await;
            self.feedback_sent.set(self.feedback_sent.get() + 1);
        }
    }

    pub async fn ci(&self, pr: u64, head: &str, conclusion: &str) {
        let event = self.github.data.lock().unwrap().ci(pr, head, conclusion);
        self.github_hook("check_run", &event).await;
    }

    pub async fn merge(&self, issue: &str, pr: u64) {
        let event = self.github.data.lock().unwrap().merge(pr);
        self.github_hook("pull_request", &event).await;
        self.wait(issue, "human merge confirmed and sandbox removed", |j| {
            j["phase"] == "Merged" && j["cleaned"] == true && self.status(issue) == "Done"
        })
        .await;
    }

    fn url(&self) -> &str {
        &self.controller.as_ref().unwrap().server.0
    }

    pub fn status(&self, issue: &str) -> String {
        self.linear.data.lock().unwrap().issues[issue]["state"]["id"]
            .as_str()
            .unwrap()
            .into()
    }

    pub fn activity(&self, issue: &str, kind: &str, text: &str) -> bool {
        self.linear.data.lock().unwrap().activities.iter().any(|a| {
            a["agentSessionId"] == format!("session-{issue}")
                && a["content"]["type"] == kind
                && a["content"].to_string().contains(text)
        })
    }

    pub fn trace(&self) -> Vec<Value> {
        fs::read_dir(self.tmp.path().join("sandboxes"))
            .unwrap()
            .flatten()
            .flat_map(|worker| {
                fs::read_to_string(worker.path().join("codex.jsonl"))
                    .unwrap_or_default()
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub fn turns(&self, issue: &str, role: &str) -> Vec<Value> {
        self.trace()
            .into_iter()
            .filter(|t| t["kind"] == "turn/start" && t["issue"] == issue && t["role"] == role)
            .collect()
    }

    pub fn worker(&self, job: &Value) -> PathBuf {
        let state = self.sandbox.data.lock().unwrap();
        let name = state.workers[job["work"]["sandbox"].as_str().unwrap()]["display_name"]
            .as_str()
            .unwrap();
        self.tmp.path().join("sandboxes").join(name)
    }

    pub fn release(&self, job: &Value) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .custom_flags(0o4000)
            .open(self.worker(job).join("release"))
            .unwrap()
            .write_all(b"1")
            .unwrap();
    }

    pub async fn checkpoint(&self, issue: &str) -> Value {
        sqlx::query_scalar::<_, String>("SELECT data FROM checkpoints WHERE issue=?")
            .bind(issue)
            .fetch_optional(&self.observer)
            .await
            .unwrap()
            .map_or(Value::Null, |s| serde_json::from_str(&s).unwrap())
    }

    pub async fn settled_delivery(&self, issue: &str, after: Option<&str>) -> String {
        timeout(Duration::from_secs(17), async {
            let mut poll = tokio::time::interval(Duration::from_millis(35));
            loop {
                poll.tick().await;
                let delivery = sqlx::query_as::<_, (String, String)>(
                    "SELECT id, status FROM Jobs
                     WHERE json_extract(CAST(job AS TEXT), '$.issue')=?
                     ORDER BY rowid DESC LIMIT 1",
                )
                .bind(issue)
                .fetch_optional(&self.observer)
                .await
                .unwrap();
                if let Some((id, status)) = delivery
                    && Some(id.as_str()) != after
                    && status == "Done"
                {
                    return id;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{issue}: expected a settled Apalis delivery after {after:?}"))
    }

    pub async fn wait(
        &self,
        issue: &str,
        expectation: &str,
        seen: impl Fn(&Value) -> bool,
    ) -> Value {
        let deadline = Instant::now() + Duration::from_secs(17);
        loop {
            self.feedback_events().await;
            let job = self.checkpoint(issue).await;
            self.assert_fixture();
            if seen(&job) {
                return job;
            }
            if Instant::now() >= deadline {
                panic!(
                    "{issue}: expected {expectation}, last persisted phase {}",
                    job["phase"]
                );
            }
            sleep(Duration::from_millis(35)).await;
        }
    }

    pub async fn absent(&self, issue: &str, expectation: &str, stays: impl Fn(&Value) -> bool) {
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            self.feedback_events().await;
            let job = self.checkpoint(issue).await;
            self.assert_fixture();
            if !stays(&job) {
                panic!(
                    "{issue}: expected {expectation}, last persisted phase {}",
                    job["phase"]
                );
            }
            if Instant::now() >= deadline {
                return;
            }
            sleep(Duration::from_millis(45)).await;
        }
    }

    fn assert_fixture(&self) {
        for errors in [
            self.linear.data.lock().unwrap().errors.clone(),
            self.github.data.lock().unwrap().errors.clone(),
            self.sandbox.data.lock().unwrap().errors.clone(),
        ] {
            assert!(
                errors.is_empty(),
                "External service fixture failure: {errors:?}"
            );
        }
    }

    async fn diagnostics(&self) {
        let jobs = sqlx::query_scalar::<_, String>("SELECT data FROM checkpoints ORDER BY issue")
            .fetch_all(&self.observer)
            .await
            .unwrap();
        for job in jobs {
            let j: Value = serde_json::from_str(&job).unwrap();
            eprintln!(
                "Checkpoint {}: {}",
                j["issue"]["id"],
                json!({
                    "phase":j["phase"],"reason":j["reason"],"sandbox":j["work"]["sandbox"],
                    "developer":j["session"],"reviewer":j["reviewer_thread"],"attempt":j["attempt"],
                    "pr":j["pr"],"round":j["round"],"ci_rounds":j["ci_rounds"],"pending":j["pending"],
                })
            );
        }
        let queue = sqlx::query_scalar::<_,String>(
            "SELECT json_object('id',id,'issue',json_extract(CAST(job AS TEXT),'$.issue'),'status',status,'attempts',attempts,'max_attempts',max_attempts,'result',last_result) FROM Jobs ORDER BY rowid DESC LIMIT 12"
        ).fetch_all(&self.observer).await;
        let linear = self.linear.data.lock().unwrap();
        let github = self.github.data.lock().unwrap();
        let sandbox = self.sandbox.data.lock().unwrap();
        let tail = |events: &[String]| events.iter().rev().take(12).cloned().collect::<Vec<_>>();
        eprintln!(
            "Apalis deliveries {queue:?}\nLinear transitions {:?}, comments {}, recent activities {:?}\nGitHub writes {:?}, {} comments, {} reviews\nSandboxes {:?}, lifecycle {:?}\nFixture request errors: {:?} {:?} {:?}",
            tail(&linear.events),
            linear.comments.len(),
            linear.activities.iter().rev().take(8).collect::<Vec<_>>(),
            tail(&github.events),
            github.comments.len(),
            github.reviews.len(),
            sandbox.workers,
            tail(&sandbox.events),
            linear.errors,
            github.errors,
            sandbox.errors
        );
        for entry in self.trace().into_iter().rev().take(12) {
            eprintln!(
                "Codex {} thread={} turn={} choice={}",
                entry["kind"], entry["thread"], entry["turn"], entry["choice"]
            );
        }
    }
}

fn signature(secret: &str, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}
