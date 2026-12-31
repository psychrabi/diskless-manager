use crate::domain::network_diagnostics::{NetworkLink, NetworkProbe, NetworkReport, ECHO_COUNT};
use serde::Serialize;
use sqlx::SqlitePool;
use uuid::Uuid;

// An installer or Super session already owns this client's next boot.
const ELIGIBLE: &str = "c.enabled = 1 AND lower(coalesce(c.mode, '')) != 'super'
    AND NOT EXISTS (SELECT 1 FROM installation_sessions WHERE closed_at IS NULL AND (client_id = c.id OR json_extract(config_json,'$.super_client_id')=c.id OR EXISTS (SELECT 1 FROM json_each(config_json, '$.regression_clients') WHERE value=c.id)))
    AND NOT EXISTS (SELECT 1 FROM super_sessions WHERE client_id = c.id AND state != 'completed')";

#[derive(Debug, Serialize)]
pub(crate) struct NetworkDiagnosticsView {
    pub status: &'static str,
    pub requested_at: i64,
    pub expires_at: i64,
    pub boot_served_at: Option<i64>,
    pub link: Option<NetworkLink>,
    pub probe: Option<NetworkProbe>,
    pub echo_count: u32,
}

type NetworkRunRow = (i64, i64, Option<i64>, Option<String>, Option<String>);

pub(crate) async fn latest(
    pool: &SqlitePool,
    client: &str,
    now: i64,
) -> anyhow::Result<Option<NetworkDiagnosticsView>> {
    let row: Option<NetworkRunRow> = sqlx::query_as(
        "SELECT requested_at, expires_at, boot_served_at, link, probe
         FROM network_diagnostics_boots WHERE client_id = ?",
    )
    .bind(client)
    .fetch_optional(pool)
    .await?;
    row.map(|(requested_at, expires_at, boot_served_at, link, probe)| {
        let status = if probe.is_some() {
            "complete"
        } else if expires_at <= now {
            "expired"
        } else if link.is_some() {
            "testing"
        } else if boot_served_at.is_some() {
            "booting"
        } else {
            "queued"
        };
        Ok(NetworkDiagnosticsView {
            status,
            requested_at,
            expires_at,
            boot_served_at,
            link: link.as_deref().map(serde_json::from_str).transpose()?,
            probe: probe.as_deref().map(serde_json::from_str).transpose()?,
            echo_count: ECHO_COUNT,
        })
    })
    .transpose()
}

pub(crate) async fn queue(
    pool: &SqlitePool,
    client: &str,
    ip: &str,
    now: i64,
) -> sqlx::Result<bool> {
    let result = sqlx::query(&format!(
        "INSERT INTO network_diagnostics_boots (client_id, id, client_ip, requested_at, expires_at)
         SELECT c.id, ?1, c.ip, ?2, ?3 FROM clients AS c
         WHERE c.id = ?4 AND c.ip = ?5 AND c.inventory_boot_requested = 0 AND {ELIGIBLE}
         ON CONFLICT(client_id) DO UPDATE SET id = excluded.id, client_ip = excluded.client_ip,
             requested_at = excluded.requested_at, expires_at = excluded.expires_at,
             boot_served_at = NULL, link = NULL, probe = NULL
         WHERE network_diagnostics_boots.expires_at <= ?2 OR network_diagnostics_boots.probe IS NOT NULL"
    ))
    .bind(Uuid::new_v4().to_string())
    .bind(now)
    .bind(now + 3600)
    .bind(client)
    .bind(ip)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Consume the override at dispatch. The regular boot resumes even if WinPE fails.
pub(crate) async fn take(
    pool: &SqlitePool,
    client: &str,
    mac: &str,
    ip: &str,
    now: i64,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(&format!(
        "UPDATE network_diagnostics_boots AS r SET boot_served_at = ?1, expires_at = ?2
         WHERE r.client_id = ?3 AND r.client_ip = ?4 AND r.boot_served_at IS NULL AND r.expires_at > ?1
           AND EXISTS (SELECT 1 FROM clients AS c WHERE c.id = r.client_id AND c.ip = r.client_ip
               AND c.mac = ?5 AND c.inventory_boot_requested = 0 AND {ELIGIBLE})
         RETURNING id"
    ))
    .bind(now)
    .bind(now + 600)
    .bind(client)
    .bind(ip)
    .bind(mac)
    .fetch_optional(pool)
    .await
}

const ACTIVE: &str = "r.id = ?1 AND r.client_ip = ?2 AND r.boot_served_at IS NOT NULL AND r.expires_at > ?3
    AND EXISTS (SELECT 1 FROM clients AS c WHERE c.id = r.client_id AND c.ip = r.client_ip AND c.enabled = 1)";

pub(crate) async fn authorized(
    pool: &SqlitePool,
    id: &str,
    ip: &str,
    now: i64,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM network_diagnostics_boots AS r WHERE {ACTIVE} AND r.probe IS NULL)"
    ))
    .bind(id)
    .bind(ip)
    .bind(now)
    .fetch_one(pool)
    .await
}

/// A retry may repeat the same stage, but never replace an accepted measurement.
pub(crate) async fn record(
    pool: &SqlitePool,
    id: &str,
    ip: &str,
    now: i64,
    report: NetworkReport,
) -> anyhow::Result<bool> {
    let (update, condition, json) = match report {
        NetworkReport::Link { link } => (
            "link",
            "r.probe IS NULL AND (r.link IS NULL OR r.link = ?4)",
            serde_json::to_string(&link)?,
        ),
        NetworkReport::Probe { probe } => (
            "probe",
            "r.link IS NOT NULL AND (r.probe IS NULL OR r.probe = ?4)",
            serde_json::to_string(&probe)?,
        ),
    };
    let result = sqlx::query(&format!(
        "UPDATE network_diagnostics_boots AS r SET {update} = ?4 WHERE {ACTIVE} AND {condition}"
    ))
    .bind(id)
    .bind(ip)
    .bind(now)
    .bind(json)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}
