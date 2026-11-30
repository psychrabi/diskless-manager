use sqlx::SqlitePool;

pub(crate) async fn snapshot(
    pool: &SqlitePool,
    path: &str,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query("VACUUM INTO ?").bind(path).execute(pool).await
}

pub(crate) async fn integrity_check(pool: &SqlitePool) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(pool)
        .await
}

pub(crate) async fn check_connection(
    pool: &SqlitePool,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query("SELECT 1").execute(pool).await
}

pub(crate) async fn schema_columns(
    pool: &SqlitePool,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT t.name, c.name FROM sqlite_schema t JOIN pragma_table_info(t.name) c WHERE t.type = 'table'")
        .fetch_all(pool)
        .await
}
