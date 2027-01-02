use crate::domain::storage::CloneBaseline;
use crate::domain::{BootMode, Client, ClientId, ClientStatus, MacAddress, PxeMode};
use crate::infrastructure::nvmeof::HostId;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use sqlx::{FromRow, SqlitePool};
use std::net::IpAddr;
use std::str::FromStr;

#[derive(Debug, FromRow)]
struct ClientRow {
    id: String,
    name: String,
    mac: String,
    ip: String,
    master: String,
    enabled: i64,

    created_at: String,
    updated_at: String,

    snapshot: Option<String>,
    block_store: Option<String>,
    target_iqn: Option<String>,
    writeback: Option<String>,
    last_modified: Option<String>,
    block_device: Option<String>,

    status: Option<String>,
    mode: Option<String>,
    pxe_mode: Option<String>,

    keep_writeback: Option<i64>,
    use_game_disk: Option<i64>,
    chap_user: Option<String>,
    chap_secret: Option<String>,
    chap_enabled: Option<i64>,
    installer_media_id: Option<String>,
}

#[derive(Debug, FromRow)]
pub(crate) struct NvmeOfClient {
    pub id: String,
    pub name: String,
    pub enabled: i64,
    pub mode: Option<String>,
    pub master: Option<String>,
    pub snapshot: Option<String>,
    pub block_device: Option<String>,
    pub block_store: Option<String>,
    pub ip: String,
    /// Boots its Windows image over NVMe/TCP instead of iSCSI.
    pub nvme_boot: bool,
}

impl NvmeOfClient {
    /// Whether this client is the super client: flagged as super, or assigned
    /// an image directly with no snapshot clone. Same rule as
    /// [`crate::domain::Client::is_super_client`].
    pub fn is_super_client(&self) -> bool {
        let flagged = matches!(self.mode.as_deref(), Some("super"));
        let master = self.master.as_deref().unwrap_or_default().trim();
        let has_snapshot = self
            .snapshot
            .as_deref()
            .is_some_and(|snapshot| !snapshot.trim().is_empty());
        flagged || (!master.is_empty() && !master.eq_ignore_ascii_case("pending") && !has_snapshot)
    }
}

#[derive(Clone)]
pub struct ClientRepository {
    pool: SqlitePool,
}

