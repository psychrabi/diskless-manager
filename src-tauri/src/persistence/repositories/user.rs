use crate::types::User;
use sqlx::{sqlite::SqliteQueryResult, SqlitePool};

pub(crate) async fn list(pool: &SqlitePool) -> Result<Vec<User>, sqlx::Error> {
    sqlx::query_as::<_, User>(
        r#"
        SELECT id, username, password_hash, role, session_version
        FROM users
        ORDER BY username
        "#,
    )
    .fetch_all(pool)
    .await
}

pub(crate) async fn get(pool: &SqlitePool, id: &str) -> Result<User, sqlx::Error> {
    sqlx::query_as::<_, User>(
        r#"
        SELECT id, username, password_hash, role, session_version
        FROM users
        WHERE id = ?
        "#,
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

pub(crate) async fn insert(
    pool: &SqlitePool,
    id: &str,
    username: &str,
    password_hash: &str,
    role: &str,
    now: &str,
) -> Result<SqliteQueryResult, sqlx::Error> {
    sqlx::query(
        r#"
        INSERT INTO users (id, username, password_hash, role, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(id)
    .bind(username)
    .bind(password_hash)
    .bind(role)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
}

// Keep the last-admin check inside each write so concurrent removals serialize.
pub(crate) async fn update(
    pool: &SqlitePool,
    id: &str,
    username: &str,
    role: &str,
    updated_at: &str,
) -> Result<SqliteQueryResult, sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE users
        SET username = ?, role = ?, updated_at = ?, session_version = session_version + 1
        WHERE id = ?
          AND (? = 'admin' OR role <> 'admin' OR EXISTS (
              SELECT 1 FROM users AS other WHERE other.role = 'admin' AND other.id <> users.id
          ))
        "#,
    )
    .bind(username)
    .bind(role)
    .bind(updated_at)
    .bind(id)
    .bind(role)
    .execute(pool)
    .await
}

pub(crate) async fn update_password(
    pool: &SqlitePool,
    id: &str,
    password_hash: &str,
    updated_at: &str,
) -> Result<SqliteQueryResult, sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE users
        SET password_hash = ?, updated_at = ?, session_version = session_version + 1
        WHERE id = ?
        "#,
    )
    .bind(password_hash)
    .bind(updated_at)
    .bind(id)
    .execute(pool)
    .await
}

pub(crate) async fn delete(pool: &SqlitePool, id: &str) -> Result<SqliteQueryResult, sqlx::Error> {
    sqlx::query(
        r#"
        DELETE FROM users
        WHERE id = ?
          AND (role <> 'admin' OR EXISTS (
              SELECT 1 FROM users AS other WHERE other.role = 'admin' AND other.id <> users.id
          ))
        "#,
    )
    .bind(id)
    .execute(pool)
    .await
}

pub(crate) async fn count(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await
}

pub(crate) async fn reset_session_versions(
    pool: &SqlitePool,
    version: i64,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query("UPDATE users SET session_version = ?")
        .bind(version)
        .execute(pool)
        .await
}

pub(crate) async fn count_admins(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE role = 'admin'")
        .fetch_one(pool)
        .await
}
