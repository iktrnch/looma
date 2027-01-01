use super::*;
use crate::{
    agent::sandbox::Sandbox,
    config::{Config, Repo, SandboxConfig, Service, hash},
    git::{Git, onboarding},
    linear::LinearClient,
    scheduling::Store,
};

#[derive(Default, Serialize)]
struct Report {
    checks: Vec<Check>,
}
#[derive(Serialize)]
struct Check {
    name: String,
    passed: Option<bool>,
    required: bool,
    remedy: String,
}

impl Report {
    fn record(&mut self, name: impl Into<String>, passed: bool, remedy: impl Into<String>) {
        self.checks.push(Check {
            name: name.into(),
            passed: Some(passed),
            required: true,
            remedy: if passed { String::new() } else { remedy.into() },
        });
    }
    fn pending(&mut self, name: &str, remedy: &str) {
        self.checks.push(Check {
            name: name.into(),
            passed: None,
            required: false,
            remedy: remedy.into(),
        });
    }
    fn ready(&self) -> bool {
        !self.checks.is_empty()
            && self
                .checks
                .iter()
                .all(|c| !c.required || c.passed == Some(true))
    }
}

pub(super) fn staged(setup: &Installation) -> Result<(mappings::Draft, String), ApiError> {
    let rows = setup
        .read::<Vec<mappings::Mapping>>("mappings.json")
        .map_err(|_| storage_error())?
        .unwrap_or_default();
    let draft = mappings::resolve(setup, &rows)?;
    let settings = fs::read(setup.directory.join("settings.toml")).map_err(|_| storage_error())?;
    let key = fs::read(setup.directory.join("github-app.pem")).map_err(|_| storage_error())?;
    if settings != draft.settings.as_bytes() || key != draft.key.as_bytes() {
        return Err(invalid("Connections changed. Save the mappings again."));
    }
    let fingerprint = hash(
        serde_json::to_vec(&(
            &draft.settings,
            &draft.key,
            &draft.actor,
            &draft.workspace,
            setup.base()?,
        ))
        .map_err(|_| storage_error())?,
    );
    Ok((draft, fingerprint))
}

async fn database(path: &Path) -> Result<()> {
    ensure!(!present(path)?, "existing database");
    let tmp = tempfile::tempdir_in(path.parent().context("missing database directory")?)?;
    let store = Store::open(&tmp.path().join("test.sqlite3")).await?;
    store.deployment().await?;
    store.close().await;
    tmp.close()?;
    Ok(())
}

async fn linear_mapping(client: &LinearClient, cfg: &Config, repo: &Repo) -> Result<()> {
    let states = client.workflow_states(&repo.linear_team_id).await?;
    let pairs: Vec<_> = states.into_iter().map(|s| (s.name, s.id)).collect();
    cfg.linear.resolve(&pairs)?;
    if !repo.linear_project_id.is_empty() {
        let project = client.project(&repo.linear_project_id).await?;
        ensure!(
            project.id == repo.linear_project_id
                && project.archived_at.is_none()
                && project.teams.iter().any(|t| t.id == repo.linear_team_id),
            "invalid project"
        );
    }
    Ok(())
}