impl ClientRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Load one client for mutation, tolerating loosely typed legacy columns.
    ///
    /// Unlike the other lookups, this casts columns and reads non-text CHAP
    /// values as absent, so a client with a corrupt row can still be loaded
    /// and updated without rewriting the stored value. Keep the other lookups
    /// strict: listings must surface corrupt rows instead of hiding them.
    pub async fn find_by_id(&self, id: &ClientId) -> Result<Option<Client>> {
        let row = sqlx::query_as::<_, ClientRow>(
            r#"
            SELECT
                CAST(id AS TEXT) AS id,
                CAST(name AS TEXT) AS name,
                CAST(mac AS TEXT) AS mac,
                CAST(ip AS TEXT) AS ip,
                CAST(master AS TEXT) AS master,
                CAST(enabled AS INTEGER) AS enabled,
                CAST(created_at AS TEXT) AS created_at,
                CAST(updated_at AS TEXT) AS updated_at,
                CAST(snapshot AS TEXT) AS snapshot,
                CAST(block_store AS TEXT) AS block_store,
                CAST(target_iqn AS TEXT) AS target_iqn,
                CAST(writeback AS TEXT) AS writeback,
                CAST(last_modified AS TEXT) AS last_modified,
                CAST(block_device AS TEXT) AS block_device,
                CAST(status AS TEXT) AS status,
                CAST(mode AS TEXT) AS mode,
                CAST(pxe_mode AS TEXT) AS pxe_mode,
                CAST(keep_writeback AS INTEGER) AS keep_writeback,
                CAST(use_game_disk AS INTEGER) AS use_game_disk,
                CASE WHEN typeof(chap_user) = 'text' THEN chap_user END AS chap_user,
                CASE WHEN typeof(chap_secret) = 'text' THEN chap_secret END AS chap_secret,
                CAST(chap_enabled AS INTEGER) AS chap_enabled,
                CAST(installer_media_id AS TEXT) AS installer_media_id
            FROM clients
            WHERE id = ?
            "#,
        )
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await
        .context("failed to query client by id")?;

        row.map(Self::row_to_domain).transpose()
    }

    pub(crate) async fn find_nvmeof_client(&self, id: &ClientId) -> Result<Option<NvmeOfClient>> {
        sqlx::query_as::<_, NvmeOfClient>(
            r#"
            SELECT
                CAST(id AS TEXT) AS id,
                CAST(name AS TEXT) AS name,
                CAST(enabled AS INTEGER) AS enabled,
                CAST(mode AS TEXT) AS mode,
                CAST(master AS TEXT) AS master,
                CAST(snapshot AS TEXT) AS snapshot,
                CAST(block_device AS TEXT) AS block_device,
                CAST(block_store AS TEXT) AS block_store,
                CAST(ip AS TEXT) AS ip,
                nvme_boot
            FROM clients
            WHERE id = ?
            "#,
        )
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await
        .context("failed to query NVMe-oF client")
    }

    pub(crate) async fn set_nvme_boot(&self, id: &ClientId, enabled: bool) -> Result<()> {
        sqlx::query("UPDATE clients SET nvme_boot = ? WHERE id = ?")
            .bind(enabled)
            .bind(id.as_str())
            .execute(&self.pool)
            .await
            .context("failed to save the NVMe boot choice")?;
        Ok(())
    }

    /// The client's NVMe host ID, created on first use and then kept, because
    /// a running client reconnects with it.
    pub(crate) async fn ensure_nvme_host_id(&self, id: &ClientId) -> Result<HostId> {
        let stored: String = sqlx::query_scalar(
            "UPDATE clients SET nvme_host_id = COALESCE(nvme_host_id, ?) WHERE id = ? RETURNING nvme_host_id",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(id.as_str())
        .fetch_one(&self.pool)
        .await
        .context("failed to load the NVMe host ID")?;
        HostId::parse(&stored).context("the stored NVMe host ID is not a UUID")
    }

    /// ID, name and address of every client.
    pub(crate) async fn nvme_addresses(&self) -> Result<Vec<(String, String, String)>> {
        sqlx::query_as("SELECT CAST(id AS TEXT), CAST(name AS TEXT), CAST(ip AS TEXT) FROM clients")
            .fetch_all(&self.pool)
            .await
            .context("failed to list client addresses")
    }

    pub async fn has_other_storage_owner(&self, client: &Client) -> Result<bool> {
        let snapshot_backed = client
            .snapshot
            .as_deref()
            .is_some_and(|snapshot| !snapshot.trim().is_empty());
        let writeback = if snapshot_backed {
            client.writeback.as_deref().unwrap_or_default()
        } else {
            ""
        };
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM clients WHERE id <> ? AND (target_iqn = ? OR block_store = ? OR (? = 1 AND (block_device = ? OR writeback = ? OR master = ?)))",
        )
        .bind(client.id.as_str())
        .bind(client.target_iqn.as_deref().unwrap_or_default())
        .bind(client.block_store.as_deref().unwrap_or_default())
        .bind(i64::from(snapshot_backed))
        .bind(client.block_device.as_deref().unwrap_or_default())
        .bind(writeback)
        .bind(writeback)
        .fetch_one(&self.pool)
        .await
        .context("failed to check client storage ownership")?;
        Ok(count != 0)
    }

    pub async fn save_boot_menu_backup(&self, client_id: &str, contents: &str) -> Result<()> {
        sqlx::query(
            "INSERT OR IGNORE INTO client_boot_menu_backups (client_id, contents) VALUES (?, ?)",
        )
        .bind(client_id)
        .bind(contents)
        .execute(&self.pool)
        .await
        .context("failed to save client boot menu backup")?;
        Ok(())
    }

    pub async fn boot_menu_backup(&self, client_id: &str) -> Result<Option<String>> {
        sqlx::query_scalar("SELECT contents FROM client_boot_menu_backups WHERE client_id = ?")
            .bind(client_id)
            .fetch_optional(&self.pool)
            .await
            .context("failed to read client boot menu backup")
    }

    pub async fn delete_boot_menu_backup(&self, client_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM client_boot_menu_backups WHERE client_id = ?")
            .bind(client_id)
            .execute(&self.pool)
            .await
            .context("failed to remove client boot menu backup")?;
        Ok(())
    }

    pub async fn find_by_name(&self, name: &str) -> Result<Option<Client>> {
        let row = sqlx::query_as::<_, ClientRow>(
            r#"
            SELECT
                id,
                name,
                mac,
                ip,
                master,
                enabled,
                created_at,
                updated_at,
                snapshot,
                block_store,
                target_iqn,
                writeback,
                last_modified,
                block_device,
                status,
                mode,
                pxe_mode,
                keep_writeback,
                use_game_disk,
                chap_user,
                chap_secret,
                chap_enabled,
                installer_media_id
            FROM clients
            WHERE name = ?
            "#,
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .context("failed to query client by name")?;

        row.map(Self::row_to_domain).transpose()
    }

    pub async fn find_by_mac(&self, mac: &MacAddress) -> Result<Option<Client>> {
        let row = sqlx::query_as::<_, ClientRow>(
            r#"
            SELECT
                id,
                name,
                mac,
                ip,
                master,
                enabled,
                created_at,
                updated_at,
                snapshot,
                block_store,
                target_iqn,
                writeback,
                last_modified,
                block_device,
                status,
                mode,
                pxe_mode,
                keep_writeback,
                use_game_disk,
                chap_user,
                chap_secret,
                chap_enabled,
                installer_media_id
            FROM clients
            WHERE mac = ?
            "#,
        )
        .bind(mac.as_str())
        .fetch_optional(&self.pool)
        .await
        .context("failed to query client by MAC")?;

        row.map(Self::row_to_domain).transpose()
    }

    /// List every client by name. Fails on any row whose stored types do not
    /// decode strictly; see [`ClientRepository::find_by_id`] for the lenient path.
    pub async fn find_all(&self) -> Result<Vec<Client>> {
        let rows = sqlx::query_as::<_, ClientRow>(
            r#"
            SELECT
                id,
                name,
                mac,
                ip,
                master,
                enabled,
                created_at,
                updated_at,
                snapshot,
                block_store,
                target_iqn,
                writeback,
                last_modified,
                block_device,
                status,
                mode,
                pxe_mode,
                keep_writeback,
                use_game_disk,
                chap_user,
                chap_secret,
                chap_enabled,
                installer_media_id
            FROM clients
            ORDER BY name ASC
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .context("failed to query clients")?;

        rows.into_iter()
            .map(Self::row_to_domain)
            .collect::<Result<Vec<_>>>()
    }

    pub async fn insert(&self, client: &Client) -> Result<()> {
        self.insert_measured(client, None).await
    }

    /// Insert a client together with the baseline of its new disk.
    pub async fn insert_measured(
        &self,
        client: &Client,
        baseline: Option<&CloneBaseline>,
    ) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            r#"
            INSERT INTO clients (
                id,
                name,
                mac,
                ip,
                master,
                enabled,
                created_at,
                updated_at,
                snapshot,
                block_store,
                target_iqn,
                writeback,
                last_modified,
                block_device,
                status,
                mode,
                pxe_mode,
                keep_writeback,
                use_game_disk,
                chap_user,
                chap_secret,
                chap_enabled,
                installer_media_id
            )
            VALUES (
                ?, ?, ?, ?, ?, ?,
                ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                ?, ?, ?, ?
            )
            "#,
        )
        .bind(client.id.as_str())
        .bind(&client.name)
        .bind(client.mac.as_str())
        .bind(client.ip.to_string())
        .bind(&client.master)
        .bind(if client.enabled { 1 } else { 0 })
        .bind(client.created_at.to_rfc3339())
        .bind(client.updated_at.to_rfc3339())
        .bind(&client.snapshot)
        .bind(&client.block_store)
        .bind(&client.target_iqn)
        .bind(&client.writeback)
        .bind(client.last_modified.map(|v| v.to_rfc3339()))
        .bind(&client.block_device)
        .bind(client.status.as_str())
        .bind(client.mode.as_str())
        .bind(client.pxe_mode.as_str())
        .bind(if client.keep_writeback { 1 } else { 0 })
        .bind(if client.use_game_disk { 1 } else { 0 })
        .bind(&client.chap_user)
        .bind(&client.chap_secret)
        .bind(if client.chap_enabled { 1 } else { 0 })
        .bind(&client.installer_media_id)
        .execute(&mut *transaction)
        .await
        .context("failed to insert client")?;

        for master in &client.game_disks {
            sqlx::query("INSERT INTO client_game_disks (client_id, master_dataset) VALUES (?, ?)")
                .bind(client.id.as_str())
                .bind(master)
                .execute(&mut *transaction)
                .await
                .context("failed to insert client game selection")?;
        }
        if baseline.is_some() {
            store_baseline(&mut transaction, client.id.as_str(), baseline).await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Stored per-client game master selection (possibly empty).
    pub async fn game_selection(&self, id: &ClientId) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT master_dataset FROM client_game_disks WHERE client_id = ?",
        )
        .bind(id.as_str())
        .fetch_all(&self.pool)
        .await?)
    }

    /// Every stored game selection in one query, keyed by client id.
    pub async fn all_game_selections(
        &self,
    ) -> Result<std::collections::HashMap<String, Vec<String>>> {
        let rows = game_selection_rows(&self.pool).await?;
        let mut selections = std::collections::HashMap::new();
        for (client_id, master) in rows {
            selections
                .entry(client_id)
                .or_insert_with(Vec::new)
                .push(master);
        }
        Ok(selections)
    }

    /// Stored CHAP username/secret, if any.
    pub async fn chap_credentials(
        &self,
        id: &ClientId,
    ) -> Result<(Option<String>, Option<String>)> {
        let row: Option<(Option<String>, Option<String>)> =
            sqlx::query_as("SELECT chap_user, chap_secret FROM clients WHERE id = ?")
                .bind(id.as_str())
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.unwrap_or((None, None)))
    }

    /// Replace a client's stored game master selection wholesale.
    pub async fn set_game_selection(&self, id: &ClientId, masters: &[String]) -> Result<()> {
        Ok(replace_game_selection(&self.pool, id.as_str(), masters).await?)
    }

    pub async fn update(&self, client: &Client) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        prepare_policy_change(&mut transaction, client.id.as_str(), client.keep_writeback)
            .await
            .context("failed to clear idle reset tracking")?;

        sqlx::query(
            r#"
            UPDATE clients
            SET
                name = ?,
                mac = ?,
                ip = ?,
                master = ?,
                enabled = ?,
                updated_at = ?,
                snapshot = ?,
                block_store = ?,
                target_iqn = ?,
                writeback = ?,
                last_modified = ?,
                block_device = ?,
                status = ?,
                mode = ?,
                pxe_mode = ?,
                keep_writeback = ?,
                use_game_disk = ?,
                chap_user = COALESCE(?, chap_user),
                chap_secret = COALESCE(?, chap_secret),
                chap_enabled = ?,
                installer_media_id = ?
            WHERE id = ?
            "#,
        )
        .bind(&client.name)
        .bind(client.mac.as_str())
        .bind(client.ip.to_string())
        .bind(&client.master)
        .bind(if client.enabled { 1 } else { 0 })
        .bind(client.updated_at.to_rfc3339())
        .bind(&client.snapshot)
        .bind(&client.block_store)
        .bind(&client.target_iqn)
        .bind(&client.writeback)
        .bind(client.last_modified.map(|v| v.to_rfc3339()))
        .bind(&client.block_device)
        .bind(client.status.as_str())
        .bind(client.mode.as_str())
        .bind(client.pxe_mode.as_str())
        .bind(if client.keep_writeback { 1 } else { 0 })
        .bind(if client.use_game_disk { 1 } else { 0 })
        .bind(&client.chap_user)
        .bind(&client.chap_secret)
        .bind(if client.chap_enabled { 1 } else { 0 })
        .bind(&client.installer_media_id)
        .bind(client.id.as_str())
        .execute(&mut *transaction)
        .await
        .context("failed to update client")?;

        transaction.commit().await?;
        Ok(())
    }

    pub async fn delete(&self, id: &ClientId) -> Result<bool> {
        // Most child tables have no ON DELETE CASCADE; remove their rows
        // before the parent row or the delete fails with a foreign key error.
        let mut transaction = self.pool.begin().await?;
        for table in [
            "boot_logs",
            "control_operations",
            "error_logs",
            "scheduled_operations",
            "os_type_cache",
            "windows_driver_reports",
        ] {
            sqlx::query(&format!("DELETE FROM {table} WHERE client_id = ?"))
                .bind(id.as_str())
                .execute(&mut *transaction)
                .await
                .with_context(|| format!("failed to delete {table} for client"))?;
        }
        sqlx::query("UPDATE windows_revision_boot_tests SET status = 'failed', result_at = COALESCE(result_at, ?) WHERE test_client_id = ? AND status = 'candidate'")
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(id.as_str())
            .execute(&mut *transaction)
            .await
            .context("failed to close Windows boot tests for deleted client")?;
        // Completed Super sessions are history only; their storage was already
        // published or discarded. `super_sessions.client_id` is ON DELETE
        // RESTRICT, so they must go first. An incomplete session still owns a
        // working clone and is left in place, making the delete below fail.
        sqlx::query("DELETE FROM super_sessions WHERE client_id = ? AND state = 'completed'")
            .bind(id.as_str())
            .execute(&mut *transaction)
            .await
            .context("failed to delete completed Super sessions for client")?;
        let result = sqlx::query(
            r#"
            DELETE FROM clients
            WHERE id = ?
            "#,
        )
        .bind(id.as_str())
        .execute(&mut *transaction)
        .await
        .context("failed to delete client")?;

        transaction
            .commit()
            .await
            .context("failed to commit client deletion")?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn exists_by_name(&self, name: &str) -> Result<bool> {
        let exists: i64 = sqlx::query_scalar(
            r#"
            SELECT EXISTS(
                SELECT 1
                FROM clients
                WHERE name = ?
            )
            "#,
        )
        .bind(name)
        .fetch_one(&self.pool)
        .await
        .context("failed to check client name")?;

        Ok(exists != 0)
    }

    pub async fn exists_by_mac(&self, mac: &MacAddress) -> Result<bool> {
        let exists: i64 = sqlx::query_scalar(
            r#"
            SELECT EXISTS(
                SELECT 1
                FROM clients
                WHERE mac = ?
            )
            "#,
        )
        .bind(mac.as_str())
        .fetch_one(&self.pool)
        .await
        .context("failed to check client MAC")?;

        Ok(exists != 0)
    }

    pub async fn exists_by_ip(&self, ip: &IpAddr) -> Result<bool> {
        let exists: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM clients WHERE ip = ?)")
            .bind(ip.to_string())
            .fetch_one(&self.pool)
            .await
            .context("failed to check client IP address")?;
        Ok(exists != 0)
    }

    /// The name of a client that boots `dataset` itself instead of a clone.
    pub async fn direct_image_user(&self, dataset: &str) -> Result<Option<String>> {
        sqlx::query_scalar(
            "SELECT name FROM clients
             WHERE block_device = '/dev/zvol/' || ?1
                OR (master = ?1 AND TRIM(COALESCE(snapshot, '')) = '')
             ORDER BY name LIMIT 1",
        )
        .bind(dataset)
        .fetch_optional(&self.pool)
        .await
        .context("failed to check which client uses the image")
    }

    fn row_to_domain(row: ClientRow) -> Result<Client> {
        let id = ClientId::from_string(row.id).map_err(|error| anyhow::anyhow!(error))?;

        let mac = MacAddress::parse(&row.mac).map_err(|error| anyhow::anyhow!(error))?;

        let ip = IpAddr::from_str(&row.ip)
            .with_context(|| format!("invalid stored client IP: {}", row.ip))?;

        let created_at = parse_datetime(&row.created_at)?;
        let updated_at = parse_datetime(&row.updated_at)?;

        let last_modified = row
            .last_modified
            .as_deref()
            .map(parse_datetime)
            .transpose()?;

        Ok(Client {
            id,
            name: row.name,
            mac,
            ip,
            master: row.master,
            enabled: row.enabled != 0,

            created_at,
            updated_at,

            snapshot: row.snapshot,
            block_store: row.block_store,
            target_iqn: row.target_iqn,
            writeback: row.writeback,
            last_modified,
            block_device: row.block_device,

            status: parse_status(row.status.as_deref()),
            mode: parse_mode(row.mode.as_deref()),
            pxe_mode: parse_pxe_mode(row.pxe_mode.as_deref()),

            keep_writeback: row.keep_writeback.unwrap_or(1) != 0,
            use_game_disk: row.use_game_disk.unwrap_or(0) != 0,
            // Selection lives in `client_game_disks`; populated by the
            // service layer after fetch.
            game_disks: Vec::new(),
            chap_user: row.chap_user,
            chap_secret: row.chap_secret,
            chap_enabled: row.chap_enabled.unwrap_or(0) != 0,
            installer_media_id: row.installer_media_id,
        })
    }
}

