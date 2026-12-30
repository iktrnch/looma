//! One controller drives all deliveries. Dropping the worker aborts its tasks.
use super::{Dispatch, Store};
use anyhow::{Context, Result};
use std::collections::HashMap;
use tokio::task::JoinSet;

impl Store {
    pub(crate) async fn run_worker<F, Fut>(&self, concurrency: usize, handle: F) -> Result<()>
    where
        F: FnOnce(Dispatch) -> Fut + Clone + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let mut tasks = JoinSet::new();
        // Keep claims outside the tasks so even a panic gets an acknowledgement.
        let mut claims = HashMap::new();
        loop {
            while tasks.len() < concurrency {
                let Some(claim) = self.claim().await.context("claiming issue delivery")? else {
                    break;
                };
                let task = claim.task.clone();
                let handle = handle.clone();
                let id = tasks.spawn(async move { handle(task).await.is_ok() }).id();
                claims.insert(id, claim);
            }

            let result = tokio::select! {
                Some(result) = tasks.join_next_with_id(), if !tasks.is_empty() => result,
                _ = self.ready.notified(), if tasks.len() < concurrency => continue,
            };
            let (id, success) = result.unwrap_or_else(|error| {
                tracing::error!(task = %error.id(), "Issue delivery task terminated unexpectedly");
                (error.id(), false)
            });
            let claim = claims.remove(&id).expect("task without delivery claim");
            self.acknowledge(&claim, success)
                .await
                .context("acknowledging issue delivery")?;
        }
    }
}
