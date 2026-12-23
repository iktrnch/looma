//! SQLite workflow checkpoints and Apalis queue setup.
use super::job::Job;
use anyhow::Result;
use apalis::prelude::TaskBuilder;
use apalis_sqlite::{Config, SqliteStorage};
use serde::{Deserialize, Serialize};
use sqlx::{
    SqlitePool, query, query_scalar,
    sqlite::{SqliteConnectOptions, SqliteJournalMode},
};
use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const QUEUE: &str = "looma-issues-v3";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Dispatch {
    pub issue: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    wake_id: String,
}

impl Dispatch {
    pub fn new(issue: String) -> Self {
        Self {
            issue,
            wake_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    pub fn refresh(&mut self) {
        self.wake_id = uuid::Uuid::new_v4().to_string();
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
}

impl Store {
    pub async fn open(path: &Path) -> Result<Self> {
        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(Duration::from_secs(10)),
        )
        .await?;
        sqlx::migrate!().run(&pool).await?;
        let mut migrations = SqliteStorage::<()>::migrations();
        migrations.dangerous_set_table_name("_apalis_migrations");
        migrations.run(&pool).await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub(super) async fn deployment(&self) -> Result<String> {
        query("INSERT OR IGNORE INTO controller (id,deployment) VALUES(1,?)")
            .bind(uuid::Uuid::new_v4().to_string())
            .execute(&self.pool)
            .await?;
        Ok(query_scalar("SELECT deployment FROM controller WHERE id=1")
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn defer(&self, source: &str, until: i64) -> Result<()> {
        query("INSERT INTO cooldowns(source,until) VALUES(?,?) ON CONFLICT(source) DO UPDATE SET until=max(until,excluded.until)")
            .bind(source).bind(until).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn cooldown(&self, source: &str) -> Result<Option<i64>> {
        Ok(
            query_scalar("SELECT until FROM cooldowns WHERE source=? AND until>?")
                .bind(source)
                .bind(now())
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub(super) async fn jobs(&self) -> Result<Vec<Job>> {
        query_scalar::<_, String>("SELECT data FROM checkpoints")
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|data| Ok(serde_json::from_str(data)?))
            .collect()
    }

    pub(super) async fn checkpoint(&self, issue: &str) -> Result<Option<Job>> {
        query_scalar::<_, String>("SELECT data FROM checkpoints WHERE issue=?")
            .bind(issue)
            .fetch_optional(&self.pool)
            .await?
            .map(|data| serde_json::from_str(&data).map_err(Into::into))
            .transpose()
    }

    pub(super) async fn save(&self, job: &Job) -> Result<()> {
        query("INSERT INTO checkpoints (issue,data) VALUES(?,?) ON CONFLICT(issue) DO UPDATE SET data=excluded.data")
            .bind(&job.issue.id).bind(serde_json::to_string(job)?).execute(&self.pool).await?;
        Ok(())
    }

    pub(super) fn queue(&self) -> SqliteStorage<Dispatch> {
        SqliteStorage::new(&self.pool).with_config(
            Config::default()
                .queue(QUEUE)
                .batch_size(1)
                .heartbeat_interval(Duration::from_secs(2))
                .missed_heartbeats(3),
        )
    }

    pub(super) async fn enqueue(
        &self,
        due: impl FnOnce() -> Vec<Dispatch>,
        attempts: usize,
        maintenance: bool,
    ) -> Result<()> {
        // An acknowledgement must not exhaust a row after we snapshot its wake.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let dispatches = due();
        if dispatches.is_empty() {
            tx.rollback().await?;
            return Ok(());
        }
        let tasks = dispatches
            .iter()
            .enumerate()
            .map(|(index, task)| {
                Ok(TaskBuilder::new(serde_json::to_vec(task)?)
                    .idempotency_key(task.issue.clone())
                    .priority(dispatches.len() - index)
                    .max_attempts(attempts)
                    .build())
            })
            .collect::<Result<Vec<_>>>()?;
        query("DELETE FROM Jobs WHERE job_type=? AND status='Done'")
            .bind(QUEUE)
            .execute(&mut *tx)
            .await?;
        for (dispatch, task) in dispatches.iter().zip(&tasks) {
            // A restored wake carries the same payload as its exhausted delivery.
            query(
                "DELETE FROM Jobs WHERE job_type=? AND idempotency_key=? AND
                (status='Killed' OR (status='Failed' AND attempts>=max_attempts))
                AND (? OR job<>?)",
            )
            .bind(QUEUE)
            .bind(&dispatch.issue)
            .bind(maintenance)
            .bind(&task.args)
            .execute(&mut *tx)
            .await?;
        }
        apalis_sqlite::queries::push_tasks(&mut tx, QUEUE, &tasks).await?;
        tx.commit().await?;
        Ok(())
    }
}
