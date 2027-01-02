//! Diskless Client: the service inside a running client.
//!
//! The client asks the server for work every few seconds, so nothing on the
//! client has to accept connections for this. SSH and screen sharing are
//! settings the client keeps matching, which also restores them on clients
//! whose disk is reset at each start. A power action is handed over at most
//! once: repeating it after a restart would restart the client for ever.

use super::client_messages::{ClientMessages, Message};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::time::Duration;

/// Seconds between check-ins.
pub const INTERVAL: u64 = 5;
/// A client that missed this many seconds is no longer considered running.
const ONLINE_FOR: i64 = 20;
/// How long a power action waits to be picked up.
const HANDOVER: Duration = Duration::from_secs(12);
const MAX_TEXT: usize = 256;
const MAX_ITEMS: usize = 16;

/// What the client reports about itself. Unknown values are absent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Details {
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub architecture: Option<String>,
    pub uptime_seconds: Option<u64>,
    pub processor: Option<String>,
    pub threads: Option<u32>,
    pub load: Option<f32>,
    /// Processor use since the previous check-in.
    pub cpu_percent: Option<f32>,
    pub temperature_celsius: Option<f32>,
    pub memory_total: Option<u64>,
    pub memory_available: Option<u64>,
    pub disk_total: Option<u64>,
    pub disk_available: Option<u64>,
    pub users: Vec<String>,
    pub desktop: Option<String>,
    pub ssh: Option<SshState>,
    /// Absent in versions that cannot show messages.
    pub shows_messages: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshState {
    Running,
    Stopped,
    NotInstalled,
}

