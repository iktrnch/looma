//! One controller drives all deliveries. Dropping the worker aborts its tasks.
use super::{Dispatch, Outcome, Store, now};
use anyhow::{Context, Result};
use std::{collections::HashMap, time::Duration};
use tokio::task::JoinSet;

impl Store {
    pub(crate) async fn run_worker<F, Fut>(&self, concurrency: usize, handle: F) -> Result<()>
    where
        F: FnOnce(Dispatch) -> Fut + Clone + Send + 'static,
        Fut: Future<Output = Result<Outcome>> + Send + 'static,
    {
        let mut tasks = JoinSet::new();
        // Keep claims outside the tasks so even a panic gets an acknowledgement.
        let mut claims = HashMap::new();
        loop {
            let mut cooldown = None;
            while tasks.len() < concurrency {
                if let Some(until) = self.cooldown("control").await? {
                    cooldown = Some(Duration::from_secs((until - now()).max(0) as u64));
                    break;
                }
                let Some(claim) = self.claim().await.context("claiming issue delivery")? else {
                    break;
                };
                let task = claim.task.clone();
                let handle = handle.clone();
                let id = tasks
                    .spawn(async move { handle(task).await.unwrap_or(Outcome::Failed) })
                    .id();
                claims.insert(id, claim);
            }

            let result = tokio::select! {
                Some(result) = tasks.join_next_with_id(), if !tasks.is_empty() => result,
                _ = tokio::time::sleep(cooldown.unwrap_or_default()), if cooldown.is_some() => continue,
                _ = self.ready.notified(), if tasks.len() < concurrency => continue,
            };
            let (id, outcome) = result.unwrap_or_else(|error| {
                tracing::error!(task = %error.id(), "Issue delivery task terminated unexpectedly");
                (error.id(), Outcome::Failed)
            });
            let claim = claims.remove(&id).expect("task without delivery claim");
            self.acknowledge(&claim, outcome)
                .await
                .context("acknowledging issue delivery")?;
        }
    }
}
