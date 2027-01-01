use crate::{
    agent::{Agent, Role},
    git::job_branch_parts,
};
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    #[serde(default, deserialize_with = "explicit_key")]
    pub key: String,
    pub linear_team_id: String,
    #[serde(default)]
    pub linear_project_id: String,
    pub github_repo: String,
    pub installation_id: u64,
    #[serde(skip)]
    pub clone_url: String,
    #[serde(default = "default_branch")]
    pub base_branch: String,
    pub required_checks: Vec<String>,
    #[serde(default)]
    pub mixins: Vec<String>,
}

fn explicit_key<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let key = String::deserialize(input)?;
    if key.is_empty() {
        return Err(serde::de::Error::custom("empty repository key"));
    }
    Ok(key)
}

fn default_branch() -> String {
    "main".into()
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub service: Service,
    pub linear: LinearConfig,
    pub github: GithubConfig,
    #[serde(default)]
    pub codex: Agent,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub workflow: Limits,
    pub repositories: Vec<Repo>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GithubConfig {
    pub app_id: u64,
    #[serde(default = "default_private_key")]
    pub private_key: PathBuf,
    #[serde(default)]
    pub webhook_secret: String,
}

fn default_private_key() -> PathBuf {
    "/run/secrets/looma-github-app.pem".into()
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    pub socket: PathBuf,
    pub credential: String,
}
impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            socket: "/run/looma/sandboxes/sandboxd.sock".into(),
            credential: "openai".into(),
        }
    }
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Service {
    pub poll_interval_seconds: u64,
    pub listen: SocketAddr,
    pub workspace_root: PathBuf,
    pub database: PathBuf,
    pub max_concurrent_issues: usize,
    pub git_name: String,
    pub git_email: String,
    pub command_timeout_seconds: u64,
}
impl Default for Service {
    fn default() -> Self {
        Self {
            poll_interval_seconds: 30,
            listen: SocketAddr::from(([0, 0, 0, 0], 5661)),
            workspace_root: "/var/lib/looma/git".into(),
            database: "/var/lib/looma/state.sqlite3".into(),
            max_concurrent_issues: 2,
            git_name: "Looma".into(),
            git_email: "looma@localhost".into(),
            command_timeout_seconds: 120,
        }
    }
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    pub max_review_rounds: u32,
    pub max_ci_rework_rounds: u32,
    pub max_transient_retries: u32,
    pub agent_timeout_seconds: u64,
    pub idle_timeout_seconds: u64,
    pub ci_timeout_seconds: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_review_rounds: 5,
            max_ci_rework_rounds: 3,
            max_transient_retries: 3,
            agent_timeout_seconds: 3600,
            idle_timeout_seconds: 600,
            ci_timeout_seconds: 3600,
        }
    }
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinearConfig {
    pub team_states: std::collections::BTreeMap<String, States>,
    pub client_id: String,
    pub client_secret: String,
    pub webhook_secret: String,
    pub todo_state: String,
    pub development_state: String,
    pub review_state: String,
    pub blocked_state: String,
    pub terminal_states: [String; 2],
}

