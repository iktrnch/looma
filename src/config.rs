use crate::domain::*;
use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fmt, fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub service: Service,
    pub linear: LinearConfig,
    pub github: Key,
    #[serde(default)]
    pub codex: Agent,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub workflow: Limits,
    pub repositories: Vec<Repo>,
    #[serde(skip)]
    pub digest: String,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub token: String,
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
    pub workspace_root: PathBuf,
    pub database: PathBuf,
    pub max_concurrent_issues: usize,
    pub git_name: String,
    pub git_email: String,
    pub min_free_mb: u64,
    pub command_timeout_seconds: u64,
}
impl Default for Service {
    fn default() -> Self {
        Self {
            poll_interval_seconds: 30,
            workspace_root: "/var/lib/looma/git".into(),
            database: "/var/lib/looma/state.sqlite3".into(),
            max_concurrent_issues: 2,
            git_name: "Looma".into(),
            git_email: "looma@localhost".into(),
            min_free_mb: 2048,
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
    pub lease_seconds: u64,
    pub agent_timeout_seconds: u64,
    pub idle_timeout_seconds: u64,
    pub max_retry_backoff_seconds: u64,
    pub ci_timeout_seconds: u64,
    pub auto_merge: bool,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_review_rounds: 5,
            max_ci_rework_rounds: 3,
            max_transient_retries: 3,
            lease_seconds: 120,
            agent_timeout_seconds: 3600,
            idle_timeout_seconds: 600,
            max_retry_backoff_seconds: 300,
            ci_timeout_seconds: 3600,
            auto_merge: false,
        }
    }
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinearConfig {
    pub client_id: String,
    pub client_secret: String,
    pub todo_state: String,
    pub development_state: String,
    pub review_state: String,
    pub blocked_state: String,
    pub terminal_states: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct States {
    pub todo: String,
    pub dev: String,
    pub review: String,
    pub blocked: String,
    pub terminal: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusCategory {
    Unstarted,
    Started,
    Completed,
    Canceled,
}

impl fmt::Display for StatusCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unstarted => "Unstarted",
            Self::Started => "Started",
            Self::Completed => "Completed",
            Self::Canceled => "Canceled",
        })
    }
}

#[derive(Debug)]
pub struct MissingStatus {
    pub name: String,
    pub category: StatusCategory,
}

#[derive(Debug, thiserror::Error)]
#[error("missing Linear statuses {}", .0.iter().map(|status| format!("{:?}", status.name)).collect::<Vec<_>>().join(", "))]
pub struct MissingStatuses(pub Vec<MissingStatus>);

impl LinearConfig {
    fn configured_statuses(&self) -> impl Iterator<Item = (&str, StatusCategory)> {
        use StatusCategory::*;
        [
            (&self.todo_state, Unstarted),
            (&self.development_state, Started),
            (&self.review_state, Started),
            (&self.blocked_state, Started),
        ]
        .into_iter()
        .chain(
            self.terminal_states
                .iter()
                .enumerate()
                .map(|(index, name)| (name, if index == 0 { Completed } else { Canceled })),
        )
        .map(|(name, category)| (name.as_str(), category))
    }

