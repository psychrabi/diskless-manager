use sqlx::SqlitePool;

pub(crate) async fn configuration_rows(
    pool: &SqlitePool,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT key, value FROM app_config")
        .fetch_all(pool)
        .await
}

pub(crate) async fn upsert_configuration(
    pool: &SqlitePool,
    key: &str,
    value: &str,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query("INSERT INTO app_config (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(key)
.bind(value)
.execute(pool).await
}
