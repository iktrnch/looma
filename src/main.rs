use anyhow::Context;
use clap::{Parser, Subcommand};
use looma::{
    engine::guard,
    scheduling::Store,
    setup::{Installation, Mode},
};
use std::{io::IsTerminal, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "Looma autonomous software developer")]
struct Cli {
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,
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
    tracing_subscriber::fmt()
        .with_ansi(std::io::stdout().is_terminal())
        .with_target(false)
        .with_env_filter(filter)
        .init();
    let args = Cli::parse();
    let legacy = PathBuf::from("settings.toml");
    let root = std::env::var_os("LOOMA_SETUP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".looma"));
    let config = if let Some(path) = args.config {
        path
    } else if matches!(args.command, Command::Doctor) && !root.join("complete").try_exists()? {
        legacy
    } else {
        match Installation::open(root)?
            .mode(&legacy, &looma::config::Service::default().database)?
        {
            Mode::Operations(path) => path,
            Mode::Setup(setup) => {
                return setup
                    .serve(std::env::var_os("LOOMA_CONTAINER").is_some())
                    .await;
            }
        }
    };
    let cfg = looma::config::Config::load(&config)?;
    let listen = cfg.service.listen;
    anyhow::ensure!(
        !cfg.linear.webhook_secret.trim().is_empty(),
        "configure linear.webhook_secret before running Looma"
    );
    let github_webhook = (cfg.github.webhook_secret.clone(), cfg.repositories.clone());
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
    let (engine, linear) = doctor(cfg, store).await?;
    println!("Configuration, Linear, GitHub and Docker Sandboxes checks passed");
    if matches!(args.command, Command::Doctor) {
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("binding webhook listener at {listen}"))?;
    tracing::info!(address = %listener.local_addr()?, "Listening for webhooks");
    let stop = tokio_util::sync::CancellationToken::new();
    let shutdown = stop.clone();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::spawn(async move {
        tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
        shutdown.cancel();
    });
    let server = axum::serve(
        listener,
        looma::linear::webhook_router(linear, engine.event_sender()).merge(
            looma::git::github_webhook_router(
                github_webhook.0,
                github_webhook.1,
                engine.github_event_sender(),
            ),
        ),
    )
    .with_graceful_shutdown(stop.clone().cancelled_owned());
    tokio::select! {
        result = engine.run(stop) => result,
        result = server => Ok(result?),
    }
}

async fn doctor(
    mut cfg: looma::config::Config,
    store: Store,
) -> anyhow::Result<(
    looma::engine::Engine,
    std::sync::Arc<looma::linear::LinearClient>,
)> {
    use looma::{
        agent::{Codex, sandbox::Sandbox},
        engine::Engine,
        git::Git,
        linear::LinearClient,
    };
    use std::sync::Arc;
    let sandbox = Sandbox::new(&cfg.sandbox.socket)?;
    sandbox
        .check()
        .await
        .context("checking the local Docker Sandboxes API")?;
    cfg.sandbox.credential = sandbox
        .resolve_credential(&cfg.sandbox.credential)
        .await
        .context("checking Docker-managed Codex authentication")?;
    let linear = Arc::new(
        LinearClient::new(
            cfg.linear.client_id.clone(),
            cfg.linear.client_secret.clone(),
        )
        .await?
        .with_webhook_secret(cfg.linear.webhook_secret.clone())
        .with_session_store(store.clone())
        .await?,
    );
    for r in &cfg.repositories {
        cfg.linear.validate_team(
            &r.linear_team_id,
            &linear.workflow_states(&r.linear_team_id).await?,
        )?;
        if r.required_checks.is_empty() {
            eprintln!(
                "{}: no required CI checks configured. Independent review and human merge still required.",
                r.github_repo
            );
        }
        if !r.linear_project_id.is_empty() {
            let project = linear
                .project(&r.linear_project_id)
                .await
                .with_context(|| format!("checking Linear scope for {}", r.key))?;
            anyhow::ensure!(
                project.id == r.linear_project_id && project.archived_at.is_none(),
                "expected active Linear project ID for {}",
                r.key
            );
            anyhow::ensure!(
                project.teams.iter().any(|team| team.id == r.linear_team_id),
                "team outside configured Linear project for {}",
                r.key
            );
        }
    }
    let git = Git::for_sandbox(&cfg, sandbox.clone())?;
    let secrets = vec![
        cfg.linear.client_secret.clone(),
        cfg.linear.webhook_secret.clone(),
        cfg.github.webhook_secret.clone(),
    ];
    let codex = Arc::new(Codex::new(sandbox));
    let engine = Engine::with_git(cfg, store, linear.clone(), codex, secrets, git).await?;
    Ok((engine, linear))
}
