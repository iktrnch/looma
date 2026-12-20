//! Trusted Git publication and isolated worker workspaces.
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
#[cfg(test)]
use tempfile::TempDir;
use tokio::{io::AsyncReadExt, process::Command};

#[cfg(test)]
mod native_fixture;
#[cfg(test)]
mod tests;

mod guest;
pub use guest::CHECKOUT;

#[derive(Clone)]
pub struct Git {
    root: PathBuf,
    name: String,
    email: String,
    timeout: Duration,
    guest: Option<guest::Guest>,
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
    #[cfg(test)]
    pub(crate) fn new(root: PathBuf, name: String, email: String, timeout: Duration) -> Self {
        Self {
            root,
            name,
            email,
            timeout,
            guest: None,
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
            sandbox: None,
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
    async fn run(&self, cmd: Command, dir: &Path, stage: &str) -> Result<String> {
        self.run_input(cmd, dir, stage, Stdio::null()).await
    }

    async fn run_input(
        &self,
        mut cmd: Command,
        dir: &Path,
        stage: &str,
        input: Stdio,
    ) -> Result<String> {
        const LIMIT: u64 = 2 * 1024 * 1024;
        cmd.current_dir(dir)
            .stdin(input)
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
                "GIT_CEILING_DIRECTORIES",
                self.root.parent().unwrap_or(&self.root),
            )
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.allow=never",
                "-c",
                "gc.auto=0",
                "-c",
                "fetch.fsckObjects=true",
            ]);
        #[cfg(test)]
        cmd.args(["-c", "protocol.file.allow=always"]);
        cmd
    }

    async fn git(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let mut cmd = self.command();
        if let Some(guest) = &self.guest
            && matches!(args[0], "fetch" | "push" | "ls-remote")
        {
            use base64::Engine as _;
            let auth = base64::engine::general_purpose::STANDARD
                .encode(format!("x-access-token:{}", guest.token));
            cmd.args([
                "-c",
                "protocol.https.allow=always",
                "-c",
                "http.followRedirects=false",
                "-c",
                "credential.helper=",
            ])
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
            .env("GIT_CONFIG_VALUE_0", format!("Authorization: Basic {auth}"));
        }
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
                && (u == &format!("https://github.com/{}.git", r.github_repo)
                    || cfg!(test) && Path::new(u).is_absolute()),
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

    async fn rev(&self, path: &Path, reference: &str) -> Result<String> {
        let s = self
            .git(path, &["rev-parse", "--verify", reference])
            .await?;
        ensure(valid_sha(s.trim()), "invalid Git revision")?;
        Ok(s.trim().to_owned())
    }

    pub async fn contains(&self, r: &Repo, sha: &str) -> Result<bool> {
        self.validate_repo(r).await?;
        ensure(valid_sha(sha), "invalid merge commit")?;
        let tmp = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
        self.git(tmp.path(), &["init", "--template="]).await?;
        let reference = format!("refs/heads/{}", r.base_branch);
        self.git(
            tmp.path(),
            &[
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "--",
                &r.clone_url,
                &reference,
            ],
        )
        .await?;
        let base = self.rev(tmp.path(), "FETCH_HEAD").await?;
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
}
