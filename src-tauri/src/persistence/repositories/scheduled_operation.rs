use sqlx::SqlitePool;

/// SQL predicate for operations that have not run, been cancelled, or failed.
const PENDING: &str = "(result IS NULL OR result = 'pending')";

/// Atomically move a pending operation to `running`.
///
/// Returns `false` when the operation was cancelled (or otherwise finalized)
/// first, so the caller must not execute it.
pub(crate) async fn claim_pending(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
    let claimed = sqlx::query(&format!(
        "UPDATE scheduled_operations SET result = 'running' WHERE id = ? AND {PENDING}"
    ))
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(claimed == 1)
}

pub(crate) async fn update_result(
    pool: &SqlitePool,
    id: &str,
    result: &str,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query("UPDATE scheduled_operations SET result = ? WHERE id = ?")
        .bind(result)
        .bind(id)
        .execute(pool)
        .await
}

/// Outcome of a cancellation attempt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Cancellation {
    Cancelled,
    NotFound,
    /// The operation already started, finished, failed, or was cancelled.
    Finalized,
}

/// Cancel an operation only while it is still pending, so a cancellation can
/// never be reported for an action the runner has already claimed.
pub(crate) async fn cancel(
    pool: &SqlitePool,
    id: &str,
    result: &str,
    cancelled_at: &str,
) -> Result<Cancellation, sqlx::Error> {
    let cancelled = sqlx::query(&format!(
        "UPDATE scheduled_operations SET result = ?, cancelled_at = ? WHERE id = ? AND {PENDING}"
    ))
    .bind(result)
    .bind(cancelled_at)
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    if cancelled == 1 {
        return Ok(Cancellation::Cancelled);
    }
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM scheduled_operations WHERE id = ?)")
            .bind(id)
            .fetch_one(pool)
            .await?;
    Ok(if exists {
        Cancellation::Finalized
    } else {
        Cancellation::NotFound
    })
}

/// Fail every operation a previous server process left pending or running.
///
/// Scheduled actions live in in-process timers, so none survive a restart.
/// They are failed rather than replayed: powering a client off at an
/// arbitrary later time is worse than reporting that the action never ran.
pub(crate) async fn fail_interrupted(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(&format!(
        "UPDATE scheduled_operations SET result = 'failed: interrupted by a server restart' \
         WHERE {PENDING} OR result = 'running'"
    ))
    .execute(pool)
    .await?
    .rows_affected())
}

pub(crate) type ScheduledOperationRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
);

pub(crate) async fn list_pending(
    pool: &SqlitePool,
) -> Result<Vec<ScheduledOperationRow>, sqlx::Error> {
    sqlx::query_as(&format!("SELECT id, client_id, operation_type, operation_mode, scheduled_time, created_at, result FROM scheduled_operations WHERE {PENDING} ORDER BY scheduled_time ASC"))
        .fetch_all(pool)
        .await
}

pub(crate) struct NewScheduledOperation<'a> {
    pub id: &'a str,
    pub client_id: &'a str,
    pub operation_type: &'a str,
    pub mode: &'a str,
    pub scheduled_time: &'a str,
    pub created_at: &'a str,
}

pub(crate) async fn insert(
    pool: &SqlitePool,
    operation: NewScheduledOperation<'_>,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    let NewScheduledOperation {
        id,
        client_id,
        operation_type,
        mode,
        scheduled_time,
        created_at,
    } = operation;
    sqlx::query(
                "INSERT INTO scheduled_operations (id, client_id, operation_type, operation_mode, scheduled_time, created_at) VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(client_id)
            .bind(operation_type)
            .bind(mode)
            .bind(scheduled_time)
            .bind(created_at)
            .execute(pool)
            .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool_with(operations: &[(&str, Option<&str>)]) -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, created_at, updated_at) VALUES ('c', 'PC001', '02:00:00:00:00:01', '192.0.2.10', 'tank/img', '', '')")
            .execute(&pool)
            .await
            .unwrap();
        for (id, result) in operations {
            insert(
                &pool,
                NewScheduledOperation {
                    id,
                    client_id: "c",
                    operation_type: "shutdown",
                    mode: "graceful",
                    scheduled_time: "2026-01-01T00:00:00Z",
                    created_at: "2026-01-01T00:00:00Z",
                },
            )
            .await
            .unwrap();
            update_result(&pool, id, result.unwrap_or("pending"))
                .await
                .unwrap();
        }
        pool
    }

    async fn result(pool: &SqlitePool, id: &str) -> String {
        sqlx::query_scalar("SELECT result FROM scheduled_operations WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn cancel_and_run_cannot_both_win() {
        let pool = pool_with(&[("claimed", None), ("cancelled", None)]).await;

        assert!(claim_pending(&pool, "claimed").await.unwrap());
        assert_eq!(
            cancel(&pool, "claimed", "cancelled", "now").await.unwrap(),
            Cancellation::Finalized
        );
        assert_eq!(result(&pool, "claimed").await, "running");

        assert_eq!(
            cancel(&pool, "cancelled", "cancelled", "now")
                .await
                .unwrap(),
            Cancellation::Cancelled
        );
        assert!(!claim_pending(&pool, "cancelled").await.unwrap());
        assert_eq!(result(&pool, "cancelled").await, "cancelled");

        assert_eq!(
            cancel(&pool, "missing", "cancelled", "now").await.unwrap(),
            Cancellation::NotFound
        );
    }

    #[tokio::test]
    async fn restart_fails_only_operations_that_never_finished() {
        let pool = pool_with(&[
            ("pending", None),
            ("running", Some("running")),
            ("done", Some("success")),
            ("cancelled", Some("cancelled: user")),
        ])
        .await;

        assert_eq!(fail_interrupted(&pool).await.unwrap(), 2);

        for id in ["pending", "running"] {
            assert_eq!(
                result(&pool, id).await,
                "failed: interrupted by a server restart"
            );
        }
        assert_eq!(result(&pool, "done").await, "success");
        assert_eq!(result(&pool, "cancelled").await, "cancelled: user");
        assert!(list_pending(&pool).await.unwrap().is_empty());
    }
}