impl Default for LinearConfig {
    fn default() -> Self {
        Self {
            team_states: Default::default(),
            client_id: String::new(),
            client_secret: String::new(),
            webhook_secret: String::new(),
            todo_state: "Todo".into(),
            development_state: "In Progress".into(),
            review_state: "In Review".into(),
            blocked_state: "Blocked".into(),
            terminal_states: ["Done".into(), "Canceled".into()],
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct States {
    pub todo: String,
    pub dev: String,
    pub review: String,
    pub blocked: String,
    pub terminal: [String; 2],
}

impl States {
    pub(crate) fn actionable(&self, state: &str) -> bool {
        state == self.todo || state == self.dev || state == self.review
    }
}

impl LinearConfig {
    pub fn resolve_team(&self, team: &str, pairs: &[(String, String)]) -> anyhow::Result<States> {
        let Some(selected) = self.team_states.get(team) else {
            return self.resolve(pairs);
        };
        let mut used = HashSet::new();
        for id in [
            &selected.todo,
            &selected.dev,
            &selected.review,
            &selected.blocked,
            &selected.terminal[0],
            &selected.terminal[1],
        ] {
            ensure!(
                !id.is_empty()
                    && used.insert(id)
                    && pairs.iter().filter(|(_, found)| found == id).count() == 1,
                "missing or duplicate workflow state for team {team}"
            );
        }
        Ok(selected.clone())
    }

    pub fn validate_team(
        &self,
        team: &str,
        states: &[crate::linear::WorkflowState],
    ) -> anyhow::Result<States> {
        let pairs = states
            .iter()
            .map(|s| (s.name.clone(), s.id.clone()))
            .collect::<Vec<_>>();
        let selected = self.resolve_team(team, &pairs)?;
        if self.team_states.contains_key(team) {
            for (id, kind) in [
                (&selected.todo, "unstarted"),
                (&selected.dev, "started"),
                (&selected.review, "started"),
                (&selected.blocked, "started"),
                (&selected.terminal[0], "completed"),
                (&selected.terminal[1], "canceled"),
            ] {
                ensure!(
                    states.iter().any(|s| s.id == *id && s.kind == kind),
                    "incorrect workflow category for team {team}: expected {kind}"
                );
            }
        }
        Ok(selected)
    }

    pub fn resolve(&self, pairs: &[(String, String)]) -> anyhow::Result<States> {
        let mut used = HashSet::new();
        let mut find = |name: &str| {
            let mut matches = pairs.iter().filter(|(n, _)| n == name);
            let (_, id) = matches
                .next()
                .with_context(|| format!("missing Linear status {name:?}"))?;
            ensure!(
                !id.is_empty() && matches.next().is_none() && used.insert(id),
                "ambiguous or duplicate Linear status {name:?}"
            );
            Ok(id.clone())
        };
        Ok(States {
            todo: find(&self.todo_state)?,
            dev: find(&self.development_state)?,
            review: find(&self.review_state)?,
            blocked: find(&self.blocked_state)?,
            terminal: [
                find(&self.terminal_states[0])?,
                find(&self.terminal_states[1])?,
            ],
        })
    }
}
pub fn hash(value: impl AsRef<[u8]>) -> String {
    Sha256::digest(value)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn absolute(path: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some()
        && path.components().all(|c| {
            matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::RootDir
            )
        })
}
impl Config {
    pub fn destination(&self, team: &str, project: &str) -> Option<&Repo> {
        let mut default = None;
        let mut exact = None;
        for repo in self
            .repositories
            .iter()
            .filter(|r| r.linear_team_id == team)
        {
            let slot = if repo.linear_project_id.is_empty() {
                &mut default
            } else if repo.linear_project_id == project {
                &mut exact
            } else {
                continue;
            };
            if slot.replace(repo).is_some() {
                return None;
            }
        }
        exact.or(default)
    }

    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let mut cfg: Self = toml::from_str(raw).map_err(|error| {
            // Avoid echoed configuration values, which may include secrets.
            let line = error.span().map_or(0, |span| {
                raw.as_bytes()[..span.start]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
                    + 1
            });
            anyhow::anyhow!("invalid TOML configuration at line {line}")
        })?;
        let s = &cfg.service;
        let w = &cfg.workflow;
        ensure!(
            (1..=256).contains(&s.max_concurrent_issues)
                && w.agent_timeout_seconds >= w.idle_timeout_seconds
                && [
                    s.poll_interval_seconds,
                    s.command_timeout_seconds,
                    w.agent_timeout_seconds,
                    w.idle_timeout_seconds,
                    w.ci_timeout_seconds
                ]
                .into_iter()
                .all(|n| (1..=604800).contains(&n))
                && (1..=1000).contains(&w.max_review_rounds)
                && w.max_transient_retries <= 1000
                && w.max_ci_rework_rounds <= 1000,
            "invalid limits"
        );
        ensure!(
            absolute(&s.workspace_root)
                && absolute(&s.database)
                && !s.database.starts_with(&s.workspace_root),
            "invalid workspace or database path"
        );
        ensure!(
            !s.git_name.trim().is_empty()
                && s.git_email.contains('@')
                && absolute(&cfg.sandbox.socket)
                && !cfg.sandbox.credential.trim().is_empty()
                && [Role::Developer, Role::Reviewer].into_iter().all(|role| {
                    let agent = cfg.codex.settings(role);
                    agent.model.as_ref().is_none_or(|model| {
                        !model.starts_with('-')
                            && (1..=128).contains(&model.len())
                            && model.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || b"-_./:".contains(&byte)
                            })
                    }) && agent
                        .reasoning_effort
                        .as_ref()
                        .is_none_or(|effort| !effort.trim().is_empty())
                }),
            "invalid Git identity, state mapping or Codex settings"
        );
        ensure!(
            [&cfg.linear.client_id, &cfg.linear.client_secret]
                .into_iter()
                .all(|v| !v.trim().is_empty() && !v.chars().any(char::is_whitespace)), // test for non-empty and no whitespace
            "Linear OAuth credentials are not specified or malformed"
        );
        ensure!(
            cfg.github.app_id > 0 && absolute(&cfg.github.private_key),
            "expected a GitHub App ID and an absolute private key path"
        );
        ensure!(!cfg.repositories.is_empty(), "no enabled repositories");
        let atom = |value: &str| {
            !value.is_empty()
                && !value.starts_with(['-', '.'])
                && value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        };
        let mut scopes: std::collections::HashMap<_, HashSet<_>> = Default::default();
        let mut keys = HashSet::new();
        for r in &mut cfg.repositories {
            let (_, name) = r
                .github_repo
                .split_once('/')
                .filter(|(owner, repo)| r.installation_id > 0 && atom(owner) && atom(repo))
                .context("expected a GitHub owner/repository and installation ID")?;
            if r.key.is_empty() {
                r.key = name.to_owned();
            }
            let projects = scopes.entry(&r.linear_team_id).or_default();
            ensure!(
                atom(&r.key)
                    && keys.insert(&r.key)
                    && !r.linear_team_id.is_empty()
                    && projects.insert(r.linear_project_id.as_str()),
                "invalid or overlapping repository mapping"
            );
            r.clone_url = format!("https://github.com/{}.git", r.github_repo);
            ensure!(
                r.base_branch.split('/').all(atom)
                    && !r.base_branch.contains("..")
                    && job_branch_parts(&r.base_branch).is_none()
                    && !r.base_branch.ends_with('.')
                    && !r.base_branch.ends_with(".lock"),
                "invalid base branch"
            );
            ensure!(
                r.required_checks.iter().all(|n| !n.trim().is_empty())
                    && r.required_checks.iter().collect::<HashSet<_>>().len()
                        == r.required_checks.len(),
                "require distinct named checks"
            );
        }
        Ok(cfg)
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("could not read configuration {}", path.display()))?;
        let cfg = Self::parse(&raw)
            .with_context(|| format!("loading configuration {}", path.display()))?;
        let config_path = path
            .canonicalize()
            .with_context(|| format!("could not resolve configuration {}", path.display()))?;
        let root = &cfg.service.workspace_root;
        let workspace = root.canonicalize().with_context(|| {
            format!(
                "could not resolve service.workspace_root {}. Create the directory or update the configuration",
                root.display()
            )
        })?;
        ensure!(
            workspace == *root && root.is_dir(),
            "service.workspace_root {} must be a canonical directory",
            root.display()
        );
        let db = &cfg.service.database;
        let db_dir = db
            .parent()
            .context("service.database has no parent directory")?;
        let canonical_db_dir = db_dir.canonicalize().with_context(|| {
            format!(
                "could not resolve parent directory {} for service.database {}",
                db_dir.display(),
                db.display()
            )
        })?;
        ensure!(
            canonical_db_dir == db_dir
                && db_dir.is_dir()
                && !db.is_symlink()
                && (!db.exists() || db.is_file()),
            "invalid service.database path {}",
            db.display()
        );
        ensure!(
            !config_path.starts_with(root),
            "configuration cannot be inside the workspace root"
        );
        Ok(cfg)
    }
}
