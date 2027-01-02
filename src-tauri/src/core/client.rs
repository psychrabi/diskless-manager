use crate::domain::storage::CloneBaseline;
use crate::persistence::repositories::client::{clear_idle_reset_on_policy_change, store_baseline};
use chrono::{DateTime, Utc};
use log::info;
use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqlitePool;
use uuid::Uuid;

/// Core Client type with DateTime fields for business logic
#[derive(Clone, Serialize, Deserialize)]
pub struct Client {
    pub id: String,
    pub name: String,
    pub mac: String,
    pub ip: String,
    pub master: String, // Using 'master' to match legacy model
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub snapshot: Option<String>,
    pub block_store: Option<String>,
    pub target_iqn: Option<String>,
    pub writeback: Option<String>,
    pub last_modified: Option<String>,
    pub block_device: Option<String>,
    pub status: Option<String>,
    pub mode: Option<String>,
    pub pxe_mode: Option<String>,
    pub keep_writeback: Option<bool>,
    pub use_game_disk: Option<bool>,
    pub installer_media_id: Option<String>,
    #[serde(skip_serializing)]
    pub chap_user: Option<String>,
    #[serde(skip_serializing)]
    pub chap_secret: Option<String>,
    pub chap_enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateClientRequest {
    pub name: String,
    pub mac: String,
    pub ip: String,
    pub master: String,
    pub enabled: Option<bool>,
    pub snapshot: Option<String>,
    pub keep_writeback: Option<bool>,
    pub use_game_disk: Option<bool>,
    pub game_disks: Option<Vec<String>>,
    /// Enforce one-way iSCSI CHAP (server-generated credentials).
    /// `None` preserves the legacy open portal.
    pub chap_enabled: Option<bool>,
    pub block_store: Option<String>,
    pub block_device: Option<String>,
    pub target_iqn: Option<String>,
    pub installer_media_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateClientRequest {
    pub name: Option<String>,
    pub mac: Option<String>,
    pub ip: Option<String>,
    pub master: Option<String>,
    pub snapshot: Option<String>,
    /// Set when a full client form selects or clears installation media.
    pub installer_media_id: Option<String>,
    pub keep_writeback: Option<bool>,
    pub use_game_disk: Option<bool>,
    /// Explicit per-client game master selection. `None` keeps the stored
    /// selection; `Some` replaces it wholesale.
    pub game_disks: Option<Vec<String>>,
    /// Toggle one-way iSCSI CHAP enforcement. Secrets are server-managed;
    /// this only flips enforcement (credentials are ensured separately).
    pub chap_enabled: Option<bool>,
    pub enabled: Option<bool>,
    pub block_store: Option<String>,
    pub block_device: Option<String>,
    pub target_iqn: Option<String>,
    /// Writeback dataset. Set by storage provisioning; preserved otherwise.
    pub writeback: Option<String>,
    pub action: Option<String>,
    pub make_super: Option<bool>,
}

impl Client {
    /// Map a legacy row, falling back to the current time for unparseable
    /// timestamps and to UEFI only when no boot firmware is stored.
    fn from_legacy_row(row: ClientRow) -> Self {
        let timestamp = |value: &str| {
            DateTime::parse_from_rfc3339(value)
                .map(Into::into)
                .unwrap_or_else(|_| Utc::now())
        };
        Self {
            id: row.id,
            name: row.name,
            mac: row.mac,
            ip: row.ip,
            master: row.master,
            enabled: row.enabled,
            created_at: timestamp(&row.created_at),
            updated_at: timestamp(&row.updated_at),
            snapshot: row.snapshot,
            block_store: row.block_store,
            target_iqn: row.target_iqn,
            writeback: row.writeback,
            last_modified: row.last_modified,
            block_device: row.block_device,
            status: row.status,
            mode: row.mode,
            // Updates write every column back, so the stored mode must
            // survive the round trip or BIOS clients flip to UEFI.
            pxe_mode: row.pxe_mode.or_else(|| Some("uefi".to_string())),
            keep_writeback: row.keep_writeback,
            use_game_disk: row.use_game_disk,
            chap_user: row.chap_user,
            chap_secret: row.chap_secret,
            chap_enabled: row.chap_enabled,
            installer_media_id: row.installer_media_id,
        }
    }

    pub fn new(req: CreateClientRequest) -> anyhow::Result<Self> {
        let mac = normalize_mac(&req.mac)?;

        Ok(Self {
            id: Uuid::new_v4().to_string(),
            name: req.name,
            mac,
            ip: req.ip,
            master: req.master,
            enabled: req.enabled.unwrap_or(true),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            snapshot: req.snapshot,
            block_store: req.block_store,
            target_iqn: req.target_iqn,
            writeback: None,
            last_modified: Some(Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()),
            block_device: req.block_device,
            status: None,
            mode: None,
            pxe_mode: Some("uefi".to_string()),
            keep_writeback: req.keep_writeback,
            use_game_disk: req.use_game_disk,
            installer_media_id: req.installer_media_id,
            chap_user: None,
            chap_secret: None,
            chap_enabled: None,
        })
    }

    /// Check if client is in super mode
    pub fn is_super_mode(&self) -> bool {
        matches!(self.mode.as_deref(), Some("super"))
    }

    /// Check if client has a snapshot assigned
    pub fn has_snapshot(&self) -> bool {
        self.snapshot
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    /// Whether this client's storage points at an image directly, with no
    /// clone of a snapshot.
    pub fn is_direct_image_assignment(&self) -> bool {
        let master = self.master.trim();
        !master.is_empty() && !master.eq_ignore_ascii_case("pending") && !self.has_snapshot()
    }

    /// Whether this client is the super client. The assignment decides, not
    /// only the stored mode flag.
    pub fn is_super_client(&self) -> bool {
        self.is_super_mode() || self.is_direct_image_assignment()
    }
}

fn normalize_mac(mac: &str) -> anyhow::Result<String> {
    Ok(crate::domain::client::MacAddress::parse(mac)?.to_string())
}

/// Columns decoded into [`ClientRow`] by the legacy client manager. Casts and
/// `typeof` guards normalize loosely typed legacy rows.
macro_rules! legacy_client_columns {
    () => {
        "
            CAST(id AS TEXT) AS id,
            CAST(name AS TEXT) AS name,
            CAST(mac AS TEXT) AS mac,
            CAST(ip AS TEXT) AS ip,
            CAST(master AS TEXT) AS master,
            CASE WHEN enabled <> 0 THEN 1 ELSE 0 END AS enabled,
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
            CASE WHEN keep_writeback IS NULL THEN NULL
                 WHEN keep_writeback <> 0 THEN 1 ELSE 0 END AS keep_writeback,
            CASE WHEN use_game_disk IS NULL THEN NULL
                 WHEN use_game_disk <> 0 THEN 1 ELSE 0 END AS use_game_disk,
            CASE WHEN typeof(chap_user) = 'text' THEN chap_user END AS chap_user,
            CASE WHEN typeof(chap_secret) = 'text' THEN chap_secret END AS chap_secret,
            CASE WHEN chap_enabled IS NULL THEN NULL
                 WHEN chap_enabled <> 0 THEN 1 ELSE 0 END AS chap_enabled,
            CAST(installer_media_id AS TEXT) AS installer_media_id
        "
    };
}

pub struct ClientManager {
    pool: SqlitePool,
}

#[derive(sqlx::FromRow)]
struct ClientRow {
    id: String,
    name: String,
    mac: String,
    ip: String,
    master: String,
    enabled: bool,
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
    keep_writeback: Option<bool>,
    use_game_disk: Option<bool>,
    chap_user: Option<String>,
    chap_secret: Option<String>,
    chap_enabled: Option<bool>,
    installer_media_id: Option<String>,
}

impl ClientManager {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Upsert without deleting the existing row or its lifecycle/history records.
    /// Used by create(), update() methods and config.rs
    pub async fn upsert_client(
        executor: impl sqlx::SqliteExecutor<'_>,
        client: &Client,
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"
            INSERT INTO clients (
                id, name, mac, ip, master, snapshot, block_store, target_iqn,
                writeback, block_device, status, mode, pxe_mode, keep_writeback,
                use_game_disk, chap_user, chap_secret, chap_enabled,
                installer_media_id, created_at, last_modified, enabled, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET
                name = excluded.name, mac = excluded.mac, ip = excluded.ip,
                master = excluded.master, snapshot = excluded.snapshot,
                block_store = excluded.block_store, target_iqn = excluded.target_iqn,
                writeback = excluded.writeback, block_device = excluded.block_device,
                status = excluded.status, mode = excluded.mode, pxe_mode = excluded.pxe_mode,
                keep_writeback = excluded.keep_writeback, use_game_disk = excluded.use_game_disk,
                chap_user = excluded.chap_user, chap_secret = excluded.chap_secret,
                chap_enabled = excluded.chap_enabled,
                installer_media_id = excluded.installer_media_id,
                created_at = excluded.created_at, last_modified = excluded.last_modified,
                enabled = excluded.enabled, updated_at = excluded.updated_at
            "#,
        )
        .bind(&client.id)
        .bind(&client.name)
        .bind(&client.mac)
        .bind(&client.ip)
        .bind(&client.master)
        .bind(&client.snapshot)
        .bind(&client.block_store)
        .bind(&client.target_iqn)
        .bind(&client.writeback)
        .bind(&client.block_device)
        .bind(&client.status)
        .bind(&client.mode)
        .bind(client.pxe_mode.as_ref().unwrap_or(&"uefi".to_string()))
        .bind(client.keep_writeback.unwrap_or(true))
        .bind(client.use_game_disk.unwrap_or(false))
        .bind(&client.chap_user)
        .bind(&client.chap_secret)
        .bind(client.chap_enabled.unwrap_or(false))
        .bind(&client.installer_media_id)
        .bind(client.created_at.to_rfc3339())
        .bind(&client.last_modified)
        .bind(client.enabled)
        .bind(client.updated_at.to_rfc3339())
        .execute(executor)
        .await?;

        Ok(())
    }

    pub async fn list(&self) -> anyhow::Result<Vec<Client>> {
        let rows = sqlx::query_as::<_, ClientRow>(concat!(
            "SELECT ",
            legacy_client_columns!(),
            " FROM clients ORDER BY name"
        ))
        .fetch_all(&self.pool)
        .await?;

        let clients: Vec<Client> = rows.into_iter().map(Client::from_legacy_row).collect();

        Ok(clients)
    }

    pub async fn get(&self, id: &str) -> anyhow::Result<Client> {
        self.find(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Client not found: {}", id))
    }

    /// Look a client up by its ID only. `None` means no such client.
    pub async fn find_by_id(&self, id: &str) -> anyhow::Result<Option<Client>> {
        let row = sqlx::query_as::<_, ClientRow>(concat!(
            "SELECT ",
            legacy_client_columns!(),
            " FROM clients WHERE id = ?"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Client::from_legacy_row))
    }

    /// Look a client up by ID, name or MAC. `None` means no such client.
    ///
    /// Resolve to the client's ID before locking or querying related tables:
    /// mutation locks and per-client records are keyed by ID.
    pub async fn find(&self, id: &str) -> anyhow::Result<Option<Client>> {
        let row = sqlx::query_as::<_, ClientRow>(concat!(
            "SELECT ",
            legacy_client_columns!(),
            " FROM clients WHERE id = ? OR name = ? OR mac = ?"
        ))
        .bind(id)
        .bind(id)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Client::from_legacy_row))
    }

    pub async fn create(&self, req: CreateClientRequest) -> anyhow::Result<Client> {
        let client = Client::new(req)?;

        Self::upsert_client(&self.pool, &client).await?;

        info!("Client '{}' created with MAC {}", client.name, client.mac);
        Ok(client)
    }

    pub async fn update(&self, id: &str, req: UpdateClientRequest) -> anyhow::Result<Client> {
        self.update_measured(id, req, None).await
    }

    /// Update a client together with the baseline of a disk just made for it.
    /// A changed writeback policy discards the idle reset deadline in the same
    /// transaction.
    pub async fn update_measured(
        &self,
        id: &str,
        req: UpdateClientRequest,
        baseline: Option<&CloneBaseline>,
    ) -> anyhow::Result<Client> {
        let mut client = self.get(id).await?;
        let full_form_update = req.master.is_some();

        if let Some(name) = req.name {
            client.name = name;
        }
        if let Some(mac) = req.mac {
            client.mac = mac;
        }
        if let Some(ip) = req.ip {
            client.ip = ip;
        }
        if let Some(master) = req.master {
            client.master = master;
        }
        if full_form_update {
            client.installer_media_id = req.installer_media_id;
        }
        client.snapshot = req.snapshot;
        // Storage pointers are only overwritten when the request carries
        // them: partial updates (game toggle, rename, IP change) must not
        // wipe the persisted iSCSI/ZFS references.
        if req.block_store.is_some() {
            client.block_store = req.block_store;
        }
        if req.target_iqn.is_some() {
            client.target_iqn = req.target_iqn;
        }
        if req.block_device.is_some() {
            client.block_device = req.block_device;
        }
        // Only overwrite when the request carries a value: partial updates
        // (rename, IP change) must not wipe the persisted writeback.
        if req.writeback.is_some() {
            client.writeback = req.writeback;
        }
        if let Some(keep_writeback) = req.keep_writeback {
            client.keep_writeback = Some(keep_writeback);
        }
        if let Some(use_game_disk) = req.use_game_disk {
            client.use_game_disk = Some(use_game_disk);
        }
        if let Some(chap_enabled) = req.chap_enabled {
            client.chap_enabled = Some(chap_enabled);
        }
        if let Some(enabled) = req.enabled {
            client.enabled = enabled;
        }
        client.updated_at = Utc::now();
        client.last_modified = Some(client.updated_at.format("%Y-%m-%d %H:%M:%S").to_string());

        let mut transaction = self.pool.begin().await?;
        if let Some(keep_writeback) = client.keep_writeback {
            clear_idle_reset_on_policy_change(&mut transaction, &client.id, keep_writeback).await?;
        }
        Self::upsert_client(&mut *transaction, &client).await?;
        if baseline.is_some() {
            store_baseline(&mut transaction, &client.id, baseline).await?;
        }
        transaction.commit().await?;

        info!("Client '{}' updated", client.name);
        Ok(client)
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("chap_enabled", &self.chap_enabled)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod response_tests {
    use super::{Client, ClientManager};
    use chrono::Utc;

    #[tokio::test]
    async fn legacy_updates_keep_the_stored_boot_firmware() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at, pxe_mode) VALUES ('bios', 'PC-BIOS', '02:00:00:00:00:21', '192.0.2.21', 'pool/master', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'bios'), ('unset', 'PC-UNSET', '02:00:00:00:00:22', '192.0.2.22', 'pool/master', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL)")
            .execute(&pool)
            .await
            .unwrap();
        let manager = ClientManager::new(pool.clone());

        assert_eq!(
            manager.get("bios").await.unwrap().pxe_mode.as_deref(),
            Some("bios")
        );
        let renamed = manager
            .update(
                "bios",
                super::UpdateClientRequest {
                    name: Some("PC-BIOS-2".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(renamed.pxe_mode.as_deref(), Some("bios"));
        let stored: Option<String> =
            sqlx::query_scalar("SELECT pxe_mode FROM clients WHERE id = 'bios'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored.as_deref(), Some("bios"));

        let listed = manager.list().await.unwrap();
        let firmware = |id: &str| {
            listed
                .iter()
                .find(|client| client.id == id)
                .and_then(|client| client.pxe_mode.clone())
        };
        assert_eq!(firmware("bios").as_deref(), Some("bios"));
        // Rows without a stored mode still report the UEFI default.
        assert_eq!(firmware("unset").as_deref(), Some("uefi"));
    }

    #[test]
    fn super_detection_normalizes_snapshot_and_pending() {
        let mut client = Client::new(
            serde_json::from_value(serde_json::json!({
                "name": "PC001", "mac": "00:11:22:33:44:55", "ip": "192.0.2.1",
                "master": "tank/windows", "snapshot": "  "
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(client.is_super_client());
        client.master = "  PENDING  ".into();
        assert!(!client.is_super_client());
    }

    #[test]
    fn serialized_clients_do_not_include_chap_credentials() {
        let client = Client {
            installer_media_id: None,
            id: "id".to_string(),
            name: "PC001".to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            ip: "192.168.1.10".to_string(),
            master: "diskless/master".to_string(),
            enabled: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            snapshot: None,
            block_store: None,
            target_iqn: None,
            writeback: None,
            last_modified: None,
            block_device: None,
            status: None,
            mode: None,
            pxe_mode: None,
            keep_writeback: None,
            use_game_disk: None,
            chap_user: Some("chap-pc001".to_string()),
            chap_secret: Some("secret".to_string()),
            chap_enabled: Some(true),
        };

        assert!(!format!("{client:?}").contains("secret"));
        let encoded = serde_json::to_value(client).unwrap();
        assert!(encoded.get("chap_user").is_none());
        assert!(encoded.get("chap_secret").is_none());
    }

    #[tokio::test]
    async fn lookup_handles_non_text_legacy_chap_values() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, created_at, updated_at, chap_secret) VALUES ('legacy-id', 'PC001', '00:11:22:33:44:55', '192.168.1.10', 'pool/master', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', X'FF')")
            .execute(&pool)
            .await
            .expect("legacy row should be inserted");

        let client = ClientManager::new(pool)
            .get("legacy-id")
            .await
            .expect("non-text CHAP values should not hide existing clients");

        assert_eq!(client.id, "legacy-id");
        assert_eq!(client.chap_secret, None);
    }
}