async fn providers(report: &mut Report, cfg: &Config, draft: &mappings::Draft, sandbox: &Sandbox) {
    let linear = LinearClient::new(
        cfg.linear.client_id.clone(),
        cfg.linear.client_secret.clone(),
    )
    .await
    .ok()
    .filter(|c| {
        c.identity().user_id == draft.actor && c.identity().organization_id == draft.workspace
    });
    report.record(
        "Linear app",
        linear.is_some(),
        "Reconnect the active Linear app and check client credentials and scopes.",
    );
    let granted = onboarding::discover(
        cfg.github.app_id,
        draft.key.as_bytes(),
        "https://api.github.com",
    )
    .await;
    report.record(
        "GitHub App permissions",
        granted.is_ok(),
        "Check the app key, required events and read/write grants. Refresh installations.",
    );
    let webhook = onboarding::webhook(
        cfg.github.app_id,
        draft.key.as_bytes(),
        "https://api.github.com",
        &format!("{}/webhooks/github", draft.base),
    )
    .await;
    report.record(
        "GitHub webhook URL and TLS",
        webhook.is_ok(),
        "Check the GitHub App webhook URL, JSON encoding and TLS verification.",
    );
    report.pending("GitHub webhook enabled state","Confirm Active in app settings. The configuration API does not report it. Subscriptions are checked with app permissions.");
    let git = Git::for_sandbox(cfg, sandbox.clone());
    for r in &cfg.repositories {
        let valid = match &linear {
            Some(c) => linear_mapping(c, cfg, r).await.is_ok(),
            None => false,
        };
        report.record(format!("Linear mapping for {}",r.github_repo),valid,"Check the team, active project and required workflow states. Reconnect Linear and save mappings.");
        let access = granted.as_ref().is_ok_and(|(_, repos)| {
            repos.iter().any(|g| {
                g.installation_id == r.installation_id
                    && g.full_name == r.github_repo
                    && g.default_branch == r.base_branch
            })
        });
        let remote = match &git {
            Ok(g) if access => g.doctor(r).await.is_ok(),
            _ => false,
        };
        report.record(format!("GitHub {}/{}",r.github_repo,r.base_branch),remote,"Approve the installation permissions, verify branch access, refresh GitHub and save mappings.");
    }
}

#[derive(Deserialize)]
pub(super) struct Options {
    live_model: bool,
}

const PROBE: &str = "probe.json";

async fn cleanup(sandbox: &Sandbox, name: &str, id: &str) -> Result<()> {
    if let Some(info) = sandbox.inspect(id).await? {
        ensure!(
            info.display_name.as_deref() == Some(name),
            "unexpected sandbox"
        );
        sandbox.delete(id).await?;
        ensure!(sandbox.inspect(id).await?.is_none(), "sandbox remains");
    }
    Ok(())
}

async fn probe(
    setup: &Installation,
    sandbox: &Sandbox,
    credential: &str,
    live: bool,
    report: &mut Report,
) -> Result<()> {
    // Keep the random name across disconnects so retry can dispose of an interrupted probe.
    if let Some((name, id)) = setup.read::<(String, Option<String>)>(PROBE)? {
        ensure!(
            name.strip_prefix("looma-setup-")
                .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok()),
            "invalid probe identity"
        );
        if let Some(id) = id {
            cleanup(sandbox, &name, &id).await?;
        } else if let Some(info) = sandbox.named(&name).await? {
            cleanup(sandbox, &name, &info.id).await?;
        }
    }
    let name = format!("looma-setup-{}", uuid::Uuid::new_v4());
    setup.save(PROBE, &(&name, None::<String>))?;
    let id = match sandbox.find_or_create(&name, &[], credential).await {
        Ok(id) => id,
        Err(error) => {
            if let Some(info) = sandbox.named(&name).await? {
                cleanup(sandbox, &name, &info.id).await?;
            }
            return Err(error.into());
        }
    };
    let run = async {
        setup.save(PROBE, &(&name, Some(&id)))?;
        sandbox.worker_state(&id, &name, true, false).await?;
        report.record("Sandbox provisioning", true, "");
        let result = sandbox
            .exec(&id, &["codex".into(), "--version".into()], None)
            .await?;
        report.record(
            "Codex executable",
            result.exit_code == 0,
            "Verify the Codex kit installation.",
        );
        ensure!(result.exit_code == 0, "Codex unavailable");
        if live {
            let command = [
                "timeout",
                "-k",
                "5",
                "60",
                "codex",
                "exec",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "--ephemeral",
                "Reply with OK only.",
            ]
            .map(String::from);
            let passed = tokio::time::timeout(
                std::time::Duration::from_secs(90),
                sandbox.exec(&id, &command, None),
            )
            .await
            .is_ok_and(|r| r.is_ok_and(|r| r.exit_code == 0));
            report.record(
                "Model authentication and request",
                passed,
                "Check the OpenAI credential, quota and network policy, then authorize a retry.",
            );
            ensure!(passed, "model smoke failed");
        }
        Ok(())
    }
    .await;
    cleanup(sandbox, &name, &id).await?;
    fs::remove_file(setup.directory.join(PROBE))?;
    run
}

