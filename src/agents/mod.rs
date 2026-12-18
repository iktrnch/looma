//! Noninteractive CLI boundary. Only the runner knows provider transports and event names.
use crate::{
    domain::{Agent, Fault, Provider, Request, Result, Role, Run, Runner},
    guard, output,
};
use async_trait::async_trait;
use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};
use std::{fs, io, os::unix::fs::DirBuilderExt, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Notify,
    time::{sleep, timeout},
};
use uuid::Uuid;

mod claude;
mod codex;
mod codex_auth;
mod stream;
mod strict;
#[cfg(test)]
mod tests;

pub struct Cli;

fn block(reason: &str) -> Fault {
    Fault::Block(reason.into())
}
fn io_fault(_: io::Error) -> Fault {
    Fault::Retry("agent I/O failure".into(), None)
}
fn key(a: &Agent) -> Result<String> {
    std::env::var(
        a.api_key_env
            .as_deref()
            .ok_or_else(|| block("missing model API key reference"))?,
    )
    .ok()
    .filter(|s| !s.trim().is_empty())
    .ok_or_else(|| block("missing model API key"))
}

// Keep the host user and toolchain while forwarding only selected
// environment variables and the current provider credential.
fn command(agent: &Agent) -> Result<Command> {
    let binary = agent.binary.canonicalize().map_err(|err| {
        block(&format!(
            "cannot resolve agent binary {} ({err})",
            agent.binary.display()
        ))
    })?;
    if !binary.is_file() || !agent.binary.is_absolute() {
        return Err(block("invalid agent binary"));
    }
    let mut cmd = Command::new(binary);
    let host = [
        "HOME",
        "USER",
        "PATH",
        "SHELL",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "TMPDIR",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
    ];
    cmd.env_clear()
        .envs(
            host.into_iter()
                .filter_map(|key| std::env::var_os(key).map(|value| (key, value))),
        )
        .kill_on_drop(true)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    guard::protect(&mut cmd)?;
    Ok(cmd)
}

fn real_dir(path: &Path) -> Result<()> {
    if !path.is_dir() || path.canonicalize().ok().as_deref() != Some(path) {
        return Err(block("missing or unsafe agent directory"));
    }
    Ok(())
}

fn private_directory(path: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => real_dir(path),
        Err(err) => Err(io_fault(err)),
    }
}

fn launch(r: &Request, scratch: &Path, auth: Option<&codex_auth::StagedAuth>) -> Result<Command> {
    let mut cmd = command(&r.agent)?;
    cmd.current_dir(&r.workspace);
    let (suffix, directory) = match r.agent.provider {
        Provider::Codex => ("codex-home", ".codex"),
        Provider::Claude => ("claude-home", ".claude"),
    };
    let home = match r.role {
        Role::Developer => {
            real_dir(&r.workspace.join(".git"))?;
            let name = r
                .workspace
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| block("invalid workspace name"))?;
            let home = r.workspace.with_file_name(format!("{name}.{suffix}"));
            if let Some(id) = &r.resume
                && (Uuid::try_parse(id).is_err() || !home.exists())
            {
                return Err(Fault::Resume);
            }
            private_directory(&home)?;
            home
        }
        Role::Reviewer => {
            if r.resume.is_some() {
                return Err(block("review sessions cannot be resumed"));
            }
            scratch.to_owned()
        }
    };
    let state = home.join(directory);
    private_directory(&state)?;
    match r.agent.provider {
        Provider::Codex => {
            if let Some(auth) = auth {
                cmd.env("CODEX_HOME", auth.home());
                if r.role == Role::Developer {
                    let sessions = state.join("sessions");
                    private_directory(&sessions)?;
                    std::os::unix::fs::symlink(sessions, auth.home().join("sessions"))
                        .map_err(io_fault)?;
                    // Older Twillom runs kept SQLite state alongside the
                    // rollouts. Retain both for a developer's next attempt.
                    let path = state
                        .to_str()
                        .ok_or_else(|| block("invalid Codex state path"))?;
                    cmd.args([
                        "-c",
                        &format!("sqlite_home={}", toml::Value::String(path.to_owned())),
                    ]);
                }
            } else {
                cmd.env("CODEX_HOME", state);
            }
            codex::configure(
                &mut cmd,
                r,
                &scratch.join("schema.json"),
                if auth.is_none() {
                    Some(key(&r.agent)?)
                } else {
                    None
                },
            );
        }
        Provider::Claude => {
            cmd.env("CLAUDE_CONFIG_DIR", state);
            claude::configure(&mut cmd, r, key(&r.agent)?);
        }
    }
    Ok(cmd)
}

