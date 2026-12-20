//! Separate Git repositories. The control plane validates Git metadata before
//! writing or publishing. Agent processes run with the service user's permissions.
use crate::{
    domain::{Candidate, Fault, JOB_BRANCH_NAMESPACE, Repo, Result, Work, job_branch_parts},
    guard,
};
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{io::AsyncReadExt, process::Command};

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub struct Git {
    root: PathBuf,
    name: String,
    email: String,
    timeout: Duration,
}

fn block(message: &str) -> Fault {
    Fault::Block(message.into())
}
fn io_fault(e: io::Error) -> Fault {
    block(&format!("workspace I/O: {}", e.kind()))
}
fn ensure(ok: bool, msg: &str) -> Result<()> {
    if !ok {
        return Err(block(msg));
    }
    Ok(())
}
fn canonical_dir(path: &Path) -> Result<()> {
    ensure(
        path.is_dir() && fs::canonicalize(path).map_err(io_fault)? == path,
        "invalid or symlinked workspace path",
    )
}
fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|v| v.is_ascii_hexdigit())
}

struct Group(Pid);
impl Drop for Group {
    fn drop(&mut self) {
        if let Err(e) = killpg(self.0, Signal::SIGKILL)
            && e != nix::errno::Errno::ESRCH
        {
            tracing::error!(error=%e,"workspace subprocess group termination failed");
        }
    }
}

impl Git {
    pub fn new(root: PathBuf, name: String, email: String, timeout: Duration) -> Self {
        Self {
            root,
            name,
            email,
            timeout,
        }
    }

    pub fn work(&self, repo: &Repo, id: &str, identifier: &str, generation: u32) -> Work {
        let digest =
            crate::config::hash(format!("{}:{}:{id}:{generation}", repo.key.len(), repo.key));
        let display: String = identifier
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(48)
            .collect();
        let stem = format!(
            "{}-g{}-{:.24}",
            if display.is_empty() { "job" } else { &display },
            generation,
            digest
        );
        Work {
            path: self.root.join(&stem),
            branch: format!("{JOB_BRANCH_NAMESPACE}/{stem}"),
        }
    }

