use anyhow::Context;
use clap::{Parser, Subcommand};
use looma::{guard, store::Store};
use std::{io::IsTerminal, path::PathBuf};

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
}
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "looma=info".into());
    if std::io::stdout().is_terminal() {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    } else {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init();
    }
    let args = Cli::parse();
    let cfg = looma::config::Config::load(&args.config)?;
    let db = &cfg.service.database;
    // Keeps the db lock guard alive for the duration of main
    let _lock = if matches!(args.command, Command::Run) {
        Some(guard::acquire(db).with_context(|| format!("locking state for {}", db.display()))?)
    } else {
        None
    };
    let store = Store::open(db)
        .await
        .with_context(|| format!("opening or migrating state database {}", db.display()))?;
    let engine = setup_engine(cfg, store).await?;
    if matches!(args.command, Command::Doctor) {
        println!("Configuration, Linear, GitHub and Docker Sandboxes checks passed");
        return Ok(());
    }
    let stop = tokio_util::sync::CancellationToken::new();
    let shutdown = stop.clone();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::spawn(async move {
        tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
        shutdown.cancel();
    });
    engine.run(stop).await
}

async fn setup_engine(
    cfg: looma::config::Config,
    store: Store,
) -> anyhow::Result<looma::engine::Engine> {
    use looma::{agents, engine::Engine, github::Github, linear::Linear};
    use looma::{sandbox::Sandbox, workspace::Git};
    use std::sync::Arc;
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
    let secrets = vec![cfg.linear.client_secret.clone(), cfg.github.token.clone()];
    Engine::with_git(
        cfg,
        store,
        linear,
        github,
        Arc::new(agents::Codex::new(sandbox)),
        secrets,
        git,
    )
    .await
}