    pub fn resolve(&self, pairs: &[(String, String)]) -> anyhow::Result<States> {
        let mut configured_names = HashSet::new();
        let mut used_ids = HashSet::new();
        let mut ids = HashMap::new();
        let mut missing = Vec::new();
        for (name, category) in self.configured_statuses() {
            ensure!(
                !name.trim().is_empty() && configured_names.insert(name.to_ascii_lowercase()),
                "empty or duplicate configured Linear status {name:?}"
            );
            let mut matches = pairs.iter().filter(|(n, _)| n == name);
            let Some((_, id)) = matches.next() else {
                if let Some((similar, _)) = pairs.iter().find(|(n, _)| n.eq_ignore_ascii_case(name))
                {
                    bail!(
                        "Linear status {name:?} has different casing from {similar:?} in this team"
                    );
                }
                missing.push(MissingStatus {
                    name: name.to_owned(),
                    category,
                });
                continue;
            };
            ensure!(
                !id.is_empty() && matches.next().is_none() && used_ids.insert(id),
                "ambiguous Linear state {name:?}"
            );
            ids.insert(name, id);
        }
        if !missing.is_empty() {
            return Err(MissingStatuses(missing).into());
        }
        let lookup = |name: &String| ids[name.as_str()].clone();
        Ok(States {
            todo: lookup(&self.todo_state),
            dev: lookup(&self.development_state),
            review: lookup(&self.review_state),
            blocked: lookup(&self.blocked_state),
            terminal: self.terminal_states.iter().map(lookup).collect(),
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
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let mut cfg: Self = toml::from_str(raw).map_err(|error| {
            // TOML diagnostics can include the source line or a rejected value.
            if let Some(prefix) = error.span().and_then(|span| raw.get(..span.start)) {
                let line = prefix.bytes().filter(|&c| c == b'\n').count() + 1;
                let column = prefix
                    .rsplit('\n')
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .count()
                    + 1;
                anyhow::anyhow!("invalid TOML configuration at line {line}, column {column}")
            } else {
                anyhow::anyhow!("invalid TOML configuration")
            }
        })?;
        let s = &cfg.service;
        let w = &cfg.workflow;
        ensure!(!w.auto_merge, "auto_merge is prohibited");
        ensure!(
            (1..=256).contains(&s.max_concurrent_issues)
                && w.lease_seconds >= 3
                && w.agent_timeout_seconds >= w.idle_timeout_seconds
                && [
                    s.poll_interval_seconds,
                    s.command_timeout_seconds,
                    w.lease_seconds,
                    w.agent_timeout_seconds,
                    w.idle_timeout_seconds,
                    w.max_retry_backoff_seconds,
                    w.ci_timeout_seconds
                ]
                .into_iter()
                .all(|n| (1..=604800).contains(&n))
                && (1..=1000).contains(&w.max_review_rounds)
                && w.max_transient_retries <= 1000
                && w.max_ci_rework_rounds <= 1000
                && s.min_free_mb > 0,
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
                && cfg.linear.terminal_states.len() == 2
                && absolute(&cfg.sandbox.socket)
                && !cfg.sandbox.credential.trim().is_empty()
                && cfg
                    .codex
                    .model
                    .as_ref()
                    .is_none_or(|m| !m.is_empty() && !m.starts_with('-')),
            "invalid Git identity, state mapping or Codex settings"
        );
        ensure!(
            [
                &cfg.linear.client_id,
                &cfg.linear.client_secret,
                &cfg.github.token
            ]
            .into_iter()
            .all(|v| !v.trim().is_empty() && !v.chars().any(char::is_whitespace)),
            "Linear OAuth and GitHub credentials are required"
        );
        ensure!(!cfg.repositories.is_empty(), "no enabled repositories");
        let mut keys = HashSet::new();
        let mut scopes = HashSet::new();
        let mut teams = HashSet::new();
        let mut all_team = HashSet::new();
        for r in &mut cfg.repositories {
            let atom = |v: &str| {
                !v.is_empty()
                    && !v.starts_with(['-', '.'])
                    && v.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            };
            ensure!(
                atom(&r.key)
                    && keys.insert(&r.key)
                    && !r.linear_team_id.is_empty()
                    && scopes.insert((&r.linear_team_id, &r.linear_project_id)),
                "invalid or duplicate repository mapping"
            );
            ensure!(
                r.github_repo
                    .split_once('/')
                    .is_some_and(|(a, b)| atom(a) && atom(b)),
                "expected a GitHub owner/repository"
            );
            ensure!(
                !all_team.contains(&r.linear_team_id)
                    && (!r.linear_project_id.is_empty() || !teams.contains(&r.linear_team_id)),
                "team-wide mapping overlaps another repository"
            );
            teams.insert(r.linear_team_id.clone());
            if r.linear_project_id.is_empty() {
                all_team.insert(r.linear_team_id.clone());
            }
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
                !r.required_checks.is_empty()
                    && r.required_checks.iter().all(|n| !n.trim().is_empty())
                    && r.required_checks.iter().collect::<HashSet<_>>().len()
                        == r.required_checks.len(),
                "require distinct named checks"
            );
        }
        cfg.digest = hash(serde_json::to_vec(&(&cfg.repositories, &cfg.codex))?);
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