#[derive(Debug, Deserialize)]
pub struct CheckIn {
    pub target_iqn: String,
    pub version: String,
    #[serde(default)]
    pub details: Details,
    /// Requested changes that failed, in words for the administrator.
    #[serde(default)]
    pub problems: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Instructions {
    pub interval_seconds: u64,
    pub ssh: Option<bool>,
    pub remote_access: bool,
    /// Whether the console password on file belongs to the client's address.
    pub screen_registered: bool,
    pub power: Option<PowerRequest>,
    /// Plain text to show to the client's user.
    pub message: Option<Message>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PowerRequest {
    /// `shutdown` or `reboot`.
    pub action: String,
    pub force: bool,
}

/// What administrators see.
#[derive(Debug, PartialEq, Serialize)]
pub struct Status {
    pub online: bool,
    pub seen_at: String,
    pub version: String,
    pub details: Details,
    pub problems: Vec<String>,
    pub settings: Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Settings {
    /// `null` leaves SSH the way the image has it.
    pub ssh: Option<bool>,
    pub remote_access: bool,
}

/// Settings to change; absent ones stay as they are.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsChange {
    pub ssh: Option<bool>,
    pub remote_access: Option<bool>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn shorten(text: &mut String) {
    text.retain(|character| !character.is_control());
    if let Some((end, _)) = text.char_indices().nth(MAX_TEXT) {
        text.truncate(end);
    }
}

impl CheckIn {
    /// Bound what one client can store.
    fn bounded(mut self) -> Self {
        shorten(&mut self.version);
        let details = &mut self.details;
        for text in [
            &mut details.hostname,
            &mut details.os,
            &mut details.kernel,
            &mut details.architecture,
            &mut details.processor,
            &mut details.desktop,
        ]
        .into_iter()
        .flatten()
        {
            shorten(text);
        }
        // JSON numbers can be too large for the type, which makes them infinite.
        details.cpu_percent = details
            .cpu_percent
            .filter(|percent| (0.0..=100.0).contains(percent));
        details.temperature_celsius = details
            .temperature_celsius
            .filter(|celsius| (0.0..=150.0).contains(celsius));
        for list in [&mut details.users, &mut self.problems] {
            list.truncate(MAX_ITEMS);
            list.iter_mut().for_each(shorten);
        }
        self
    }
}

/// Store a report and return what the client should do. The caller has checked
/// that it comes from the client itself, at `address`.
pub async fn check_in(
    pool: &SqlitePool,
    messages: &ClientMessages,
    client_id: &str,
    address: &str,
    report: CheckIn,
) -> Result<Instructions> {
    let report = report.bounded();
    let mut transaction = pool.begin().await?;
    // Writing first takes the lock, so no other check-in sees the same action.
    sqlx::query(
        "INSERT INTO client_agents (client_id, version, details, problems, seen_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(client_id) DO UPDATE SET version = excluded.version, \
         details = excluded.details, problems = excluded.problems, seen_at = excluded.seen_at",
    )
    .bind(client_id)
    .bind(&report.version)
    .bind(serde_json::to_string(&report.details)?)
    .bind(serde_json::to_string(&report.problems)?)
    .bind(now())
    .execute(&mut *transaction)
    .await
    .context("failed to store the client's report")?;
    let (ssh, remote_access, action, force, requested_at): (
        Option<bool>,
        bool,
        Option<String>,
        bool,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT ssh_enabled, remote_access, power_action, power_force, power_requested_at \
         FROM client_agents WHERE client_id = ?",
    )
    .bind(client_id)
    .fetch_one(&mut *transaction)
    .await?;
    if action.is_some() {
        clear_power(&mut transaction, client_id).await?;
    }
    let screen_registered = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM client_remote_consoles \
         WHERE client_id = ? AND registered_ip = ?)",
    )
    .bind(client_id)
    .bind(address)
    .fetch_one(&mut *transaction)
    .await?;
    transaction.commit().await?;
    // The system is up, so its boot no longer needs protecting. An iSCSI
    // session cannot say this: iPXE opens one too.
    crate::application::boot_handoff_service::confirm(pool, client_id, now()).await?;
    // An action left over from a server restart no longer reflects a wish.
    let fresh = requested_at.is_some_and(|at| now() - at <= ONLINE_FOR);
    Ok(Instructions {
        interval_seconds: INTERVAL,
        ssh,
        remote_access,
        screen_registered,
        power: action
            .filter(|_| fresh)
            .map(|action| PowerRequest { action, force }),
        // Last, so that nothing above can fail once the message is taken. The
        // client may have restarted from an image with an older version.
        message: report
            .details
            .shows_messages
            .then(|| messages.take(client_id))
            .flatten(),
    })
}

/// Remove a waiting power action. Returns whether there was one.
async fn clear_power(connection: &mut sqlx::SqliteConnection, client_id: &str) -> Result<bool> {
    let cleared = sqlx::query(
        "UPDATE client_agents SET power_action = NULL, power_requested_at = NULL \
         WHERE client_id = ? AND power_action IS NOT NULL",
    )
    .bind(client_id)
    .execute(connection)
    .await?;
    Ok(cleared.rows_affected() > 0)
}

/// Addresses of the clients whose system is up and checking in.
pub async fn booted_addresses(pool: &SqlitePool) -> Result<std::collections::HashSet<String>> {
    let addresses = sqlx::query_scalar(
        "SELECT c.ip FROM client_agents a JOIN clients c ON c.id = a.client_id \
         WHERE a.seen_at >= ?",
    )
    .bind(now() - ONLINE_FOR)
    .fetch_all(pool)
    .await
    .context("failed to load the booted clients")?;
    Ok(addresses.into_iter().collect())
}

/// The latest report, or `None` when the client never ran Diskless Client.
pub async fn status(pool: &SqlitePool, client_id: &str) -> Result<Option<Status>> {
    let row: Option<(String, String, String, i64, Option<bool>, bool)> = sqlx::query_as(
        "SELECT version, details, problems, seen_at, ssh_enabled, remote_access \
         FROM client_agents WHERE client_id = ?",
    )
    .bind(client_id)
    .fetch_optional(pool)
    .await
    .context("failed to load the client's report")?;
    let Some((version, details, problems, seen_at, ssh, remote_access)) = row else {
        return Ok(None);
    };
    Ok(Some(Status {
        online: now() - seen_at <= ONLINE_FOR,
        seen_at: chrono::DateTime::from_timestamp(seen_at, 0)
            .context("the stored report time is invalid")?
            .to_rfc3339(),
        version,
        details: serde_json::from_str(&details)?,
        problems: serde_json::from_str(&problems)?,
        settings: Settings { ssh, remote_access },
    }))
}

/// Change settings, which the client applies at its next check-in. Returns
/// false when the client never ran Diskless Client.
pub async fn configure(pool: &SqlitePool, client_id: &str, change: SettingsChange) -> Result<bool> {
    let mut transaction = pool.begin().await?;
    let updated = sqlx::query(
        "UPDATE client_agents SET ssh_enabled = COALESCE(?, ssh_enabled), \
         remote_access = COALESCE(?, remote_access) WHERE client_id = ?",
    )
    .bind(change.ssh)
    .bind(change.remote_access)
    .bind(client_id)
    .execute(&mut *transaction)
    .await
    .context("failed to store the client's settings")?;
    if updated.rows_affected() > 0 && change.remote_access == Some(false) {
        // Closes open consoles now instead of at the client's next check-in.
        sqlx::query("DELETE FROM client_remote_consoles WHERE client_id = ?")
            .bind(client_id)
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await?;
    Ok(updated.rows_affected() > 0)
}

/// Hand a power action to a running client. Returns false when it does not run
/// Diskless Client or did not pick the action up, which then never happens.
pub async fn request_power(
    pool: &SqlitePool,
    client_id: &str,
    action: &str,
    force: bool,
) -> Result<bool> {
    request_power_within(pool, client_id, action, force, HANDOVER).await
}

async fn request_power_within(
    pool: &SqlitePool,
    client_id: &str,
    action: &str,
    force: bool,
    limit: Duration,
) -> Result<bool> {
    let stored = sqlx::query(
        "UPDATE client_agents SET power_action = ?, power_force = ?, power_requested_at = ? \
         WHERE client_id = ? AND seen_at >= ?",
    )
    .bind(action)
    .bind(force)
    .bind(now())
    .bind(client_id)
    .bind(now() - ONLINE_FOR)
    .execute(pool)
    .await
    .context("failed to store the power action")?;
    if stored.rows_affected() == 0 {
        return Ok(false);
    }
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let waiting: bool = sqlx::query_scalar(
            "SELECT power_action IS NOT NULL FROM client_agents WHERE client_id = ?",
        )
        .bind(client_id)
        .fetch_optional(pool)
        .await?
        .unwrap_or(false);
        if !waiting {
            return Ok(true);
        }
    }
    // Withdrawn, unless the client took it in the meantime.
    Ok(!clear_power(&mut *pool.acquire().await?, client_id).await?)
}

#[cfg(test)]
mod tests {
    use super::super::client_messages::Receipt;
    use super::*;

