//! Screen consoles registered by booted clients: UltraVNC on Windows and
//! Diskless Client's own server on Linux.
//!
//! The client generates a fresh console password at each boot and
//! registers it here; the server never sends a console password to a client.
//! Registration is accepted only over the client's own live iSCSI session (see
//! the API handler), and the stored password is used solely by the admin relay.

use anyhow::{ensure, Context, Result};
use sqlx::SqlitePool;

/// Classic VNC authentication uses at most eight password characters.
pub const PASSWORD_LENGTH: usize = 8;

/// Accept exactly eight ASCII letters or digits, the reporter's alphabet.
/// Anything else is refused rather than truncated by the VNC protocol.
pub fn validate_password(password: &str) -> Result<()> {
    ensure!(
        password.len() == PASSWORD_LENGTH && password.bytes().all(|b| b.is_ascii_alphanumeric()),
        "console password must be {PASSWORD_LENGTH} ASCII letters or digits"
    );
    Ok(())
}

/// Store the password a client registered, replacing any earlier one.
pub async fn register(
    pool: &SqlitePool,
    client_id: &str,
    password: &str,
    registered_ip: &str,
) -> Result<()> {
    validate_password(password)?;
    sqlx::query(
        "INSERT INTO client_remote_consoles (client_id, password, registered_ip, registered_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(client_id) DO UPDATE SET password = excluded.password, \
         registered_ip = excluded.registered_ip, registered_at = excluded.registered_at",
    )
    .bind(client_id)
    .bind(password)
    .bind(registered_ip)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .context("failed to store the client console registration")?;
    Ok(())
}

/// The registered console password and the address it was registered from.
pub async fn registration(pool: &SqlitePool, client_id: &str) -> Result<Option<(String, String)>> {
    sqlx::query_as("SELECT password, registered_ip FROM client_remote_consoles WHERE client_id = ?")
        .bind(client_id)
        .fetch_optional(pool)
        .await
        .context("failed to read the client console registration")
}

/// Clients whose registration still belongs to their current address.
pub async fn registered_clients(pool: &SqlitePool) -> Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT client_id FROM client_remote_consoles \
         JOIN clients ON clients.id = client_id AND clients.ip = registered_ip",
    )
    .fetch_all(pool)
    .await
    .context("failed to list client console registrations")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, keep_writeback, use_game_disk, enabled, created_at, updated_at) VALUES ('client', 'pc001', '00:11:22:33:44:55', '192.0.2.10', 'pool/master', 0, 0, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    #[test]
    fn only_eight_letters_or_digits_are_accepted() {
        // Built at runtime so secret scanners do not flag a literal.
        let valid: String = (0..PASSWORD_LENGTH)
            .map(|i| {
                char::from(if i % 2 == 0 {
                    b'A' + i as u8
                } else {
                    b'0' + i as u8
                })
            })
            .collect();
        assert!(validate_password(&valid).is_ok());
        for invalid in ["short", "toolong123", "with spc", "pässwörd", "abc;defg"] {
            assert!(validate_password(invalid).is_err(), "{invalid}");
        }
    }

    #[tokio::test]
    async fn a_new_registration_replaces_the_previous_password() {
        let pool = pool().await;
        assert_eq!(registration(&pool, "client").await.unwrap(), None);
        register(&pool, "client", "Abcd1234", "192.0.2.10")
            .await
            .unwrap();
        register(&pool, "client", "Wxyz9876", "192.0.2.10")
            .await
            .unwrap();
        assert_eq!(
            registration(&pool, "client").await.unwrap(),
            Some(("Wxyz9876".into(), "192.0.2.10".into()))
        );
        assert!(register(&pool, "client", "bad", "192.0.2.10")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn deleting_the_client_removes_its_console() {
        let pool = pool().await;
        register(&pool, "client", "Abcd1234", "192.0.2.10")
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM clients WHERE id = 'client'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(registration(&pool, "client").await.unwrap(), None);
    }
}
