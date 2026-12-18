use clap::{Parser, Subcommand};
use std::path::PathBuf;
#[derive(Parser)]
#[command(version, about = "Twillom software factory")]
struct Cli {
    #[arg(short, long, global = true, default_value = "factory.toml")]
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
                .unwrap_or_else(|_| "twillom=info,factory=info".into()),
        )
        .init();
    let args = Cli::parse();
    let cfg = twillom::config::Config::load(&args.config)?;
    let db = &cfg.service.database;
    use std::sync::Arc;
    use twillom::{agents, engine::Engine, github::Github, guard, linear::Linear, store::Store};
    let _lock = if matches!(args.command, Command::Run) {
        Some(guard::acquire(db)?)
    } else {
        None
    };
    let store = Store::open(db).await?;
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
            let keys = cfg.credentials()?;
            let linear = Linear::new(keys[0].clone(), cfg.linear.required_label.clone())?;
            for r in &cfg.repositories {
                linear
                    .project(&r.linear_project_id, &r.linear_team_id)
                    .await?;
            }
            let github = Github::new(keys[1].clone())?;
            let engine = Engine::new(
                cfg,
                store.clone(),
                Arc::new(linear),
                Arc::new(github),
                Arc::new(agents::Cli),
                keys,
            )
            .await?;
            if matches!(args.command, Command::Doctor) {
                println!("Configuration, sandbox, Git and API checks passed");
                return Ok(());
            }
            store.recover().await?;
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
