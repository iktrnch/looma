use crate::{
    domain::{Agent, Role},
    job::*,
};
use anyhow::{Result, ensure};
use sqlx::{
    SqlitePool, query, query_scalar,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous},
};
use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    instance: String,
}
impl Store {
    pub async fn open(path: &Path) -> Result<Self> {
        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .synchronous(SqliteSynchronous::Full)
                .busy_timeout(Duration::from_secs(10)),
        )
        .await?;
        sqlx::migrate!().run(&pool).await?;
        Ok(Self {
            pool,
            instance: Uuid::new_v4().to_string(),
        })
    }
    pub async fn deployment(&self) -> Result<String> {
        query("INSERT OR IGNORE INTO controller (id,deployment) VALUES(1,?)")
            .bind(Uuid::new_v4().to_string())
            .execute(&self.pool)
            .await?;
        Ok(query_scalar("SELECT deployment FROM controller WHERE id=1")
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn recover(&self) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        query("UPDATE jobs SET data=json_set(data,'$.interrupted',json('true')) WHERE EXISTS(SELECT 1 FROM attempts a WHERE a.issue=jobs.issue AND a.generation=jobs.generation AND a.ended IS NULL)").execute(&mut *tx).await?;
        query("UPDATE attempts SET status='interrupted',ended=? WHERE ended IS NULL")
            .bind(now())
            .execute(&mut *tx)
            .await?;
        query("DELETE FROM leases").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn reserve(&self, id: &str, max: usize, ttl: u64) -> Result<bool> {
        Ok(query("INSERT OR IGNORE INTO leases(issue,instance,heartbeat,expires) SELECT ?,?,?,? WHERE (SELECT count(*) FROM leases) < ? AND (SELECT paused=0 FROM control) AND NOT EXISTS (SELECT 1 FROM cancellations WHERE issue=?)")
 .bind(id).bind(&self.instance).bind(now()).bind(now()+ttl as i64).bind(max as i64).bind(id).execute(&self.pool).await?.rows_affected()==1)
    }
    pub async fn beat(&self, ttl: u64) -> Result<()> {
        query("UPDATE leases SET heartbeat=?,expires=? WHERE instance=?")
            .bind(now())
            .bind(now() + ttl as i64)
            .bind(&self.instance)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
    pub async fn release(&self, id: &str) -> Result<()> {
        ensure!(
            query("DELETE FROM leases WHERE issue=? AND instance=?")
                .bind(id)
                .bind(&self.instance)
                .execute(&self.pool)
                .await?
                .rows_affected()
                == 1,
            "lost execution lease"
        );
        Ok(())
    }
    pub async fn paused(&self) -> Result<bool> {
        Ok(query_scalar("SELECT paused FROM control")
            .fetch_one(&self.pool)
            .await?)
    }
    pub async fn pause(&self, value: bool, cancel: bool) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        query("UPDATE control SET paused=?")
            .bind(value)
            .execute(&mut *tx)
            .await?;
        if cancel {
            query("UPDATE leases SET interrupt=1")
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    pub async fn cancel(&self, id: &str) -> Result<()> {
        query("INSERT OR IGNORE INTO cancellations VALUES(?)")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
    pub async fn cancelled(&self, id: &str) -> Result<bool> {
        Ok(
            query_scalar("SELECT EXISTS(SELECT 1 FROM cancellations WHERE issue=?)")
                .bind(id)
                .fetch_one(&self.pool)
                .await?,
        )
    }
    pub async fn interrupt(&self, id: &str) -> Result<bool> {
        Ok(query_scalar("SELECT COALESCE((SELECT interrupt FROM leases WHERE issue=? AND instance=?),1) OR EXISTS(SELECT 1 FROM cancellations WHERE issue=?)").bind(id).bind(&self.instance).bind(id).fetch_one(&self.pool).await?)
    }
    pub async fn defer(&self, source: &str, until: i64) -> Result<()> {
        query("INSERT INTO cooldowns(source,until) VALUES(?,?) ON CONFLICT(source) DO UPDATE SET until=max(until,excluded.until)").bind(source).bind(until).execute(&self.pool).await?;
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
    pub async fn active(&self) -> Result<std::collections::HashSet<String>> {
        Ok(query_scalar("SELECT issue FROM leases")
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .collect())
    }
    pub async fn jobs(&self) -> Result<Vec<Job>> {
        query_scalar::<_, String>(
            "SELECT data FROM jobs j WHERE generation=(SELECT max(generation) FROM jobs WHERE issue=j.issue)",
        )
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|s| Ok(serde_json::from_str(s)?))
        .collect()
    }
    pub async fn save(&self, j: &Job) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let phase = format!("{:?}", j.phase);
        query("INSERT INTO transitions(issue,generation,phase,at) SELECT ?,?,?,? WHERE COALESCE((SELECT phase FROM transitions WHERE issue=? AND generation=? ORDER BY id DESC LIMIT 1),'')<>?")
 .bind(&j.issue.id).bind(j.generation).bind(&phase).bind(now()).bind(&j.issue.id).bind(j.generation).bind(phase).execute(&mut *tx).await?;
        query("INSERT OR REPLACE INTO jobs VALUES(?,?,?)")
            .bind(&j.issue.id)
            .bind(j.generation)
            .bind(serde_json::to_string(j)?)
            .execute(&mut *tx)
            .await?;
        if let Some(e) = &j.evidence {
            query("INSERT OR REPLACE INTO reviews VALUES(?,?,?,?,?)")
                .bind(&e.id)
                .bind(&j.issue.id)
                .bind(j.generation)
                .bind(e.round)
                .bind(serde_json::to_string(e)?)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(n) = &j.pending {
            query("INSERT OR IGNORE INTO publications VALUES(?,?,?,?,NULL,'pending')")
                .bind(&n.marker)
                .bind(&j.issue.id)
                .bind(j.generation)
                .bind(&n.body)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    pub async fn delivered(&self, id: &str, remote: &str) -> Result<()> {
        query("UPDATE publications SET external_id=?,delivery='delivered' WHERE id=?")
            .bind(remote)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
    pub async fn begin(&self, j: &Job, role: Role, a: &Agent, id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        ensure!(
            query("UPDATE leases SET attempt=? WHERE issue=? AND instance=? AND interrupt=0 AND NOT EXISTS(SELECT 1 FROM cancellations WHERE issue=leases.issue)")
                .bind(id)
                .bind(&j.issue.id)
                .bind(&self.instance)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                == 1,
            crate::domain::Fault::Cancelled
        );
        query("INSERT INTO attempts(id,issue,generation,role,provider,model,started,status) VALUES(?,?,?,?,?,?,?,'running') ON CONFLICT(id) DO UPDATE SET status='running',ended=NULL,error=NULL").bind(id).bind(&j.issue.id).bind(j.generation).bind(format!("{role:?}")).bind("Codex").bind(&a.model).bind(now()).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn finish(
        &self,
        job: &Job,
        id: &str,
        session: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        query("UPDATE jobs SET data=? WHERE issue=? AND generation=?")
            .bind(serde_json::to_string(job)?)
            .bind(&job.issue.id)
            .bind(job.generation)
            .execute(&mut *tx)
            .await?;
        query("UPDATE attempts SET ended=?,status=?,session=?,error=? WHERE id=?")
            .bind(now())
            .bind(if error.is_some() {
                "failed"
            } else {
                "finished"
            })
            .bind(session)
            .bind(error)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn status(&self) -> Result<serde_json::Value> {
        let mut jobs = vec![];
        for j in self.jobs().await? {
            let attempts: i64 =
                query_scalar("SELECT count(*) FROM attempts WHERE issue=? AND generation=?")
                    .bind(&j.issue.id)
                    .bind(j.generation)
                    .fetch_one(&self.pool)
                    .await?;
            jobs.push(serde_json::json!({"id":j.issue.id,"identifier":j.issue.identifier,"repository":j.repository,"generation":j.generation,"phase":j.phase,"stage":j.stage,"pr":j.pr,"review_round":j.round,"attempts":attempts,"reason":j.reason,"next_retry":j.next,"cancelled":self.cancelled(&j.issue.id).await?,"pending":j.pending.map(|n|n.marker)}))
        }
        Ok(serde_json::json!({"paused":self.paused().await?,"jobs":jobs}))
    }
}