pub(super) async fn run(
    State(setup): State<Installation>,
    Json(options): Json<Option<Options>>,
) -> ApiResult {
    let live = options.is_some_and(|o| o.live_model);
    *setup.validated.lock().await = None;
    let mut report = Report::default();
    let draft = staged(&setup).ok();
    let cfg = draft
        .as_ref()
        .and_then(|(draft, _)| Config::parse(&draft.settings).ok());
    report.record(
        "Configuration",
        cfg.is_some() && Config::load(&setup.directory.join("settings.toml")).is_ok(),
        "Check the workspace and state directories. Save repository mappings again.",
    );
    let db = Service::default().database;
    report.record("SQLite migrations",database(&db).await.is_ok(),format!("Check free space and write access at {}. Restore the setup marker if there is existing state.",db.display()));
    let settings = SandboxConfig::default();
    let sandbox = Sandbox::new(&settings.socket)
        .map_err(|_| invalid("Cannot initialize the Sandboxes client."))?;
    let daemon = sandbox.check().await.is_ok();
    report.record(
        "Docker Sandboxes API",
        daemon,
        format!(
            "Start sbx v0.57.0 and check the mount and permissions for {}.",
            settings.socket.display()
        ),
    );
    let credential = sandbox.resolve_credential(&settings.credential).await;
    report.record("OpenAI credential",credential.is_ok(),"Configure exactly one global OpenAI credential with sbx secret set openai --oauth or sbx secret set openai.");
    if let (Some((draft, _)), Some(cfg)) = (&draft, &cfg) {
        providers(&mut report, cfg, draft, &sandbox).await;
    } else {
        for name in [
            "Linear app",
            "Linear mappings",
            "GitHub App permissions",
            "Repository access",
        ] {
            report.record(
                name,
                false,
                "Save valid settings before checking provider access.",
            );
        }
    }
    let disposable = match credential {
        Ok(id) if daemon => probe(&setup, &sandbox, &id, live, &mut report)
            .await
            .is_ok(),
        _ => false,
    };
    let name = setup
        .read::<(String, Option<String>)>(PROBE)
        .ok()
        .flatten()
        .map(|(name, _)| format!(" Inspect {name} with sbx before retrying."))
        .unwrap_or_default();
    report.record(
        "Disposable Codex sandbox and cleanup",
        disposable,
        format!("Check KVM, kit access, daemon and credential. Retry to clean up.{name}"),
    );
    if !report
        .checks
        .iter()
        .any(|c| c.name == "Sandbox provisioning")
    {
        report.record(
            "Sandbox provisioning",
            false,
            "Check kit access, KVM and the daemon.",
        );
    }
    if !report.checks.iter().any(|c| c.name == "Codex executable") {
        report.pending(
            "Codex executable",
            "Not tested because sandbox provisioning failed.",
        );
    }
    if !report
        .checks
        .iter()
        .any(|c| c.name == "Model authentication and request")
    {
        report.pending(
            "Model authentication and request",
            if live {
                "Not tested because prerequisites failed."
            } else {
                "Not tested. Authorize the optional smoke test to consume model allowance."
            },
        );
    }
    report.pending("Linear webhook configuration","Not verified through the app credential. Check the displayed URL, enabled state and Issue, Comment and AgentSessionEvent subscriptions in Linear settings.");
    report.pending(
        "Signed webhook delivery",
        "Pending operations mode. Trigger signed deliveries from both providers after restart.",
    );
    let ready = report.ready();
    if ready {
        *setup.validated.lock().await = draft.map(|(_, fingerprint)| fingerprint);
    }
    Ok(Json(json!({"ready":ready,"checks":report.checks})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn migrations_leave_original_state_untouched_and_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.sqlite3");
        database(&path).await.unwrap();
        assert!(!path.exists());
        fs::write(&path, b"existing").unwrap();
        assert!(database(&path).await.is_err());
        assert_eq!(fs::read(path).unwrap(), b"existing");
        let mut report = Report::default();
        assert!(!report.ready());
        report.record("first", true, "");
        assert!(report.ready());
        report.pending("model", "Not tested");
        assert!(report.ready());
        assert!(report.checks.last().unwrap().passed.is_none());
        report.record("second", false, "retry");
        assert!(!report.ready());
    }

    #[tokio::test]
    async fn rejects_stale_configuration() {
        let tmp = tempfile::tempdir().unwrap();
        let setup = mappings::tests::fixture(tmp.path());
        assert!(staged(&setup).is_err());
        let rows = serde_json::from_value(
            json!([{"team":"team","project":"","repository":"org/repo","checks":[]}]),
        )
        .unwrap();
        let _ = mappings::save(State(setup.clone()), Json(rows))
            .await
            .unwrap();
        assert!(staged(&setup).is_ok());
        setup.write("github-app.pem", b"other").unwrap();
        assert!(staged(&setup).is_err());
    }

    #[tokio::test]
    async fn disposable_probe_deletes_only_its_worker_even_on_command_failure() {
        for (exit, live) in [(1, false), (0, false), (1, true), (0, true)] {
            let tmp = tempfile::tempdir().unwrap();
            let setup = Installation::open(tmp.path().join("private")).unwrap();
            let path = tmp.path().join("socket");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let worker = Arc::new(Mutex::new(None::<String>));
            let app = Router::new()
                .route(
                    "/v0/sandboxes",
                    get(|| async { Json(json!({"sandboxes":[]})) }).post(
                        |State(worker): State<Arc<Mutex<Option<String>>>>,
                         Json(input): Json<Value>| async move {
                            let name = input["display_name"].as_str().unwrap().to_owned();
                            *worker.lock().unwrap() = Some(name.clone());
                            Json(json!({"display_name":name,"id":"id","status":"running"}))
                        },
                    ),
                )
                .route(
                    "/v0/sandboxes/id",
                    get(
                        |State(worker): State<Arc<Mutex<Option<String>>>>| async move {
                            let name = worker
                                .lock()
                                .unwrap()
                                .clone()
                                .ok_or(StatusCode::NOT_FOUND)?;
                            Ok::<_, StatusCode>(Json(
                                json!({"id":"id","display_name":name,"status":"running"}),
                            ))
                        },
                    )
                    .delete(
                        |State(worker): State<Arc<Mutex<Option<String>>>>| async move {
                            *worker.lock().unwrap() = None;
                            StatusCode::NO_CONTENT
                        },
                    ),
                )
                .route(
                    "/v0/sandboxes/id/exec",
                    post(move |Json(input): Json<Value>| async move {
                        let model=input["cmd"][0]=="timeout";
                        if model {assert!(input["cmd"].as_array().unwrap().iter().any(|s|s=="--ephemeral"));}
                        else {assert_eq!(input["cmd"],json!(["codex","--version"]));}
                        Json(json!({"stdout":"","stderr":"","incomplete":false,"exit_code":if model{exit}else if live{0}else{exit}}))
                    }),
                )
                .with_state(worker.clone());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let sandbox = Sandbox::new(&path).unwrap();
            assert_eq!(
                probe(&setup, &sandbox, "fixture", live, &mut Report::default())
                    .await
                    .is_ok(),
                exit == 0
            );
            assert!(worker.lock().unwrap().is_none());
            assert!(!setup.directory.join(PROBE).exists());
            *worker.lock().unwrap() = Some("unrelated".into());
            assert!(cleanup(&sandbox, "other", "id").await.is_err());
            assert_eq!(worker.lock().unwrap().as_deref(), Some("unrelated"));
            server.abort();
        }
    }
}
