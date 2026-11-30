use sqlx::SqlitePool;

pub(crate) async fn pending_result(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<Option<String>>, sqlx::Error> {
    sqlx::query_scalar("SELECT result FROM scheduled_operations WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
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

pub(crate) async fn result_for_cancellation(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(Option<String>,)>, sqlx::Error> {
    sqlx::query_as("SELECT result FROM scheduled_operations WHERE id = ? LIMIT 1")
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub(crate) async fn cancel(
    pool: &SqlitePool,
    id: &str,
    result: &str,
    cancelled_at: &str,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query("UPDATE scheduled_operations SET result = ?, cancelled_at = ? WHERE id = ?")
        .bind(result)
        .bind(cancelled_at)
        .bind(id)
        .execute(pool)
        .await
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
    sqlx::query_as("SELECT id, client_id, operation_type, operation_mode, scheduled_time, created_at, result FROM scheduled_operations WHERE (result IS NULL OR result = 'pending') ORDER BY scheduled_time ASC")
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