// Keep only a bounded diagnostic prefix for classifying startup failures.
// Never copy diagnostics, event payloads or prompts into logs/errors.
async fn diagnostics(mut pipe: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    (&mut pipe)
        .take(8192)
        .read_to_end(&mut data)
        .await
        .map_err(io_fault)?;
    tokio::io::copy(&mut pipe, &mut tokio::io::sink())
        .await
        .map_err(io_fault)?;
    Ok(data)
}

struct AgentGroup(Pid);

impl Drop for AgentGroup {
    fn drop(&mut self) {
        if let Err(error) = killpg(self.0, Signal::SIGKILL)
            && error != nix::errno::Errno::ESRCH
        {
            tracing::error!(%error, "agent process group termination failed");
        }
    }
}

async fn supervise(r: &Request, mut cmd: Command) -> Result<Run> {
    if r.cancel.is_cancelled() {
        return Err(Fault::Cancelled);
    }
    let mut child = cmd.spawn().map_err(|err| {
        block(&format!(
            "cannot launch agent {} ({err})",
            r.agent.binary.display()
        ))
    })?;
    let group = AgentGroup(Pid::from_raw(child.id().expect("just spawned") as i32));
    let mut input = child.stdin.take().expect("piped");
    let out = child.stdout.take().expect("piped");
    let err = child.stderr.take().expect("piped");
    let activity = Notify::new();
    let progress = &activity;
    let idle = async {
        while timeout(r.idle, activity.notified()).await.is_ok() {}
        Fault::Retry("agent idle deadline".into(), None)
    };
    let transfer = async move {
        let send = async move {
            let status = input.write_all(r.prompt.as_bytes()).await.map_err(io_fault);
            drop(input);
            Ok::<_, Fault>(status)
        };
        tokio::try_join!(send, stream::decode(r, out, progress), diagnostics(err))
    };
    let run = async {
        let (sent, events, stderr) = transfer.await?;
        let status = child.wait().await.map_err(io_fault)?;
        if !status.success() {
            let diagnostics = String::from_utf8_lossy(&stderr);
            return Err(match r.agent.provider {
                Provider::Codex => codex::exit_failure(r, &diagnostics, status.code()),
                Provider::Claude => stream::failure(r, &diagnostics, None),
            });
        }
        sent?;
        events.finish(r)
    };
    let result = tokio::select! {
        biased;
        _=r.cancel.cancelled()=>Err(Fault::Cancelled),
        _=sleep(r.timeout)=>Err(Fault::Retry("agent deadline".into(),None)),
        error=idle=>Err(error),
        result=run=>result,
    };
    // Even a successful CLI can leave background children with closed pipes.
    drop(group);
    if child.id().is_some() {
        child.start_kill().map_err(io_fault)?;
        child.wait().await.map_err(io_fault)?;
    }
    result
}

async fn probe(agent: &Agent, scratch: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = command(agent)?;
    cmd.current_dir(scratch)
        .env("CODEX_HOME", scratch)
        .env("CLAUDE_CONFIG_DIR", scratch)
        .args(args);
    probe_command(cmd).await.map_err(|error| {
        block(&format!(
            "agent probe '{}' failed ({error})",
            args.join(" ")
        ))
    })
}

