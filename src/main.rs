use anyhow::Context;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Looma autonomous software developer")]
struct Cli {
    #[arg(short, long, global = true, default_value = "settings.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Doctor,
    Run,
    Status,
    Pause {
        #[arg(long)]
        cancel_active: bool,
    },
    Resume,
    Cancel {
        issue_id: String,
    },
}
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "looma=info".into()),
        )
        .init();
    let args = Cli::parse();
    let cfg = looma::config::Config::load(&args.config)?;
    let db = &cfg.service.database;
    use looma::{agents, engine::Engine, github::Github, guard, linear::Linear, store::Store};
    use std::sync::Arc;
    let _lock = if matches!(args.command, Command::Run) {
        Some(guard::acquire(db).with_context(|| format!("locking state for {}", db.display()))?)
    } else {
        None
    };
    let store = Store::open(db)
        .await
        .with_context(|| format!("opening or migrating state database {}", db.display()))?;
    match args.command {
        Command::Status => println!("{}", serde_json::to_string_pretty(&store.status().await?)?),
        Command::Pause { cancel_active } => store.pause(true, cancel_active).await?,
        Command::Resume => store.pause(false, false).await?,
        Command::Cancel { issue_id } => {
            let jobs = store.jobs().await?;
            let job = jobs
                .iter()
                .find(|j| j.issue.id == issue_id || j.issue.identifier == issue_id)
                .ok_or_else(|| anyhow::anyhow!("unknown issue"))?;
            store.cancel(&job.issue.id).await?
        }
        Command::Doctor | Command::Run => {
            use looma::{sandbox::Sandbox, workspace::Git};
            let sandbox = Sandbox::new(&cfg.sandbox.socket)?;
            sandbox
                .check()
                .await
                .context("checking the local Docker Sandboxes API")?;
            sandbox
                .check_credential(&cfg.sandbox.credential)
                .await
                .context("checking Docker-managed Codex authentication")?;
            let linear = Arc::new(
                Linear::new(
                    cfg.linear.client_id.clone(),
                    cfg.linear.client_secret.clone(),
                )
                .await?,
            );
            for r in &cfg.repositories {
                if !r.linear_project_id.is_empty() {
                    linear
                        .project(&r.linear_project_id, &r.linear_team_id)
                        .await
                        .with_context(|| format!("checking Linear scope for {}", r.key))?;
                }
            }
            let github = Arc::new(Github::new(cfg.github.token.clone())?);
            let service = &cfg.service;
            let git = Git::for_sandbox(
                service.workspace_root.clone(),
                service.git_name.clone(),
                service.git_email.clone(),
                std::time::Duration::from_secs(service.command_timeout_seconds),
                sandbox.clone(),
                cfg.sandbox.credential.clone(),
                cfg.github.token.clone(),
            );
            let engine = Engine::with_git(
                cfg.clone(),
                store.clone(),
                linear,
                github,
                Arc::new(agents::Codex::new(sandbox)),
                vec![cfg.linear.client_secret.clone(), cfg.github.token.clone()],
                git,
            )
            .await?;
            if matches!(args.command, Command::Doctor) {
                println!("Configuration, Linear, GitHub and Docker Sandboxes checks passed");
                return Ok(());
            }
            store.recover().await?;
            engine.reconcile().await?;
            let stop = tokio_util::sync::CancellationToken::new();
            let shutdown = stop.clone();
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::spawn(async move {
                tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
                shutdown.cancel()
            });
            engine.run(stop).await?;
        }
    }
    Ok(())
}
