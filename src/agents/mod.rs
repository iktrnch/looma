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
const BWRAP: &str = "/usr/bin/bwrap";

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

// Bind a minimal public runtime. No service HOME, tracker tokens, ssh agent,
// other workspaces, host /proc, or project-specified mount options.
fn sandbox(a: &Agent) -> Result<Command> {
    let binary = a
        .binary
        .canonicalize()
        .map_err(|_| block("agent binary unavailable"))?;
    if !binary.is_file() || !a.binary.is_absolute() {
        return Err(block("invalid agent binary"));
    }
    let mut cmd = Command::new(BWRAP);
    cmd.env_clear()
        .env("HOME", "/home")
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", "/bin/bash")
        .env("LANG", "C.UTF-8")
        .current_dir("/")
        .kill_on_drop(true)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args([
            "--die-with-parent",
            "--unshare-all",
            "--share-net",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--tmpfs",
            "/home",
            "--symlink",
            "usr/bin",
            "bin",
            "--symlink",
            "usr/lib",
            "lib",
            "--symlink",
            "usr/lib64",
            "lib64",
        ]);
    for p in [
        "/usr/bin",
        "/usr/lib",
        "/usr/lib64",
        "/usr/share",
        "/usr/libexec",
        "/usr/include",
        "/etc/resolv.conf",
        "/etc/hosts",
        "/etc/nsswitch.conf",
        "/etc/ssl/certs",
        "/etc/ca-certificates",
        "/etc/pki/ca-trust",
        "/etc/ld.so.cache",
    ] {
        cmd.args(["--ro-bind-try", p, p]);
    }
    cmd.arg("--ro-bind").arg(binary).arg("/agent");
    guard::protect(&mut cmd)?;
    if let Some(fd) = guard::child_fd() {
        cmd.arg("--sync-fd").arg(fd.to_string());
    }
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

fn launch(r: &Request, schema: &Path, auth: Option<&codex_auth::StagedAuth>) -> Result<Command> {
    real_dir(&r.workspace)?;
    let mut cmd = sandbox(&r.agent)?;
    cmd.arg("--ro-bind").arg(schema).arg("/schema.json");
    if let Some(auth) = auth {
        auth.mount(&mut cmd);
    }
    match r.role {
        Role::Developer => {
            let git = r.workspace.join(".git");
            real_dir(&git)?;
            let name = r
                .workspace
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| block("invalid workspace name"))?;
            let provider = match r.agent.provider {
                Provider::Codex => "codex",
                Provider::Claude => "claude",
            };
            let home = r
                .workspace
                .with_file_name(format!("{name}.{provider}-home"));
            if let Some(id) = &r.resume
                && (Uuid::try_parse(id).is_err() || !home.exists())
            {
                return Err(Fault::Resume);
            }
            if !home.exists() {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&home)
                    .map_err(io_fault)?;
            }
            real_dir(&home)?;
            cmd.arg("--bind")
                .arg(&home)
                .arg("/home")
                .arg("--bind")
                .arg(&r.workspace)
                .arg("/work")
                .arg("--ro-bind")
                .arg(git)
                .arg("/work/.git");
            if auth.is_some() {
                let state = home.join(".codex");
                private_directory(&state)?;
                let sessions = state.join("sessions");
                private_directory(&sessions)?;
                cmd.arg("--bind").arg(sessions).arg("/codex-home/sessions");
            }
        }
        Role::Reviewer => {
            if r.resume.is_some() {
                return Err(block("review sessions cannot be resumed"));
            }
            cmd.arg("--ro-bind").arg(&r.workspace).arg("/work");
        }
    }
    cmd.args(["--chdir", "/work", "--", "/agent"]);
    match r.agent.provider {
        Provider::Codex => codex::configure(
            &mut cmd,
            r,
            if auth.is_none() {
                Some(key(&r.agent)?)
            } else {
                None
            },
        ),
        Provider::Claude => claude::configure(&mut cmd, r, key(&r.agent)?),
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

async fn supervise(r: &Request, mut cmd: Command) -> Result<Run> {
    if r.cancel.is_cancelled() {
        return Err(Fault::Cancelled);
    }
    let mut child = cmd
        .spawn()
        .map_err(|_| block("cannot launch sandboxed agent"))?;
    let pgid = Pid::from_raw(child.id().expect("just spawned") as i32);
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
            return Err(stream::failure(r, &String::from_utf8_lossy(&stderr), None));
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
    if child.id().is_some() {
        if let Err(error) = killpg(pgid, Signal::SIGKILL)
            && error != nix::errno::Errno::ESRCH
        {
            tracing::error!(%error,"agent process group termination failed");
            child.start_kill().map_err(io_fault)?;
        }
        child.wait().await.map_err(io_fault)?;
    }
    result
}

async fn probe(agent: &Agent, args: &[&str]) -> Result<String> {
    let mut cmd = sandbox(agent)?;
    cmd.args(["--", "/agent"]).args(args);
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
        .map_err(|_| block("install bubblewrap and enable user namespaces"))?;
    if !out.status.success() {
        return Err(block(&format!(
            "agent CLI failed in sandbox ({})",
            out.status
        )));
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
            let mut cmd = sandbox(a)?;
            auth.mount(&mut cmd);
            cmd.args(["--", "/agent", "login", "status"])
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
        let version = probe(a, &["--version"]).await?;
        let (args, flags): (&[&str], &[&str]) = match a.provider {
            Provider::Codex => (&["exec", "--help"], codex::FLAGS),
            Provider::Claude => (&["--help"], claude::FLAGS),
        };
        let help = probe(a, args).await?;
        if !flags.iter().all(|flag| help.contains(flag)) {
            return Err(block("agent CLI lacks required flags"));
        }
        if a.provider == Provider::Codex {
            let resume = probe(a, &["exec", "resume", "--help"]).await?;
            if !resume.contains("SESSION_ID") || !resume.contains("--output-schema") {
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
        let file = tempfile::NamedTempFile::new().map_err(io_fault)?;
        fs::write(file.path(), output::schema(r.role).to_string()).map_err(io_fault)?;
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
        let cmd = launch(&r, file.path(), auth.as_ref())?;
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
