//! Shared fixtures for unit tests.

use sqlx::sqlite::SqlitePoolOptions;
use sqlx::SqlitePool;

/// An empty in-memory database.
///
/// Every connection to `sqlite::memory:` opens its own private database, so
/// the pool is limited to one connection; otherwise a query could land on a
/// second, empty database whenever the first connection is busy.
pub(crate) async fn memory_pool() -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("in-memory SQLite should open")
}

/// An in-memory database with every migration applied.
pub(crate) async fn migrated_memory_pool() -> SqlitePool {
    let pool = memory_pool().await;
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("migrations should apply to an empty database");
    pool
}