fn parse_datetime(value: &str) -> Result<DateTime<Utc>> {
    if let Ok(value) = DateTime::parse_from_rfc3339(value) {
        return Ok(value.with_timezone(&Utc));
    }

    if let Ok(value) = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S") {
        return Ok(value.and_utc());
    }

    Err(anyhow::anyhow!("invalid stored datetime: {value}"))
}

fn parse_status(value: Option<&str>) -> ClientStatus {
    match value
        .unwrap_or("provisioning")
        .to_ascii_lowercase()
        .as_str()
    {
        "ready" => ClientStatus::Ready,
        "online" => ClientStatus::Online,
        "offline" => ClientStatus::Offline,
        "error" => ClientStatus::Error,
        "disabled" => ClientStatus::Disabled,
        _ => ClientStatus::Provisioning,
    }
}

fn parse_mode(value: Option<&str>) -> BootMode {
    match value.unwrap_or("normal").to_ascii_lowercase().as_str() {
        "super" => BootMode::Super,
        _ => BootMode::Normal,
    }
}

fn parse_pxe_mode(value: Option<&str>) -> PxeMode {
    match value.unwrap_or("uefi").to_ascii_lowercase().as_str() {
        "bios" | "legacy" => PxeMode::Bios,
        _ => PxeMode::Uefi,
    }
}

