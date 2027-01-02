use crate::domain::{BootLogEntry, ClientId};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

/// Attempts kept for each client.
pub const MAX_ENTRIES: i64 = 100;
/// A client repeating the same failure within this time is one entry.
const REPEATED_FAILURE_SECONDS: i64 = 300;

/// What is known about one boot attempt.
pub struct BootOutcome<'a> {
    /// The handoff attempt, or `None` when the boot failed before one began.
    pub attempt_id: Option<&'a str>,
    pub started_at: i64,
    pub success: Option<bool>,
    pub duration_ms: Option<i64>,
    pub message: Option<&'a str>,
}

fn rfc3339(timestamp: i64) -> Result<String> {
    Ok(DateTime::from_timestamp(timestamp, 0)
        .context("invalid boot time")?
        .to_rfc3339())
}

#[derive(Clone)]
pub struct BootLogRepository {
    pool: SqlitePool,
}

impl BootLogRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Save the outcome of an attempt and drop the client's oldest entries.
    ///
    /// An attempt has one entry. A later confirmation replaces a failure, as a
    /// slow boot can outlast its window; the first failure keeps its message.
    pub async fn record(&self, client_id: &str, outcome: BootOutcome<'_>) -> Result<()> {
        let boot_time = rfc3339(outcome.started_at)?;
        let mut transaction = self.pool.begin().await?;
        if outcome.attempt_id.is_none() && outcome.success == Some(false) {
            let repeated = sqlx::query(
                "UPDATE boot_logs SET boot_time = ?1 WHERE id = ( \
                     SELECT id FROM boot_logs WHERE client_id = ?2 ORDER BY boot_time DESC LIMIT 1 \
                 ) AND id LIKE 'failure-%' AND message IS ?3 AND boot_time BETWEEN ?4 AND ?1",
            )
            .bind(&boot_time)
            .bind(client_id)
            .bind(outcome.message)
            .bind(rfc3339(outcome.started_at - REPEATED_FAILURE_SECONDS)?)
            .execute(&mut *transaction)
            .await
            .context("failed to update a repeated boot failure")?;
            if repeated.rows_affected() > 0 {
                transaction.commit().await?;
                return Ok(());
            }
        }
        let id = match outcome.attempt_id {
            Some(id) => id.to_owned(),
            None => format!("failure-{}", uuid::Uuid::new_v4().simple()),
        };
        sqlx::query(
            "INSERT INTO boot_logs (id, client_id, image_id, boot_time, success, duration_ms, message) \
             VALUES (?1, ?2, (SELECT i.id FROM images i JOIN clients c ON c.master IN (i.name, i.id) WHERE c.id = ?2), ?3, ?4, ?5, ?6) \
             ON CONFLICT(id) DO UPDATE SET success = excluded.success, \
                 duration_ms = excluded.duration_ms, message = excluded.message \
             WHERE excluded.success = 1 OR boot_logs.success IS NULL",
        )
        .bind(&id)
        .bind(client_id)
        .bind(&boot_time)
        .bind(outcome.success)
        .bind(outcome.duration_ms)
        .bind(outcome.message)
        .execute(&mut *transaction)
        .await
        .context("failed to save boot history")?;
        sqlx::query(
            "DELETE FROM boot_logs WHERE client_id = ?1 AND id NOT IN ( \
                 SELECT id FROM boot_logs WHERE client_id = ?1 ORDER BY boot_time DESC LIMIT ?2)",
        )
        .bind(client_id)
        .bind(MAX_ENTRIES)
        .execute(&mut *transaction)
        .await
        .context("failed to prune boot history")?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn list_for_client(
        &self,
        client_id: &ClientId,
        limit: i32,
    ) -> Result<Vec<BootLogEntry>> {
        let rows = sqlx::query_as::<
            _,
            (
                String,
                String,
                Option<String>,
                Option<String>,
                String,
                Option<bool>,
                Option<i64>,
                Option<String>,
            ),
        >(
            r#"
            SELECT b.id, b.client_id, b.image_id, i.name, b.boot_time, b.success, b.duration_ms, b.message
            FROM boot_logs b LEFT JOIN images i ON i.id = b.image_id
            WHERE b.client_id = ?
            ORDER BY b.boot_time DESC
            LIMIT ?
            "#,
        )
        .bind(client_id.as_str())
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .context("failed to query client boot history")?;

        Ok(rows
            .into_iter()
            .filter_map(
                |(
                    id,
                    client_id,
                    image_id,
                    image_name,
                    boot_time,
                    success,
                    duration_ms,
                    message,
                )| {
                    let boot_time = DateTime::parse_from_rfc3339(&boot_time)
                        .ok()?
                        .with_timezone(&Utc);

                    Some(BootLogEntry {
                        id,
                        client_id,
                        image_id,
                        image_name,
                        boot_time,
                        success,
                        duration_ms,
                        message,
                    })
                },
            )
            .collect())
    }
}
