//! Durable controller state and issue scheduling. Only this module owns the database.
mod queue;
mod signals;
#[cfg(test)]
mod testing;

pub(crate) use queue::Dispatch;
pub use signals::order;
pub(crate) use signals::{Signals, Wake};

use crate::engine::Job;
use anyhow::Result;
use apalis_sqlite::SqliteStorage;
use sqlx::{
    SqlitePool, query, query_scalar,
    sqlite::{SqliteConnectOptions, SqliteJournalMode},
};
use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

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

    /// Close the shared pool for all clones after stopping the controller.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    pub(crate) async fn deployment(&self) -> Result<String> {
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

    pub(crate) async fn jobs(&self) -> Result<Vec<Job>> {
        query_scalar::<_, String>("SELECT data FROM checkpoints")
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|data| Ok(serde_json::from_str(data)?))
            .collect()
    }

    pub(crate) async fn checkpoint(&self, issue: &str) -> Result<Option<Job>> {
        query_scalar::<_, String>("SELECT data FROM checkpoints WHERE issue=?")
            .bind(issue)
            .fetch_optional(&self.pool)
            .await?
            .map(|data| serde_json::from_str(&data).map_err(Into::into))
            .transpose()
    }

    pub(crate) async fn save(&self, job: &Job) -> Result<()> {
        query("INSERT INTO checkpoints (issue,data) VALUES(?,?) ON CONFLICT(issue) DO UPDATE SET data=excluded.data")
            .bind(&job.issue.id).bind(serde_json::to_string(job)?).execute(&self.pool).await?;
        Ok(())
    }

    pub(crate) async fn linear_sessions(&self) -> Result<Vec<(String, String)>> {
        Ok(
            sqlx::query_as("SELECT issue_id, session_id FROM linear_sessions")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub(crate) async fn save_linear_session(&self, issue: &str, session: &str) -> Result<()> {
        query("INSERT INTO linear_sessions(issue_id,session_id) VALUES(?,?) ON CONFLICT(issue_id) DO UPDATE SET session_id=excluded.session_id")
            .bind(issue).bind(session).execute(&self.pool).await?;
        Ok(())
    }
}