pub(crate) async fn count_clients(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM clients")
        .fetch_one(pool)
        .await
}

pub(crate) async fn count_online_clients(pool: &SqlitePool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM clients WHERE status = 'Online'")
        .fetch_one(pool)
        .await
}

/// Counts reset records that still carry a storage operation requiring recovery.
pub(crate) async fn pending_reset_count(
    pool: &SqlitePool,
    client_id: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM client_offline_resets WHERE client_id = ? AND operation IS NOT NULL",
    )
    .bind(client_id)
    .fetch_one(pool)
    .await
}

/// Names in-flight work that must finish before a client can be deleted.
///
/// Each of these rows references the client without `ON DELETE CASCADE` and
/// stands for storage another workflow still owns, so deleting the client
/// row would fail (or orphan that storage). Returns `None` when deletion may
/// proceed.
pub(crate) async fn deletion_blocker(
    pool: &SqlitePool,
    client_id: &str,
) -> Result<Option<&'static str>, sqlx::Error> {
    let blocker: Option<String> = sqlx::query_scalar(
        "SELECT CASE
             WHEN EXISTS (SELECT 1 FROM super_sessions WHERE client_id = ?1 AND state != 'completed')
                 THEN 'super_session'
             WHEN EXISTS (SELECT 1 FROM legacy_super_exits WHERE client_id = ?1)
                 THEN 'legacy_super_exit'
             WHEN EXISTS (SELECT 1 FROM client_identity_caches WHERE client_id = ?1)
                 THEN 'identity_cache'
         END",
    )
    .bind(client_id)
    .fetch_one(pool)
    .await?;
    Ok(match blocker.as_deref() {
        Some("super_session") => Some("an incomplete Super session"),
        Some("legacy_super_exit") => Some("a pending legacy Super recovery"),
        Some("identity_cache") => Some("a client identity cache"),
        _ => None,
    })
}

