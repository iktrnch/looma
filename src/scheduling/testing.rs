//! Database faults and independent persistence checks used by controller tests.
use super::*;
use serde_json::{Value, json};

impl Store {
    pub(crate) async fn seed_delivery(&self, task: Dispatch, attempts: usize) {
        self.enqueue(|| vec![task], attempts, false).await.unwrap();
    }

    pub(crate) async fn stored_session(&self, issue: &str) -> Result<Option<String>> {
        Ok(
            query_scalar("SELECT session_id FROM linear_sessions WHERE issue_id=?")
                .bind(issue)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub(crate) async fn replace_checkpoint(&self, issue: &str, data: Value) {
        query("UPDATE checkpoints SET data=? WHERE issue=?")
            .bind(data.to_string())
            .bind(issue)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(crate) async fn expire_control(&self) {
        query("UPDATE cooldowns SET until=? WHERE source='control'")
            .bind(now() - 1)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(crate) async fn delivery(&self, issue: &str) -> Option<(String, String, i64)> {
        sqlx::query_as("SELECT id, status, attempts FROM deliveries WHERE issue=?")
            .bind(issue)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }

    pub(crate) async fn exhaust_delivery(&self, issue: &str) {
        query("UPDATE deliveries SET status='Exhausted', attempts=max_attempts WHERE issue=?")
            .bind(issue)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(crate) async fn exhausted_attempts(&self, issue: &str) -> i64 {
        query_scalar("SELECT attempts FROM deliveries WHERE issue=? AND status='Exhausted' AND attempts=max_attempts")
            .bind(issue).fetch_one(&self.pool).await.unwrap()
    }

    pub(crate) async fn failed_attempts(&self, id: &str) -> Vec<(i64, i64)> {
        sqlx::query_as(
            "SELECT attempts, max_attempts FROM failed_attempts WHERE id=? ORDER BY attempts",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    pub(crate) async fn seed_legacy_jobs(db: &Path, issue: &str, mut data: Value) {
        use std::fs;
        let migrations = tempfile::tempdir().unwrap();
        for file in fs::read_dir("migrations").unwrap() {
            let file = file.unwrap();
            if !file.file_name().to_string_lossy().starts_with("0008") {
                fs::copy(file.path(), migrations.path().join(file.file_name())).unwrap();
            }
        }
        let pool = sqlx::SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(db)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::migrate::Migrator::new(migrations.path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        for generation in [1, 2] {
            data["work"]["sandbox"] = json!(format!("worker-{generation}"));
            sqlx::query("INSERT INTO issue_jobs VALUES(?,?,?)")
                .bind(issue)
                .bind(generation)
                .bind(data.to_string())
                .execute(&pool)
                .await
                .unwrap();
        }
    }
    pub(crate) async fn stop_session_writes(&self) {
        sqlx::query(
            "CREATE TRIGGER unavailable BEFORE INSERT ON linear_sessions
         BEGIN SELECT RAISE(ABORT, 'session writes unavailable'); END",
        )
        .execute(&self.pool)
        .await
        .unwrap();
    }
    pub(crate) async fn resume_session_writes(&self) {
        sqlx::query("DROP TRIGGER unavailable")
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(crate) async fn hide_checkpoints(&self) {
        sqlx::query("ALTER TABLE checkpoints RENAME TO unavailable")
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(crate) async fn restore_checkpoints(&self) {
        sqlx::query("ALTER TABLE unavailable RENAME TO checkpoints")
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(crate) async fn reject_github_checkpoint(&self) {
        sqlx::query(
            "CREATE TRIGGER reject_github_checkpoint BEFORE UPDATE ON checkpoints
        WHEN json_array_length(NEW.data, '$.github_pending') > 0
        BEGIN SELECT RAISE(ABORT, 'checkpoint unavailable'); END",
        )
        .execute(&self.pool)
        .await
        .unwrap();
    }

    pub(crate) async fn allow_github_checkpoint(&self) {
        sqlx::query("DROP TRIGGER reject_github_checkpoint")
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(crate) async fn record_failed_attempts(&self) {
        sqlx::raw_sql(
            "CREATE TABLE failed_attempts (id TEXT, attempts INTEGER, max_attempts INTEGER);
         CREATE TRIGGER record_failed_attempt AFTER UPDATE OF attempts ON deliveries
         WHEN OLD.status='Running' AND NEW.status IN ('Pending', 'Exhausted') BEGIN
             INSERT INTO failed_attempts VALUES (NEW.id, NEW.attempts, NEW.max_attempts);
         END;",
        )
        .execute(&self.pool)
        .await
        .unwrap();
    }

    pub(crate) async fn reject_enqueue(&self) {
        sqlx::query("CREATE TRIGGER reject_enqueue BEFORE INSERT ON deliveries BEGIN SELECT RAISE(ABORT, 'queue unavailable'); END")
        .execute(&self.pool).await.unwrap();
    }

    pub(crate) async fn allow_enqueue(&self) {
        sqlx::query("DROP TRIGGER reject_enqueue")
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(crate) async fn reject_thread(&self) {
        sqlx::query("CREATE TRIGGER reject_thread BEFORE UPDATE ON checkpoints WHEN json_extract(NEW.data, '$.session') IS NOT NULL BEGIN SELECT RAISE(ABORT, 'disk write failed'); END")
        .execute(&self.pool).await.unwrap();
    }

    pub(crate) async fn allow_thread(&self) {
        sqlx::query("DROP TRIGGER reject_thread")
            .execute(&self.pool)
            .await
            .unwrap();
    }

    pub(crate) async fn reject_published(&self) {
        sqlx::query("CREATE TRIGGER reject_published BEFORE UPDATE ON checkpoints WHEN json_extract(NEW.data, '$.phase')='AwaitingCI' BEGIN SELECT RAISE(ABORT, 'checkpoint failed'); END")
        .execute(&self.pool).await.unwrap();
    }

    pub(crate) async fn allow_published(&self) {
        sqlx::query("DROP TRIGGER reject_published")
            .execute(&self.pool)
            .await
            .unwrap();
    }
}
