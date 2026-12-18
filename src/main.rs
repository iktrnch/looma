use anyhow::Context;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use twillom::engine::WorkflowSetupRequired;

mod doctor;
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
            let keys = cfg.credentials()?;
            let linear = Arc::new(Linear::new(
                keys[0].clone(),
                cfg.linear.required_label.clone(),
            )?);
            for r in &cfg.repositories {
                linear
                    .project(&r.linear_project_id, &r.linear_team_id)
                    .await
                    .with_context(|| {
                        format!(
                            "checking Linear project {} and team {} for repository {}",
                            r.linear_project_id, r.linear_team_id, r.key
                        )
                    })?;
            }
            let github = Arc::new(Github::new(keys[1].clone())?);
            let initialize = || {
                Engine::new(
                    cfg.clone(),
                    store.clone(),
                    linear.clone(),
                    github.clone(),
                    Arc::new(agents::Cli),
                    keys.clone(),
                )
            };
            let engine = match initialize().await {
                Err(error) if matches!(args.command, Command::Doctor) => {
                    let Some(setup) = error.downcast_ref::<WorkflowSetupRequired>() else {
                        return Err(error);
                    };
                    if !doctor::offer(setup)? {
                        return Err(error);
                    }
                    for (team, missing) in &setup.0 {
                        for status in &missing.0 {
                            let created = linear.ensure_workflow_status(team, status).await
                                .with_context(|| format!(
                                    "creating Linear status {:?} for team {team}. Rerun doctor to check which statuses still need setup",
                                    status.name
                                ))?;
                            if created {
                                println!("Created Linear status {:?} for team {team}", status.name);
                            }
                        }
                    }
                    initialize().await?
                }
                result => result?,
            };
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