    fn location<'a>(&self, w: &'a Work) -> Result<(&'a str, &'a str)> {
        canonical_dir(&self.root)?;
        let (namespace, stem) =
            job_branch_parts(&w.branch).ok_or_else(|| block("invalid branch prefix"))?;
        ensure(
            !stem.is_empty()
                && stem
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                && w.path == self.root.join(stem),
            "invalid job path or branch",
        )?;
        Ok((namespace, stem))
    }

    // Never load host Git configuration, execute a repository hook, or echo
    // command output. Hooks run as trusted programs with a minimal environment.
    async fn run(&self, mut cmd: Command, dir: &Path, stage: &str) -> Result<String> {
        const LIMIT: u64 = 2 * 1024 * 1024;
        cmd.current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        guard::protect(&mut cmd)?;
        let mut child = cmd.spawn().map_err(io_fault)?;
        let group = Group(Pid::from_raw(
            child
                .id()
                .ok_or_else(|| block("missing child process id"))? as i32,
        ));
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = tokio::time::timeout(self.timeout, async {
            let errors = async {
                (&mut stderr).take(8192).read_to_end(&mut err).await?;
                tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await
            };
            let output = async {
                (&mut stdout).take(LIMIT + 1).read_to_end(&mut out).await?;
                tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await
            };
            tokio::try_join!(output, errors, child.wait())
        })
        .await;
        drop(group);
        let (_, _, status) = match result {
            Ok(Ok(v)) => v,
            value => {
                child.wait().await.map_err(io_fault)?;
                return Err(match value {
                    Ok(Err(e)) => io_fault(e),
                    _ => Fault::Retry(format!("{stage} timed out"), None),
                });
            }
        };
        ensure(
            out.len() <= LIMIT as usize,
            "workspace output exceeds 2 MiB",
        )?;
        if !status.success() {
            let message = String::from_utf8_lossy(&err).to_ascii_lowercase();
            if [
                "could not resolve",
                "connection reset",
                "connection timed out",
                "connection refused",
                "remote end hung up",
                "unexpected disconnect",
                "network is unreachable",
                "connection closed",
            ]
            .iter()
            .any(|s| message.contains(s))
            {
                return Err(Fault::Retry(
                    format!("Git network failure at {stage}"),
                    None,
                ));
            }
            return Err(block(&format!(
                "{stage} failed ({status}), inspect workspace, branch and repository permissions"
            )));
        }
        String::from_utf8(out).map_err(|_| block("workspace output is not UTF-8"))
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new("/usr/bin/git");
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env(
                "GIT_SSH_COMMAND",
                "/usr/bin/ssh -oBatchMode=yes -oStrictHostKeyChecking=yes",
            )
            .env(
                "GIT_CEILING_DIRECTORIES",
                self.root.parent().unwrap_or(&self.root),
            )
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.allow=never",
                "-c",
                "protocol.ssh.allow=always",
                "-c",
                "protocol.file.allow=always",
                "-c",
                "gc.auto=0",
                "-c",
                "fetch.fsckObjects=true",
            ]);
        for name in ["HOME", "SSH_AUTH_SOCK"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd
    }

    async fn git(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let mut cmd = self.command();
        cmd.args(args);
        self.run(cmd, dir, args[0]).await
    }

    async fn validate_repo(&self, r: &Repo) -> Result<()> {
        canonical_dir(&self.root)?;
        ensure(
            !self.root.join(".git").try_exists().map_err(io_fault)?,
            "workspace root must not be a Git repository",
        )?;
        let u = &r.clone_url;
        ensure(
            !u.chars().any(|c| c.is_control() || matches!(c, '"' | '\\'))
                && (u == &format!("git@github.com:{}.git", r.github_repo)
                    || Path::new(u).is_absolute()),
            "unsupported remote",
        )?;
        if Path::new(u).is_absolute() {
            canonical_dir(Path::new(u))?;
        }
        ensure(
            !r.base_branch.starts_with('-') && job_branch_parts(&r.base_branch).is_none(),
            "unsafe base branch",
        )?;
        self.git(
            &self.root,
            &["check-ref-format", &format!("refs/heads/{}", r.base_branch)],
        )
        .await?;
        Ok(())
    }

    async fn remote(&self, r: &Repo, branch: &str) -> Result<Option<String>> {
        let name = format!("refs/heads/{branch}");
        let out = self
            .git(
                &self.root,
                &["ls-remote", "--refs", "--heads", "--", &r.clone_url, &name],
            )
            .await?;
        if out.is_empty() {
            return Ok(None);
        }
        let (sha, reference) = out
            .trim_end()
            .split_once('\t')
            .ok_or_else(|| block("invalid remote response"))?;
        ensure(
            valid_sha(sha) && name == reference,
            "ambiguous remote branch",
        )?;
        Ok(Some(sha.to_owned()))
    }

    pub async fn doctor(&self, r: &Repo) -> Result<()> {
        self.validate_repo(r).await?;
        ensure(
            self.remote(r, &r.base_branch).await?.is_some(),
            "target branch not found",
        )
    }

    fn config(r: &Repo) -> String {
        format!(
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tfileMode = true\n[remote \"origin\"]\n\turl = \"{}\"\n",
            r.clone_url
        )
    }

    async fn verify<'a>(&self, r: &Repo, w: &'a Work) -> Result<(&'a str, &'a str)> {
        let (namespace, stem) = self.location(w)?;
        self.validate_repo(r).await?;
        canonical_dir(&w.path)?;
        let gd = w.path.join(".git");
        canonical_dir(&gd)?;
        // A fetch, index refresh or publication marker must never write
        // through symlinks, including dangling links.
        for p in [
            "FETCH_HEAD",
            "packed-refs",
            &format!("{namespace}-published"),
            &format!("{namespace}-ready"),
            "objects/info",
            "objects/pack",
            "refs/heads",
            &format!("refs/heads/{namespace}"),
            "logs",
            "logs/HEAD",
            "logs/refs",
            "logs/refs/heads",
            &format!("logs/refs/heads/{namespace}"),
            &format!("refs/heads/{}", w.branch),
            &format!("logs/refs/heads/{}", w.branch),
        ] {
            ensure(!gd.join(p).is_symlink(), "symlinked Git metadata")?;
        }
        for p in ["config", "HEAD", "objects", "refs", "index"] {
            let path = gd.join(p);
            ensure(
                fs::canonicalize(&path).map_err(io_fault)? == path,
                "unexpected Git metadata path",
            )?;
        }
        for p in [
            "commondir",
            "config.worktree",
            "objects/info/alternates",
            "info/grafts",
            "MERGE_HEAD",
            "rebase-merge",
            "rebase-apply",
            "CHERRY_PICK_HEAD",
        ] {
            ensure(
                !gd.join(p).try_exists().map_err(io_fault)?,
                "alternate or unfinished Git state",
            )?;
        }
        ensure(
            fs::read_to_string(gd.join("config")).map_err(io_fault)? == Self::config(r),
            "workspace Git config or remote changed",
        )?;
        let root = self.git(&w.path, &["rev-parse", "--show-toplevel"]).await?;
        ensure(
            Path::new(root.trim_end()) == w.path,
            "unexpected Git repository root",
        )?;
        let head = self.git(&w.path, &["symbolic-ref", "HEAD"]).await?;
        ensure(
            head.trim_end() == format!("refs/heads/{}", w.branch) && w.branch != r.base_branch,
            "unexpected job branch",
        )?;
        Ok((namespace, stem))
    }

    async fn fetch(&self, r: &Repo, path: &Path) -> Result<String> {
        let src = format!("refs/heads/{}", r.base_branch);
        self.git(
            path,
            &[
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "origin",
                &src,
            ],
        )
        .await?;
        self.rev(path, "FETCH_HEAD").await
    }
    async fn rev(&self, path: &Path, reference: &str) -> Result<String> {
        let s = self
            .git(path, &["rev-parse", "--verify", reference])
            .await?;
        ensure(valid_sha(s.trim()), "invalid Git revision")?;
        Ok(s.trim().to_owned())
    }

    pub async fn prepare(&self, r: &Repo, w: &Work) -> Result<()> {
        let (namespace, _) = self.location(w)?;
        let ready = w.path.join(format!(".git/{namespace}-ready"));
        self.validate_repo(r).await?;
        if w.path.try_exists().map_err(io_fault)? {
            self.verify(r, w).await?;
            ensure(
                ready.is_file(),
                "incomplete workspace setup, inspect before reuse",
            )?;
            self.fetch(r, &w.path).await?;
        } else {
            // No developer work exists here. Expose the checkout atomically
            // only after the initial network operations have succeeded.
            let staged = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
            self.git(staged.path(), &["init", "--template=", "-b", &w.branch])
                .await?;
            fs::write(staged.path().join(".git/config"), Self::config(r)).map_err(io_fault)?;
            let base = self.fetch(r, staged.path()).await?;
            self.git(staged.path(), &["switch", "-c", &w.branch, &base])
                .await?;
            fs::rename(staged.path(), &w.path).map_err(io_fault)?;
            self.verify(r, w).await?;
            if let Some(script) = &r.hooks.setup {
                self.hook(w, script).await?;
            }
            self.verify(r, w).await?;
            fs::write(ready, b"").map_err(io_fault)?;
        }
        Ok(())
    }
    async fn clean(&self, w: &Work) -> Result<bool> {
        Ok(self
            .git(
                &w.path,
                &[
                    "status",
                    "--porcelain=v1",
                    "--untracked-files=normal",
                    "--ignore-submodules=all",
                ],
            )
            .await?
            .is_empty())
    }

    pub async fn candidate(&self, r: &Repo, w: &Work, commit: bool) -> Result<Candidate> {
        self.verify(r, w).await?;
        let base = self.fetch(r, &w.path).await?;
        if !self.clean(w).await? {
            ensure(commit, "unexpected uncommitted changes")?;
            self.git(&w.path, &["add", "-A", "--", "."]).await?;
            self.git(
                &w.path,
                &[
                    "-c",
                    &format!("user.name={}", self.name),
                    "-c",
                    &format!("user.email={}", self.email),
                    "commit",
                    "--no-gpg-sign",
                    "-m",
                    &format!("Implement {}", w.branch),
                ],
            )
            .await?;
            ensure(
                self.clean(w).await?,
                "uncommitted changes after publication commit",
            )?;
        }
        let head = self.rev(&w.path, "HEAD").await?;
        let merge_base = self
            .git(&w.path, &["merge-base", &base, &head])
            .await?
            .trim()
            .to_owned();
        ensure(valid_sha(&merge_base), "invalid merge base")?;
        let workflows = self
            .git(
                &w.path,
                &[
                    "diff",
                    "--name-only",
                    &merge_base,
                    &head,
                    "--",
                    ".github/workflows",
                ],
            )
            .await?;
        ensure(
            workflows.is_empty(),
            "workflow changes require a separate human-managed PR",
        )?;
        let diff = self
            .git(
                &w.path,
                &[
                    "diff",
                    "--binary",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    &merge_base,
                    &head,
                    "--",
                ],
            )
            .await?;
        ensure(
            !diff.is_empty(),
            "no meaningful diff, request human resolution",
        )?;
        Ok(Candidate {
            head,
            base,
            merge_base,
            diff,
        })
    }

    pub async fn accept_remote(&self, r: &Repo, w: &Work, head: &str) -> Result<()> {
        let (namespace, _) = self.verify(r, w).await?;
        ensure(
            self.remote(r, &w.branch).await?.as_deref() == Some(head)
                && self.rev(&w.path, "HEAD").await? == head
                && self.clean(w).await?,
            "synchronized branch required",
        )?;
        fs::write(w.path.join(format!(".git/{namespace}-published")), head).map_err(io_fault)
    }

    pub async fn push(&self, r: &Repo, w: &Work, head: &str) -> Result<()> {
        let (namespace, _) = self.verify(r, w).await?;
        ensure(
            head == self.rev(&w.path, "HEAD").await? && self.clean(w).await?,
            "candidate changed before push",
        )?;
        let previous = self.remote(r, &w.branch).await?;
        let published = w.path.join(format!(".git/{namespace}-published"));
        if previous.as_deref() != Some(head) {
            let expected = match fs::read_to_string(&published) {
                Ok(sha) => Some(sha),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(io_fault(e)),
            };
            ensure(
                previous == expected,
                "job branch changed or disappeared remotely",
            )?;
            self.git(
                &w.path,
                &[
                    "push",
                    "--no-follow-tags",
                    "--recurse-submodules=no",
                    "origin",
                    &format!("{head}:refs/heads/{}", w.branch),
                ],
            )
            .await?;
            ensure(
                self.remote(r, &w.branch).await?.as_deref() == Some(head),
                "remote head changed during push",
            )?;
        }
        fs::write(published, head).map_err(io_fault)
    }

    pub async fn snapshot(&self, r: &Repo, w: &Work, c: &Candidate) -> Result<TempDir> {
        self.verify(r, w).await?;
        ensure(
            self.rev(&w.path, "HEAD").await? == c.head && self.clean(w).await?,
            "stale candidate",
        )?;
        let snapshot = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
        // Checkout the index into an unrelated directory without sharing any
        // mutable Git state, developer caches or ignored files.
        self.git(
            &w.path,
            &[
                "checkout-index",
                "--all",
                &format!("--prefix={}/", snapshot.path().display()),
            ],
        )
        .await?;
        Ok(snapshot)
    }

    pub async fn contains(&self, r: &Repo, sha: &str) -> Result<bool> {
        self.validate_repo(r).await?;
        ensure(valid_sha(sha), "invalid merge commit")?;
        let tmp = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
        self.git(tmp.path(), &["init", "--template="]).await?;
        fs::write(tmp.path().join(".git/config"), Self::config(r)).map_err(io_fault)?;
        let base = self.fetch(r, tmp.path()).await?;
        // Bound the history in memory. Do not assume that an object merely
        // present in the local object database is reachable from the base.
        const PAGE: usize = 40_000;
        let mut skip = 0;
        loop {
            let out = self
                .git(
                    tmp.path(),
                    &[
                        "rev-list",
                        &format!("--max-count={PAGE}"),
                        &format!("--skip={skip}"),
                        &base,
                    ],
                )
                .await?;
            if out.lines().any(|s| s == sha) {
                return Ok(true);
            }
            if out.lines().count() < PAGE {
                return Ok(false);
            }
            skip += PAGE;
        }
    }

    pub async fn hook(&self, w: &Work, script: &Path) -> Result<()> {
        self.location(w)?;
        canonical_dir(&w.path)?;
        ensure(
            script.is_absolute()
                && fs::canonicalize(script).map_err(io_fault)? == script
                && !script.starts_with(&self.root),
            "unsafe hook path",
        )?;
        let mut cmd = Command::new(script);
        cmd.env_clear().env("PATH", "/usr/bin:/bin");
        let result = self.run(cmd, &w.path, "trusted hook").await;
        tracing::info!(path=%script.display(),branch=%w.branch,success=result.is_ok(),"workspace hook completed");
        result.map(|_| ())
    }

    pub async fn cleanup(&self, r: &Repo, w: &Work) -> Result<()> {
        self.location(w)?;
        if !w.path.try_exists().map_err(io_fault)? {
            return Ok(());
        }
        let (namespace, stem) = self.verify(r, w).await?;
        if let Some(script) = &r.hooks.cleanup {
            self.hook(w, script).await?;
            self.verify(r, w).await?;
        }
        ensure(
            self.clean(w).await?
                && self
                    .git(
                        &w.path,
                        &[
                            "status",
                            "--porcelain",
                            "--ignored",
                            "--ignore-submodules=all",
                        ],
                    )
                    .await?
                    .is_empty(),
            "retaining untracked or dirty work",
        )?;
        ensure(
            fs::read_to_string(w.path.join(format!(".git/{namespace}-published")))
                .map_err(io_fault)?
                == self.rev(&w.path, "HEAD").await?,
            "retaining unpublished commits",
        )?;
        // Do not invoke Git inside a nested repository with possibly
        // untrusted configuration or discard its independent local changes.
        let modes = self
            .git(&w.path, &["ls-files", "--format=%(objectmode)"])
            .await?;
        ensure(
            !modes.lines().any(|mode| mode == "160000"),
            "retaining workspace with Git submodules",
        )?;
        for suffix in [".codex-home", ".claude-home"] {
            let p = self.root.join(format!("{stem}{suffix}"));
            if p.try_exists().map_err(io_fault)? {
                canonical_dir(&p)?;
                fs::remove_dir_all(p).map_err(io_fault)?;
            }
        }
        fs::remove_dir_all(&w.path).map_err(io_fault)
    }
}