/// Discards the idle reset deadline of a client whose writeback policy is about
/// to change to `keep_writeback`. Call it before storing the policy, in the same
/// transaction. A pending storage operation is kept.
///
/// Persistence that is turned off is marked as unverified. Whoever turns it off
/// must measure the disks once more and then call [`confirm_policy`]; otherwise
/// [`restore_unverified_policy`] turns it back on.
pub(crate) async fn prepare_policy_change(
    connection: &mut sqlx::SqliteConnection,
    client_id: &str,
    keep_writeback: bool,
) -> Result<(), sqlx::Error> {
    const CHANGES: &str =
        "client_id = ?1 AND ?2 <> (SELECT keep_writeback FROM clients WHERE id = ?1)";
    for statement in [
        format!("DELETE FROM client_offline_resets WHERE operation IS NULL AND {CHANGES}"),
        format!(
            "UPDATE client_offline_resets SET offline_since = NULL, completed = 0 WHERE {CHANGES}"
        ),
        "UPDATE clients SET policy_unverified = NOT ?2 WHERE id = ?1 AND ?2 <> keep_writeback"
            .to_owned(),
    ] {
        sqlx::query(&statement)
            .bind(client_id)
            .bind(keep_writeback)
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

/// Accept that persistence was turned off, once the disks proved unchanged.
pub(crate) async fn confirm_policy(
    connection: &mut sqlx::SqliteConnection,
    client_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE clients SET policy_unverified = 0 WHERE id = ?")
        .bind(client_id)
        .execute(connection)
        .await?;
    Ok(())
}

/// Turn persistence back on for `client_id`, or for every client, where turning
/// it off was never confirmed. Returns whether there was such a client.
///
/// The caller holds the client's mutation lock, or runs before anything else.
pub(crate) async fn restore_unverified_policy(
    executor: impl sqlx::SqliteExecutor<'_>,
    client_id: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let restored = sqlx::query(
        "UPDATE clients SET keep_writeback = 1, policy_unverified = 0
         WHERE policy_unverified <> 0 AND (?1 IS NULL OR id = ?1)",
    )
    .bind(client_id)
    .execute(executor)
    .await?
    .rows_affected();
    if restored > 0 {
        tracing::warn!(
            client_id,
            clients = restored,
            "turned persistence back on: turning it off was interrupted before the disks were measured again"
        );
    }
    Ok(restored > 0)
}

/// Store the measurement of a client's new disk. Without one, the client counts
/// as having saved changes.
pub(crate) async fn store_baseline(
    connection: &mut sqlx::SqliteConnection,
    client_id: &str,
    baseline: Option<&CloneBaseline>,
) -> Result<()> {
    let written = baseline
        .map(|baseline| i64::try_from(baseline.written))
        .transpose()?;
    sqlx::query("UPDATE clients SET reset_clone_guid = ?, reset_clone_written = ? WHERE id = ?")
        .bind(baseline.map(|baseline| &baseline.guid))
        .bind(written)
        .bind(client_id)
        .execute(connection)
        .await?;
    Ok(())
}

pub(crate) async fn has_open_super_session(
    pool: &SqlitePool,
    client_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM super_sessions WHERE client_id = ? AND state != 'completed')",
    )
    .bind(client_id)
    .fetch_one(pool)
    .await
}

/// Divert the client's next boot to WinPE NIC inventory.
///
/// Eligibility is checked in the same statement as the write: an installation
/// or Super session that starts concurrently must not have its boot taken over
/// by an inventory request. Returns the number of updated rows, so the caller
/// can report that the client was no longer eligible.
pub(crate) async fn request_inventory_boot(
    pool: &SqlitePool,
    client_id: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE clients SET inventory_boot_requested = 1
         WHERE id = ?1 AND lower(coalesce(mode, '')) != 'super'
           AND NOT EXISTS (SELECT 1 FROM installation_sessions WHERE closed_at IS NULL AND (client_id = ?1 OR json_extract(config_json,'$.super_client_id')=?1 OR EXISTS (SELECT 1 FROM json_each(config_json, '$.regression_clients') WHERE value=?1)))
           AND NOT EXISTS (SELECT 1 FROM super_sessions WHERE client_id = ?1 AND state != 'completed')",
    )
    .bind(client_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub(crate) async fn legacy_client_rows(pool: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
                r#"
                SELECT json_object(
                    'id', id,
                    'name', name,
                    'mac', mac,
                    'ip', ip,
                    'master', master,
                    'enabled', json(CASE WHEN enabled <> 0 THEN 'true' ELSE 'false' END),
                    'created_at', created_at,
                    'updated_at', updated_at,
                    'snapshot', snapshot,
                    'block_store', block_store,
                    'target_iqn', target_iqn,
                    'writeback', writeback,
                    'last_modified', last_modified,
                    'block_device', block_device,
                    'status', status,
                    'mode', mode,
                    'pxe_mode', pxe_mode,
                    'keep_writeback', json(CASE
                        WHEN keep_writeback IS NULL THEN 'null'
                        WHEN keep_writeback <> 0 THEN 'true'
                        ELSE 'false' END),
                    'use_game_disk', json(CASE
                        WHEN use_game_disk IS NULL THEN 'null'
                        WHEN use_game_disk <> 0 THEN 'true'
                        ELSE 'false' END),
                    'installer_media_id', installer_media_id,
                    'chap_enabled', json(CASE
                        WHEN chap_enabled IS NULL THEN 'null'
                        WHEN chap_enabled <> 0 THEN 'true'
                        ELSE 'false' END),
                    'legacy_super_state', CASE
                        WHEN EXISTS (SELECT 1 FROM legacy_super_exits e WHERE e.client_id = clients.id) THEN 'recovery_required'
                        WHEN EXISTS (SELECT 1 FROM super_sessions s WHERE s.client_id = clients.id AND s.state != 'completed') THEN NULL
                        WHEN clients.mode = 'super' THEN 'legacy'
                        ELSE NULL END,
                    'legacy_super_snapshot', (SELECT selected_snapshot FROM legacy_super_exits e WHERE e.client_id = clients.id),
                    'game_disks', json(COALESCE((
                        SELECT json_group_array(master_dataset)
                        FROM client_game_disks
                        WHERE client_id = clients.id
                    ), '[]'))
                )
                FROM clients
                ORDER BY name
                "#,
            )
            .fetch_all(pool)
            .await
}