async fn probe_command(mut cmd: Command) -> Result<String> {
    cmd.stdin(Stdio::null());
    let out = timeout(Duration::from_secs(12), cmd.output())
        .await
        .map_err(|_| block("agent version/help timed out"))?
        .map_err(|err| block(&format!("cannot launch agent CLI ({err})")))?;
    if !out.status.success() {
        return Err(block(&format!("agent CLI failed ({})", out.status)));
    }
    String::from_utf8(out.stdout).map_err(|_| block("invalid agent help"))
}

#[async_trait]
impl Runner for Cli {
    async fn doctor(&self, a: &Agent) -> Result<()> {
        if a.provider == Provider::Codex
            && let Some(dir) = &a.codex_auth_dir
        {
            let _lock = codex_auth::USE_AUTH.lock().await;
            let auth = codex_auth::StagedAuth::new(dir)?;
            let mut cmd = command(a)?;
            cmd.current_dir(auth.home())
                .env("CODEX_HOME", auth.home())
                .args(["login", "status"])
                .args(codex::CHATGPT_CONFIG);
            probe_command(cmd).await.map_err(|error| {
                block(&format!(
                    "Codex login status failed for {} ({error})",
                    dir.display()
                ))
            })?;
        } else {
            key(a)?;
        }
        let scratch = tempfile::tempdir().map_err(io_fault)?;
        let version = probe(a, scratch.path(), &["--version"]).await?;
        let (args, flags): (&[&str], &[&str]) = match a.provider {
            Provider::Codex => (&["exec", "--help"], codex::FLAGS),
            Provider::Claude => (&["--help"], claude::FLAGS),
        };
        let help = probe(a, scratch.path(), args).await?;
        if !flags.iter().all(|flag| help.contains(flag)) {
            return Err(block("agent CLI lacks required flags"));
        }
        if a.provider == Provider::Codex {
            let resume = probe(a, scratch.path(), &["exec", "resume", "--help"]).await?;
            if !resume.contains("SESSION_ID")
                || !resume.contains("--output-schema")
                || !resume.contains("--all")
            {
                return Err(block("Codex lacks structured resume support"));
            }
        }
        tracing::info!(provider=?a.provider,version=%version.trim(),"agent capabilities verified");
        Ok(())
    }

    #[tracing::instrument(skip_all,fields(attempt_id=%r.attempt_id,provider=?r.agent.provider,role=?r.role))]
    async fn execute(&self, r: Request) -> Result<Run> {
        if r.prompt.len() > 10_000_000 {
            return Err(block("agent prompt exceeds transport limit"));
        }
        real_dir(&r.workspace)?;
        let parent = r
            .workspace
            .parent()
            .ok_or_else(|| block("workspace requires a parent directory"))?;
        let scratch = tempfile::tempdir_in(parent).map_err(io_fault)?;
        fs::write(
            scratch.path().join("schema.json"),
            output::schema(r.role).to_string(),
        )
        .map_err(io_fault)?;
        let subscription = r
            .agent
            .codex_auth_dir
            .as_deref()
            .filter(|_| r.agent.provider == Provider::Codex);
        let _lock = if subscription.is_some() {
            Some(tokio::select! {
                _=r.cancel.cancelled()=>return Err(Fault::Cancelled),
                lock=codex_auth::USE_AUTH.lock()=>lock,
            })
        } else {
            None
        };
        let auth = subscription.map(codex_auth::StagedAuth::new).transpose()?;
        let cmd = launch(&r, scratch.path(), auth.as_ref())?;
        tracing::info!("started");
        let mut result = supervise(&r, cmd).await;
        if let Some(auth) = auth
            && let Err(fault) = auth.finish(result.as_mut().ok().map(|run| &mut run.output))
            && !matches!(result, Err(Fault::Cancelled))
        {
            result = Err(fault);
        }
        match &result {
            Ok(run) => {
                if run.output["status"] == "needs_input" || run.output["verdict"] == "blocked" {
                    tracing::info!("needs_input");
                }
                tracing::info!(session = run.session.is_some(), "finished");
            }
            Err(Fault::Cancelled) => tracing::info!("cancelled"),
            Err(error) => tracing::warn!(%error,"failed"),
        }
        result
    }
}
