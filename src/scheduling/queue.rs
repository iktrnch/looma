//! Apalis transport and delivery ownership.
use super::Store;
use anyhow::Result;
use apalis::prelude::{BackendExt, TaskBuilder, WorkerBuilder, WorkerBuilderExt};
use apalis_sqlite::{Config, SqliteStorage};
use serde::{Deserialize, Serialize};
use sqlx::query;
use std::time::Duration;
use uuid::Uuid;

const QUEUE: &str = "looma-issues-v3";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Dispatch {
    pub issue: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    wake_id: String,
}

impl Dispatch {
    pub fn new(issue: String) -> Self {
        Self {
            issue,
            wake_id: Uuid::new_v4().to_string(),
        }
    }

    pub fn refresh(&mut self) {
        self.wake_id = Uuid::new_v4().to_string();
    }
}

impl Store {
    pub(crate) async fn run_worker<F, Fut>(&self, concurrency: usize, handle: F) -> Result<()>
    where
        F: Fn(Dispatch) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        WorkerBuilder::new(format!("looma-{}", Uuid::new_v4()))
            .backend(self.queue().poll_with_interval(Duration::from_millis(250)))
            .concurrency(concurrency)
            .build(move |task: Dispatch| {
                let result = handle(task);
                async move { result.await.map_err(std::io::Error::other) }
            })
            .run()
            .await?;
        Ok(())
    }

    fn queue(&self) -> SqliteStorage<Dispatch> {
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