pub(crate) async fn stored_mode_and_master(
    pool: &SqlitePool,
    client_id: &str,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    sqlx::query_as("SELECT mode, master FROM clients WHERE id = ?")
        .bind(client_id)
        .fetch_optional(pool)
        .await
}

pub(crate) async fn ids_by_target_iqn(
    pool: &SqlitePool,
    target_iqn: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM clients WHERE target_iqn = ?")
        .bind(target_iqn)
        .fetch_all(pool)
        .await
}

pub(crate) async fn game_disk_dependents(
    pool: &SqlitePool,
    dataset: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT DISTINCT client_id FROM client_game_disks WHERE master_dataset = ?")
        .bind(dataset)
        .fetch_all(pool)
        .await
}

pub(crate) async fn game_selection_rows(
    pool: &SqlitePool,
) -> Result<Vec<(String, String)>, sqlx::Error> {
    sqlx::query_as("SELECT client_id, master_dataset FROM client_game_disks")
        .fetch_all(pool)
        .await
}

pub(crate) async fn id_and_ip_by_mac(
    pool: &SqlitePool,
    mac: &str,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    sqlx::query_as("SELECT id, ip FROM clients WHERE mac = ?")
        .bind(mac)
        .fetch_optional(pool)
        .await
}

pub(crate) async fn consume_inventory_boot(
    pool: &SqlitePool,
    mac: &str,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query("UPDATE clients SET inventory_boot_requested = 0 WHERE mac = ? AND inventory_boot_requested = 1")
        .bind(mac)
        .execute(pool)
        .await
}

pub(crate) async fn id_and_media_by_normalized_mac(
    pool: &SqlitePool,
    mac: &str,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
                "SELECT id, installer_media_id FROM clients WHERE replace(replace(lower(mac),':',''),'-','') = ?",
            )
            .bind(mac)
            .fetch_optional(pool)
            .await
}

/// Persist the runtime storage/mode fields of a client.
///
/// Used by the Super mode toggle, which switches storage between a shared
/// master volume and a snapshot clone without going through the generic
/// client update path.
pub(crate) async fn persist_client_runtime_state(
    client: &crate::core::client::Client,
    pool: &sqlx::SqlitePool,
) -> Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE clients
        SET master = ?, snapshot = ?, block_device = ?, block_store = ?,
            target_iqn = ?, mode = ?, status = ?, last_modified = ?, updated_at = ?
        WHERE id = ?
        "#,
    )
    .bind(&client.master)
    .bind(&client.snapshot)
    .bind(&client.block_device)
    .bind(&client.block_store)
    .bind(&client.target_iqn)
    .bind(&client.mode)
    .bind(&client.status)
    .bind(&client.last_modified)
    .bind(client.updated_at.to_rfc3339())
    .bind(&client.id)
    .execute(pool)
    .await
}

