//! Trusted Git publication and isolated worker workspaces.
use super::{
    Pr,
    github::{Forge, Github},
};
use crate::{
    config::Repo,
    engine::{
        guard,
        types::{Fault, Result},
    },
};
use anyhow::Context;
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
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
pub(crate) const JOB_BRANCH_NAMESPACE: &str = "looma";

pub(crate) fn job_branch_parts(branch: &str) -> Option<(&str, &str)> {
    let (namespace, stem) = branch.split_once('/')?;
    // Recorded jobs retain their original remote branch and PR identity.
    matches!(namespace, JOB_BRANCH_NAMESPACE | "twillom").then_some((namespace, stem))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Work {
    #[serde(default)]
    pub sandbox: Option<String>,
    pub path: PathBuf,
    pub branch: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Candidate {
    pub head: String,
    pub base: String,
    pub merge_base: String,
    pub diff: String,
}

#[derive(Clone)]
pub struct Git {
    root: PathBuf,
    name: String,
    email: String,
    timeout: Duration,
    guest: Option<guest::Guest>,
    forge: Arc<dyn Forge>,
    local_remote: bool,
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
    pub(crate) async fn authorize_message(
        &self,
        r: &Repo,
        number: u64,
        message: &mut super::Message,
    ) -> Result<bool> {
        self.forge.authorize_message(r, number, message).await
    }

    pub(crate) async fn respond_to_message(
        &self,
        r: &Repo,
        pr: &Pr,
        message: &super::Message,
        reply: Option<&str>,
        actionable: bool,
    ) -> Result<()> {
        self.forge
            .respond_to_message(r, pr.number, message, reply, actionable)
            .await
    }

    #[cfg(test)]
    pub(crate) fn new(
        root: PathBuf,
        name: String,
        email: String,
        timeout: Duration,
        forge: Arc<dyn Forge>,
    ) -> Self {
        Self {
            root,
            name,
            email,
            timeout,
            guest: None,
            forge,
            local_remote: false,
        }
    }

    pub(crate) async fn doctor(&self, r: &Repo) -> anyhow::Result<()> {
        self.check_remote(r)
            .await
            .with_context(|| format!("checking Git remote for {}", r.key))?;
        Ok(self.forge.doctor(r).await?)
    }

    pub(crate) async fn observe_pull_request(
        &self,
        r: &Repo,
        w: &Work,
        known: Option<u64>,
    ) -> Result<Option<Pr>> {
        let current = self.forge.discover(r, &w.branch, known).await?;
        if let Some(known) = known {
            ensure(
                current.as_ref().is_some_and(|pr| pr.number == known),
                "recorded PR unavailable",
            )?;
        }
        Ok(current)
    }

    pub(crate) async fn publish_pull_request(
        &self,
        r: &Repo,
        w: &Work,
        head: &str,
        known: Option<u64>,
        title: &str,
        body: &str,
    ) -> Result<Pr> {
        let title: String = title.chars().take(240).collect();
        self.forge
            .publish(r, &w.branch, known, head, &title, body)
            .await
    }

    pub(crate) async fn set_draft(&self, r: &Repo, w: &Work, pr: &Pr, draft: bool) -> Result<()> {
        self.forge.set_draft(r, &w.branch, pr, draft).await
    }

    pub(crate) async fn submit_review(
        &self,
        r: &Repo,
        w: &Work,
        pr: &Pr,
        marker: &str,
        review: &crate::engine::types::Review,
    ) -> Result<()> {
        self.forge
            .submit_review(r, &w.branch, pr, marker, review)
            .await
    }

    pub(crate) fn work(&self, repo: &Repo, id: &str, identifier: &str) -> Work {
        // Preserve the existing branch and sandbox names for jobs claimed during an upgrade.
        let digest = crate::config::hash(format!("{}:{}:{id}:1", repo.key.len(), repo.key));
        let display: String = identifier
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            .take(48)
            .collect();
        let stem = format!(
            "{}-g1-{:.24}",
            if display.is_empty() { "job" } else { &display },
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

    // Bound untrusted Git output and keep command diagnostics out of logs.
    async fn run(
        &self,
        mut cmd: Command,
        dir: &Path,
        stage: &str,
        stdin: Stdio,
    ) -> Result<(std::process::ExitStatus, String, String)> {
        const LIMIT: u64 = 2 * 1024 * 1024;
        cmd.current_dir(dir)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        guard::protect(&mut cmd)?;
        let mut child = cmd.spawn().map_err(io_fault)?;
        let id = child.id().ok_or_else(|| block("missing Git process ID"))?;
        let _group = Group(Pid::from_raw(id as i32));
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| block("missing Git stdout"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| block("missing Git stderr"))?;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let status = tokio::time::timeout(self.timeout, async {
            let read = async {
                (&mut stdout).take(LIMIT + 1).read_to_end(&mut out).await?;
                if out.len() as u64 > LIMIT {
                    return Err(io::Error::other("Git output exceeds 2 MiB"));
                }
                Ok(())
            };
            let diagnostics = async {
                (&mut stderr).take(8192).read_to_end(&mut err).await?;
                tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await
            };
            let (_, _, status) = tokio::try_join!(read, diagnostics, child.wait())?;
            Ok::<_, io::Error>(status)
        })
        .await
        .map_err(|_| Fault::Retry(format!("Git {stage} timed out"), None))?
        .map_err(io_fault)?;
        let output = String::from_utf8(out).map_err(|_| block("Git output is not UTF-8"))?;
        Ok((
            status,
            output,
            String::from_utf8_lossy(&err).to_ascii_lowercase(),
        ))
    }

    async fn checked(&self, cmd: Command, dir: &Path, stage: &str, stdin: Stdio) -> Result<String> {
        let (status, out, err) = self.run(cmd, dir, stage, stdin).await?;
        if status.success() {
            return Ok(out);
        }
        if [
            "could not resolve",
            "connection",
            "remote end hung up",
            "unexpected disconnect",
            "network is unreachable",
        ]
        .iter()
        .any(|text| err.contains(text))
        {
            return Err(Fault::Retry(format!("Git {stage} network failure"), None));
        }
        Err(block(&format!("Git {stage} failed ({status})")))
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
        cmd
    }

    async fn git(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let mut cmd = self.command();
        cmd.args(args);
        self.checked(cmd, dir, args[0], Stdio::null()).await
    }

    async fn git_remote(&self, r: &Repo, dir: &Path, args: &[&str]) -> Result<String> {
        let mut cmd = self.command();
        if self.local_remote || (cfg!(test) && Path::new(&r.clone_url).is_absolute()) {
            cmd.args(["-c", "protocol.file.allow=always"]);
        } else {
            let auth = self.forge.git_authorization(r).await?;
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
            .env("GIT_CONFIG_VALUE_0", auth);
        }
        cmd.args(args);
        self.checked(cmd, dir, args[0], Stdio::null()).await
    }

    async fn remote(&self, r: &Repo, branch: &str) -> Result<Option<String>> {
        let name = format!("refs/heads/{branch}");
        let out = self
            .git_remote(
                r,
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

    async fn check_remote(&self, r: &Repo) -> Result<()> {
        canonical_dir(&self.root)?;
        ensure(
            !self.root.join(".git").exists(),
            "workspace root must not be a Git repository",
        )?;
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

    pub(crate) async fn base_contains(&self, r: &Repo, sha: &str) -> Result<bool> {
        ensure(valid_sha(sha), "invalid merge commit")?;
        let tmp = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
        self.git(tmp.path(), &["init", "--template="]).await?;
        let reference = format!("refs/heads/{}", r.base_branch);
        self.git_remote(
            r,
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
        if self
            .rev(tmp.path(), &format!("{sha}^{{commit}}"))
            .await
            .is_err()
        {
            return Ok(false);
        }
        let mut cmd = self.command();
        cmd.args(["merge-base", "--is-ancestor", sha, "FETCH_HEAD"]);
        let (status, _, _) = self
            .run(cmd, tmp.path(), "merge-base", Stdio::null())
            .await?;
        match status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(block("Git merge-base failed")),
        }
    }
}