    const ADDRESS: &str = "192.0.2.10";

    async fn pool() -> SqlitePool {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, keep_writeback, use_game_disk, enabled, created_at, updated_at) VALUES ('client', 'pc001', '00:11:22:33:44:55', '192.0.2.10', 'pool/linux', 0, 0, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    fn report() -> CheckIn {
        serde_json::from_value(serde_json::json!({
            "target_iqn": "iqn.2024-01.com.diskless:client.pc001",
            "version": "1.0.0",
            "details": {"hostname": "pc001", "ssh": "stopped", "users": ["sam"], "future": 1},
        }))
        .unwrap()
    }

    async fn poll(pool: &SqlitePool) -> Instructions {
        check_in(
            pool,
            &ClientMessages::default(),
            "client",
            ADDRESS,
            report(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_check_in_ends_the_boot_handoff_and_marks_the_client_booted() {
        use crate::application::boot_handoff_service as handoff;
        let pool = pool().await;
        handoff::arm(&pool, "client", "revision", 100, now())
            .await
            .unwrap();
        assert!(booted_addresses(&pool).await.unwrap().is_empty());

        poll(&pool).await;

        assert_eq!(handoff::load(&pool, "client").await.unwrap(), None);
        assert!(booted_addresses(&pool).await.unwrap().contains(ADDRESS));
        sqlx::query("UPDATE client_agents SET seen_at = 0")
            .execute(&pool)
            .await
            .unwrap();
        assert!(booted_addresses(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_report_is_shown_and_settings_reach_the_client() {
        let pool = pool().await;
        assert_eq!(status(&pool, "client").await.unwrap(), None);
        let change = SettingsChange {
            ssh: Some(true),
            remote_access: None,
        };
        assert!(!configure(&pool, "client", change).await.unwrap());

        let first = poll(&pool).await;
        assert_eq!((first.ssh, first.remote_access), (None, true));
        assert!(configure(&pool, "client", change).await.unwrap());
        let next = poll(&pool).await;
        assert_eq!((next.ssh, next.remote_access), (Some(true), true));

        let status = status(&pool, "client").await.unwrap().unwrap();
        assert!(status.online);
        assert_eq!(status.details.hostname.as_deref(), Some("pc001"));
        assert_eq!(status.details.ssh, Some(SshState::Stopped));
        assert_eq!(status.settings.ssh, Some(true));
    }

    #[tokio::test]
    async fn turning_remote_access_off_forgets_the_console() {
        let pool = pool().await;
        poll(&pool).await;
        crate::application::remote_console::register(&pool, "client", "Abcd1234", ADDRESS)
            .await
            .unwrap();
        assert!(poll(&pool).await.screen_registered);
        let elsewhere = check_in(
            &pool,
            &ClientMessages::default(),
            "client",
            "192.0.2.99",
            report(),
        )
        .await
        .unwrap();
        assert!(!elsewhere.screen_registered);

        let change = SettingsChange {
            ssh: None,
            remote_access: Some(false),
        };
        configure(&pool, "client", change).await.unwrap();
        let next = poll(&pool).await;
        assert!(!next.remote_access && !next.screen_registered);
    }

    #[tokio::test]
    async fn a_power_action_is_handed_over_exactly_once() {
        let pool = pool().await;
        poll(&pool).await;
        let (sent, taken) = tokio::join!(request_power(&pool, "client", "reboot", true), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            poll(&pool).await.power
        });
        assert!(sent.unwrap());
        let expected = PowerRequest {
            action: "reboot".into(),
            force: true,
        };
        assert_eq!(taken, Some(expected));
        assert_eq!(poll(&pool).await.power, None);
    }

    #[tokio::test]
    async fn an_action_nobody_takes_is_withdrawn() {
        let pool = pool().await;
        let request = || {
            request_power_within(
                &pool,
                "client",
                "shutdown",
                false,
                Duration::from_millis(300),
            )
        };
        // Never installed, then running but silent, then gone.
        assert!(!request().await.unwrap());
        poll(&pool).await;
        assert!(!request().await.unwrap());
        assert_eq!(poll(&pool).await.power, None);
        sqlx::query("UPDATE client_agents SET seen_at = seen_at - 60")
            .execute(&pool)
            .await
            .unwrap();
        assert!(!request().await.unwrap());
        assert!(!status(&pool, "client").await.unwrap().unwrap().online);
    }

    #[tokio::test]
    async fn an_action_from_before_a_server_restart_is_dropped() {
        let pool = pool().await;
        poll(&pool).await;
        sqlx::query("UPDATE client_agents SET power_action = 'reboot', power_requested_at = ?")
            .bind(now() - 3600)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(poll(&pool).await.power, None);
        assert_eq!(poll(&pool).await.power, None);
    }

    #[tokio::test]
    async fn only_an_agent_that_shows_messages_gets_one() {
        let pool = pool().await;
        let messages = ClientMessages::default();
        let check_in = |shows_messages| {
            let mut report = report();
            report.details.shows_messages = shows_messages;
            check_in(&pool, &messages, "client", ADDRESS, report)
        };
        let (_, (old, new, again)) = tokio::join!(messages.send("client", "hello"), async {
            let old = check_in(false).await.unwrap().message;
            let new = check_in(true).await.unwrap().message.unwrap();
            let again = check_in(true).await.unwrap().message;
            messages.confirm("client", &new.id, Receipt::Shown);
            (old, new, again)
        });
        // The older version left it for the newer one.
        assert_eq!((old, new.text.as_str(), again), (None, "hello", None));
    }

    #[test]
    fn impossible_health_values_are_left_out() {
        let health = |cpu: &str, temperature: &str| {
            let text = format!(
                r#"{{"target_iqn":"iqn","version":"1","details":{{"cpu_percent":{cpu},"temperature_celsius":{temperature}}}}}"#
            );
            let report: CheckIn = serde_json::from_str(&text).unwrap();
            let details = report.bounded().details;
            (details.cpu_percent, details.temperature_celsius)
        };
        assert_eq!(health("12.5", "61"), (Some(12.5), Some(61.0)));
        assert_eq!(health("0", "150"), (Some(0.0), Some(150.0)));
        assert_eq!(health("100.1", "-273"), (None, None));
        assert_eq!(health("1e300", "1e300"), (None, None));
        assert_eq!(health("null", "null"), (None, None));
    }

    #[test]
    fn a_report_cannot_grow_without_bound() {
        let mut large = report();
        large.details.os = Some("é\n".repeat(1000));
        large.problems = vec!["x".repeat(1000); 100];
        let bounded = large.bounded();
        assert_eq!(bounded.details.os.unwrap(), "é".repeat(MAX_TEXT));
        assert_eq!(bounded.problems.len(), MAX_ITEMS);
        assert_eq!(bounded.problems[0].len(), MAX_TEXT);
    }
}
