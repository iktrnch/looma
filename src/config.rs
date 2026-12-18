use crate::domain::*;
use anyhow::{Context, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub service: Service,
    pub linear: LinearConfig,
    pub github: Key,
    pub agents: Agents,
    #[serde(default)]
    pub workflow: Limits,
    pub repositories: Vec<Repo>,
    #[serde(skip)]
    pub digest: String,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub api_key_env: String,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agents {
    pub developer: Agent,
    pub reviewer: Agent,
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
    pub retention_days: Option<u32>,
    pub min_free_mb: u64,
    pub command_timeout_seconds: u64,
}
impl Default for Service {
    fn default() -> Self {
        Self {
            poll_interval_seconds: 30,
            workspace_root: PathBuf::new(),
            database: PathBuf::new(),
            max_concurrent_issues: 2,
            git_name: "Twillom".into(),
            git_email: "factory@localhost".into(),
            retention_days: None,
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
    pub api_key_env: String,
    pub required_label: String,
    pub todo_state: String,
    pub development_state: String,
    pub review_state: String,
    pub rework_state: String,
    pub human_review_state: String,
    pub blocked_state: String,
    pub terminal_states: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct States {
    pub todo: String,
    pub dev: String,
    pub review: String,
    pub rework: String,
    pub human: String,
    pub blocked: String,
    pub terminal: Vec<String>,
}
impl LinearConfig {
    pub fn resolve(&self, pairs: &[(String, String)]) -> anyhow::Result<States> {
        let mut seen = HashSet::new();
        let mut lookup = |name: &String| -> anyhow::Result<String> {
            let mut matches = pairs.iter().filter(|(n, _)| n == name);
            let id = &matches
                .next()
                .with_context(|| format!("missing Linear state {name}"))?
                .1;
            ensure!(
                !id.is_empty() && matches.next().is_none() && seen.insert(id),
                "ambiguous Linear state {name}"
            );
            Ok(id.clone())
        };
        Ok(States {
            todo: lookup(&self.todo_state)?,
            dev: lookup(&self.development_state)?,
            review: lookup(&self.review_state)?,
            rework: lookup(&self.rework_state)?,
            human: lookup(&self.human_review_state)?,
            blocked: lookup(&self.blocked_state)?,
            terminal: self
                .terminal_states
                .iter()
                .map(lookup)
                .collect::<anyhow::Result<_>>()?,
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
    pub fn keys(&self) -> Vec<&str> {
        [&self.linear.api_key_env, &self.github.api_key_env]
            .into_iter()
            .map(String::as_str)
            .chain(
                [&self.agents.developer, &self.agents.reviewer]
                    .into_iter()
                    .filter_map(|agent| agent.api_key_env.as_deref()),
            )
            .collect()
    }
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let mut cfg: Self = toml::from_str(raw)
            .map_err(|e| anyhow::anyhow!("invalid configuration at {:?}", e.span()))?;
        cfg.digest = hash(raw);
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
                && !cfg.linear.terminal_states.is_empty()
                && !cfg.linear.required_label.trim().is_empty(),
            "invalid identity or Linear scope"
        );
        let keys = cfg.keys();
        for &k in &keys {
            ensure!(
                !k.is_empty()
                    && k.bytes()
                        .all(|b| b.is_ascii_uppercase() || b == b'_' || b.is_ascii_digit()),
                "invalid environment reference"
            )
        }
        let (l, g) = (keys[0], keys[1]);
        ensure!(
            l != g && !keys[2..].contains(&l) && !keys[2..].contains(&g),
            "agent and control credentials must be distinct"
        );
        for a in [&cfg.agents.developer, &cfg.agents.reviewer] {
            match (&a.api_key_env, &a.codex_auth_dir) {
                (Some(_), None) => {}
                (None, Some(dir)) if a.provider == Provider::Codex => {
                    ensure!(
                        absolute(dir)
                            && !dir.starts_with(&s.workspace_root)
                            && !s.workspace_root.starts_with(dir)
                            && !s.database.starts_with(dir)
                            && ![
                                "/usr", "/etc", "/proc", "/sys", "/dev", "/bin", "/lib", "/lib64"
                            ]
                            .iter()
                            .any(|base| dir.starts_with(base)),
                        "Codex auth requires a separate private directory outside workspaces and system mounts"
                    );
                }
                _ => bail!("select api_key_env or, for Codex, codex_auth_dir"),
            }
            ensure!(
                absolute(&a.binary)
                    && a.model
                        .as_ref()
                        .is_none_or(|m| !m.is_empty() && !m.starts_with('-')),
                "invalid agent path/model"
            )
        }
        ensure!(!cfg.repositories.is_empty(), "no enabled repositories");
        let mut keys = HashSet::new();
        let mut scopes = HashSet::new();
        for r in &cfg.repositories {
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
                    && !r.linear_project_id.is_empty()
                    && scopes.insert((&r.linear_team_id, &r.linear_project_id)),
                "invalid or duplicate repository mapping"
            );
            ensure!(
                r.github_repo
                    .split_once('/')
                    .is_some_and(|(a, b)| atom(a) && atom(b))
                    && r.clone_url == format!("git@github.com:{}.git", r.github_repo),
                "expected an exact GitHub SSH remote"
            );
            ensure!(
                r.base_branch.split('/').all(atom)
                    && !r.base_branch.contains("..")
                    && !r.base_branch.starts_with("twillom/")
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
        Ok(cfg)
    }
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let mut cfg = Self::parse(&fs::read_to_string(path)?)?;
        let dir = path.canonicalize()?.parent().unwrap().to_owned();
        let root = &cfg.service.workspace_root;
        ensure!(
            root.canonicalize()? == *root && root.is_dir(),
            "workspace root must be a canonical directory"
        );
        let db = &cfg.service.database;
        for p in [db, root] {
            ensure!(
                !["/usr", "/etc", "/proc", "/sys", "/dev"]
                    .iter()
                    .any(|base| p.starts_with(base)),
                "private state under sandbox runtime path"
            );
        }
        ensure!(
            db.parent().unwrap().canonicalize()? == db.parent().unwrap()
                && !db.is_symlink()
                && (!db.exists() || db.is_file()),
            "invalid database path"
        );
        ensure!(
            !path.canonicalize()?.starts_with(root),
            "config in workspace"
        );
        for r in &mut cfg.repositories {
            for p in [&mut r.developer_prompt, &mut r.reviewer_prompt] {
                *p = dir.join(&*p).canonicalize()?;
                let text = fs::read_to_string(&*p)?;
                ensure!(
                    !p.starts_with(root) && !text.trim().is_empty() && text.len() < 65536,
                    "invalid prompt"
                );
                cfg.digest = hash(cfg.digest + &text);
            }
            for p in [
                &r.hooks.setup,
                &r.hooks.before,
                &r.hooks.after,
                &r.hooks.cleanup,
            ]
            .into_iter()
            .flatten()
            {
                ensure!(
                    absolute(p) && p.is_file() && !p.canonicalize()?.starts_with(root),
                    "invalid trusted hook"
                );
            }
        }
        for a in [&cfg.agents.developer, &cfg.agents.reviewer] {
            if a.binary.starts_with(root)
                || a.binary.canonicalize().is_ok_and(|p| p.starts_with(root))
            {
                bail!("agent in workspace")
            }
        }
        Ok(cfg)
    }
    pub fn credentials(&self) -> anyhow::Result<Vec<String>> {
        let values = self
            .keys()
            .into_iter()
            .map(|k| {
                std::env::var(k)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .with_context(|| format!("missing credential {k}"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        ensure!(
            !values[2..].iter().any(|v| values[..2].contains(v)),
            "control credential reused by agent"
        );
        Ok(values)
    }
}