/// Replaces the entire selection in one transaction.
pub(crate) async fn replace_game_selection(
    pool: &SqlitePool,
    client_id: &str,
    masters: &[String],
) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    sqlx::query("DELETE FROM client_game_disks WHERE client_id = ?")
        .bind(client_id)
        .execute(&mut *transaction)
        .await?;
    for master in masters {
        sqlx::query("INSERT INTO client_game_disks (client_id, master_dataset) VALUES (?, ?)")
            .bind(client_id)
            .bind(master)
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

#[derive(Debug, serde::Serialize, sqlx::FromRow)]
pub struct PendingClientRecovery {
    pub client_id: String,
    pub client_name: String,
    pub kind: String,
    pub failures: i64,
    pub retry_after: i64,
    pub last_error: Option<String>,
}

pub(crate) async fn pending_client_recoveries(
    pool: &SqlitePool,
) -> Result<Vec<PendingClientRecovery>, sqlx::Error> {
    sqlx::query_as(
        "SELECT c.id AS client_id, c.name AS client_name, 'storage_recovery' AS kind, r.failures, r.retry_after, r.last_error FROM client_offline_resets r JOIN clients c ON c.id = r.client_id WHERE r.operation IS NOT NULL UNION ALL SELECT c.id AS client_id, c.name AS client_name, 'boot_failure' AS kind, b.failures, 0 AS retry_after, b.last_error FROM client_boot_failures b JOIN clients c ON c.id = b.client_id ORDER BY retry_after, client_name COLLATE NOCASE",
    )
    .fetch_all(pool)
    .await
}

pub(crate) async fn enabled_client_metrics_rows(
    pool: &SqlitePool,
) -> Result<Vec<(String, String, Option<String>)>, sqlx::Error> {
    sqlx::query_as(
        r#"
        SELECT CAST(name AS TEXT), CAST(ip AS TEXT),
            CASE WHEN typeof(target_iqn) = 'text' THEN target_iqn END
        FROM clients
        WHERE CAST(enabled AS INTEGER) = 1
        "#,
    )
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{CreateClient, PxeMode};

    async fn seed_super_client(pool: &SqlitePool, session_states: &[&str]) {
        sqlx::raw_sql(
            "INSERT INTO images (id, name, os_type, size_gb, path, created_at, updated_at)
             VALUES ('image', 'master', 'windows', 20, '/tmp/master', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
             INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at)
             VALUES ('pc', 'PC001', '02:00:00:00:00:01', '192.0.2.10', 'tank/image/windows', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
        )
        .execute(pool)
        .await
        .unwrap();
        for (index, state) in session_states.iter().enumerate() {
            sqlx::query("INSERT INTO super_sessions (id, client_id, prior_image_id, working_clone, state, created_at, updated_at) VALUES (?, 'pc', 'image', ?, ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
                .bind(format!("session-{index}"))
                .bind(format!("tank/super-{index}"))
                .bind(state)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    async fn count(pool: &SqlitePool, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn failed_policy_update_keeps_idle_reset_tracking_for_retry() {
        let pool = crate::test_support::migrated_memory_pool().await;
        seed_super_client(&pool, &[]).await;
        sqlx::raw_sql(
            "INSERT INTO client_offline_resets (client_id, fingerprint) VALUES ('pc', '');
             CREATE TRIGGER reject_policy BEFORE UPDATE OF keep_writeback ON clients
             BEGIN SELECT RAISE(ABORT, 'policy update failed'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        let repository = ClientRepository::new(pool.clone());
        let id = ClientId::from_string("pc").unwrap();
        let mut client = repository.find_by_id(&id).await.unwrap().unwrap();
        client.keep_writeback = !client.keep_writeback;
        assert!(repository.update(&client).await.is_err());
        assert_eq!(count(&pool, "client_offline_resets").await, 1);
        assert_ne!(
            repository
                .find_by_id(&id)
                .await
                .unwrap()
                .unwrap()
                .keep_writeback,
            client.keep_writeback,
        );

        sqlx::query("DROP TRIGGER reject_policy")
            .execute(&pool)
            .await
            .unwrap();
        repository.update(&client).await.unwrap();
        assert_eq!(count(&pool, "client_offline_resets").await, 0);
    }

    #[tokio::test]
    async fn a_client_with_finished_super_sessions_can_be_deleted() {
        let pool = crate::test_support::migrated_memory_pool().await;
        seed_super_client(&pool, &["completed", "completed"]).await;
        assert_eq!(deletion_blocker(&pool, "pc").await.unwrap(), None);

        let deleted = ClientRepository::new(pool.clone())
            .delete(&ClientId::from_string("pc").unwrap())
            .await
            .unwrap();

        assert!(deleted);
        assert_eq!(count(&pool, "clients").await, 0);
        assert_eq!(count(&pool, "super_sessions").await, 0);
    }

    #[tokio::test]
    async fn an_incomplete_super_session_blocks_client_deletion() {
        let pool = crate::test_support::migrated_memory_pool().await;
        seed_super_client(&pool, &["completed", "active"]).await;

        assert!(deletion_blocker(&pool, "pc").await.unwrap().is_some());
        // Even if called directly, the repository keeps the session that still
        // owns a working clone, and with it the client.
        assert!(ClientRepository::new(pool.clone())
            .delete(&ClientId::from_string("pc").unwrap())
            .await
            .is_err());
        assert_eq!(count(&pool, "clients").await, 1);
        assert_eq!(count(&pool, "super_sessions").await, 2);
    }

    #[tokio::test]
    async fn failed_game_selection_replacement_preserves_previous_selection() {
        let pool = crate::test_support::memory_pool().await;
        sqlx::query(
            "CREATE TABLE client_game_disks (client_id TEXT, master_dataset TEXT, PRIMARY KEY (client_id, master_dataset))",
        )
        .execute(&pool)
        .await
        .unwrap();

        replace_game_selection(&pool, "client", &["original".into()])
            .await
            .unwrap();
        assert!(
            replace_game_selection(&pool, "client", &["duplicate".into(), "duplicate".into()])
                .await
                .is_err()
        );
        assert_eq!(
            game_selection_rows(&pool).await.unwrap(),
            vec![("client".into(), "original".into())]
        );
    }

    #[tokio::test]
    async fn listing_preserves_lookup_decoding_and_order() {
        let pool = crate::test_support::migrated_memory_pool().await;
        let repository = ClientRepository::new(pool.clone());
        assert!(repository.find_all().await.unwrap().is_empty());
        for (id, name, mac, ip) in [
            ("z", "Zulu", "AA-BB-CC-DD-EE-FF", "2001:db8::1"),
            ("a", "Alpha", "00:11:22:33:44:55", "192.168.1.2"),
        ] {
            sqlx::query("INSERT INTO clients (id,name,mac,ip,master,enabled,created_at,updated_at,snapshot,block_store,target_iqn,writeback,last_modified,block_device,status,mode,pxe_mode,keep_writeback,use_game_disk,chap_user,chap_secret,chap_enabled) VALUES (?,?,?,?,'diskless/windows',2,'2026-01-01T05:45:00+05:45','2026-01-01 00:00:00','diskless/windows@ready','store','iqn.test','writeback','2026-01-01 00:00:00','/dev/zvol/test','ONLINE','SUPER','legacy',2,2,'user','quoted\"secret',2)")
                .bind(id).bind(name).bind(mac).bind(ip).execute(&pool).await.unwrap();
        }
        for defaults in [false, true] {
            sqlx::query(
                "UPDATE clients SET enabled=0,keep_writeback=1,use_game_disk=0,chap_enabled=1",
            )
            .execute(&pool)
            .await
            .unwrap();
            if defaults {
                sqlx::query("UPDATE clients SET snapshot=NULL,block_store=NULL,target_iqn=NULL,writeback=NULL,last_modified=NULL,block_device=NULL,status=NULL,mode=NULL,pxe_mode=NULL,chap_user=NULL,chap_secret=NULL")
                    .execute(&pool).await.unwrap();
            }
            let expected = vec![
                repository.find_by_name("Alpha").await.unwrap().unwrap(),
                repository.find_by_name("Zulu").await.unwrap().unwrap(),
            ];
            let actual = repository.find_all().await.unwrap();
            assert_eq!(
                serde_json::to_value(&actual).unwrap(),
                serde_json::to_value(&expected).unwrap()
            );
            for (actual, expected) in actual.iter().zip(&expected) {
                assert_eq!(actual.chap_user, expected.chap_user);
                assert_eq!(actual.chap_secret, expected.chap_secret);
            }
        }
        for column in ["mac", "ip", "created_at", "updated_at", "last_modified"] {
            let previous: Option<String> =
                sqlx::query_scalar(&format!("SELECT {column} FROM clients WHERE id='a'"))
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            sqlx::query(&format!(
                "UPDATE clients SET {column}='invalid' WHERE id='a'"
            ))
            .execute(&pool)
            .await
            .unwrap();
            assert!(
                repository.find_all().await.is_err(),
                "accepted invalid {column}"
            );
            assert!(repository.find_by_name("Alpha").await.is_err());
            sqlx::query(&format!("UPDATE clients SET {column}=? WHERE id='a'"))
                .bind(previous)
                .execute(&pool)
                .await
                .unwrap();
        }
        for column in ["enabled", "keep_writeback", "use_game_disk", "chap_enabled"] {
            sqlx::query(&format!("UPDATE clients SET {column}=12.5 WHERE id='a'"))
                .execute(&pool)
                .await
                .unwrap();
            assert!(
                repository.find_all().await.is_err(),
                "accepted REAL {column}"
            );
            assert!(repository.find_by_name("Alpha").await.is_err());
            sqlx::query(&format!("UPDATE clients SET {column}=2 WHERE id='a'"))
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE clients SET chap_secret=? WHERE id='a'")
            .bind(vec![65_u8, 66])
            .execute(&pool)
            .await
            .unwrap();
        assert!(repository.find_all().await.is_err());
        assert!(repository.find_by_name("Alpha").await.is_err());
        let client_id = ClientId::from_string("a").unwrap();
        let client = repository.find_by_id(&client_id).await.unwrap().unwrap();
        assert_eq!(client.name, "Alpha");
        assert_eq!(client.chap_secret, None);
        repository.update(&client).await.unwrap();
        let secret_type: String =
            sqlx::query_scalar("SELECT typeof(chap_secret) FROM clients WHERE id='a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(secret_type, "blob");
        sqlx::query("UPDATE clients SET mode='super' WHERE id='a'")
            .execute(&pool)
            .await
            .unwrap();
        let boot_client = repository
            .find_nvmeof_client(&client_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(boot_client.name, "Alpha");
        assert_eq!(boot_client.mode.as_deref(), Some("super"));
        assert!(boot_client.is_super_client());
    }

    #[tokio::test]
    async fn listing_preserves_order_across_batches() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query("WITH RECURSIVE n(i) AS (SELECT 300 UNION ALL SELECT i-1 FROM n WHERE i>0) INSERT INTO clients (id,name,mac,ip,master,created_at,updated_at) SELECT 'pc-'||i,printf('PC%06d',i),printf('02:00:00:00:%02x:%02x',(i>>8)&255,i&255),printf('2001:db8::%x',i+1),'pending','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z' FROM n")
            .execute(&pool).await.unwrap();
        let clients = ClientRepository::new(pool).find_all().await.unwrap();
        assert_eq!(clients.len(), 301);
        for (index, client) in clients.iter().enumerate() {
            assert_eq!(client.name, format!("PC{index:06}"));
        }
    }

    #[test]
    fn parses_mac_addresses() {
        let mac = MacAddress::parse("AA-BB-CC-DD-EE-FF").expect("MAC should parse");

        assert_eq!(mac.as_str(), "aa:bb:cc:dd:ee:ff");
    }

    #[test]
    fn rejects_invalid_mac_addresses() {
        assert!(MacAddress::parse("invalid").is_err());
    }

    #[test]
    fn parses_datetime_rfc3339() {
        let value = parse_datetime("2026-08-16T08:00:00+00:00").expect("datetime should parse");

        assert_eq!(value.to_rfc3339(), "2026-08-16T08:00:00+00:00");
    }

    #[test]
    fn parses_legacy_datetime() {
        let value = parse_datetime("2026-08-16 08:00:00").expect("legacy datetime should parse");

        assert_eq!(
            value.format("%Y-%m-%d %H:%M:%S").to_string(),
            "2026-08-16 08:00:00"
        );
    }

    #[test]
    fn creates_valid_client_domain_object() {
        let client = Client::create(CreateClient {
            installer_media_id: None,
            enabled: None,
            name: "PC001".to_string(),
            mac: "AA:BB:CC:DD:EE:FF".to_string(),
            ip: "192.168.1.101".to_string(),
            master: "diskless/windows11".to_string(),

            snapshot: Some("diskless/windows11@snap-001".to_string()),

            block_store: None,
            block_device: None,
            target_iqn: None,

            pxe_mode: PxeMode::Uefi,
            keep_writeback: true,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap_enabled: false,
        })
        .expect("client should be valid");

        assert_eq!(client.name, "PC001");
        assert_eq!(client.mac.as_str(), "aa:bb:cc:dd:ee:ff");
        assert!(client.enabled);
    }

    #[tokio::test]
    async fn round_trips_a_client_through_the_mac_lookup() {
        let pool = crate::test_support::memory_pool().await;
        sqlx::query(
            r#"
            CREATE TABLE clients (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                mac TEXT NOT NULL,
                ip TEXT NOT NULL,
                master TEXT NOT NULL,
                enabled INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                snapshot TEXT,
                block_store TEXT,
                target_iqn TEXT,
                writeback TEXT,
                last_modified TEXT,
                block_device TEXT,
                status TEXT,
                mode TEXT,
                pxe_mode TEXT,
                keep_writeback INTEGER,
                use_game_disk INTEGER,
                chap_user TEXT,
                chap_secret TEXT,
                chap_enabled INTEGER NOT NULL DEFAULT 0,
                installer_media_id TEXT
            )
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let repository = ClientRepository::new(pool.clone());
        let client = Client::create(CreateClient {
            installer_media_id: None,
            enabled: None,
            name: "client-001122334455".to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            ip: "192.168.1.150".to_string(),
            master: "pending".to_string(),
            snapshot: None,
            block_store: None,
            block_device: None,
            target_iqn: None,
            pxe_mode: PxeMode::Uefi,
            keep_writeback: true,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap_enabled: false,
        })
        .expect("pending client should be valid");

        repository.insert(&client).await.unwrap();
        let found = repository
            .find_by_mac(&client.mac)
            .await
            .unwrap()
            .expect("registered client should be found by MAC");
        assert_eq!(found.id, client.id);
        assert_eq!(found.ip.to_string(), "192.168.1.150");
        assert!(found.target_iqn.is_none());
    }
}
