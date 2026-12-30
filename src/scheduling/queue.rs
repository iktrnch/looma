//! Durable ownership and retry accounting for one delivery per issue.
use super::{Store, signals::Order};
use anyhow::Result;
use sqlx::query;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub(crate) struct Dispatch {
    pub issue: String,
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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Completed,
    Deferred,
    Failed,
}

pub(super) struct Claim {
    id: String,
    attempts: i64,
    pub task: Dispatch,
}

impl Store {
    pub(super) async fn enqueue(
        &self,
        due: impl FnOnce() -> Vec<(Order, Dispatch)>,
        attempts: usize,
        maintenance: bool,
    ) -> Result<()> {
        // An acknowledgement must not exhaust a row after we snapshot its wake.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut changed = false;
        for ((priority, is_new, created, _), task) in due() {
            let result = query(
                "INSERT INTO deliveries(issue, id, wake_id, priority, is_new, issue_created, max_attempts)
                 VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(issue) DO UPDATE SET
                    id=excluded.id, wake_id=excluded.wake_id, priority=excluded.priority,
                    is_new=excluded.is_new, issue_created=excluded.issue_created,
                    status='Pending', attempts=0, max_attempts=excluded.max_attempts,
                    created_at=excluded.created_at
                 WHERE status='Completed' OR
                    (status='Exhausted' AND (? OR wake_id<>excluded.wake_id))",
            )
            .bind(&task.issue)
            .bind(Uuid::new_v4().to_string())
            .bind(&task.wake_id)
            .bind(i64::from(priority))
            .bind(is_new)
            .bind(created)
            .bind(attempts as i64)
            .bind(maintenance)
            .execute(&mut *tx)
            .await?;
            changed |= result.rows_affected() != 0;
        }
        tx.commit().await?;
        if changed {
            self.ready.notify_one();
        }
        Ok(())
    }

    pub(super) async fn claim(&self) -> Result<Option<Claim>> {
        let row = sqlx::query_as::<_, (String, i64, String, String)>(
            "UPDATE deliveries SET status='Running'
             WHERE issue=(SELECT issue FROM deliveries WHERE status='Pending'
                          ORDER BY priority, is_new, issue_created, issue LIMIT 1)
             RETURNING id, attempts, issue, wake_id",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(id, attempts, issue, wake_id)| Claim {
            id,
            attempts,
            task: Dispatch { issue, wake_id },
        }))
    }

    pub(super) async fn acknowledge(&self, claim: &Claim, outcome: Outcome) -> Result<()> {
        query(
            "UPDATE deliveries SET attempts=attempts+?1,
                status=CASE WHEN ?2 THEN 'Completed'
                            WHEN attempts+?1 >= max_attempts THEN 'Exhausted'
                            ELSE 'Pending' END
             WHERE id=?3 AND status='Running' AND attempts=?4",
        )
        .bind(outcome != Outcome::Deferred)
        .bind(outcome == Outcome::Completed)
        .bind(&claim.id)
        .bind(claim.attempts)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // Only the controller holding the daemon lock can reclaim unacknowledged work.
    pub(crate) async fn recover_deliveries(&self) -> Result<()> {
        query("UPDATE deliveries SET status='Pending' WHERE status='Running'")
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
