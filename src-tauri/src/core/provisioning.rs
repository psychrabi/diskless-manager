use crate::config::get_config;
use crate::core::client::Client;
use crate::core::provisioning_transaction::ProvisioningTransaction;
use crate::domain::provisioning::TargetIqn;
use crate::domain::storage::{ClientStorageSpec, StorageSource};
use crate::error::AppError;
use crate::infrastructure::command::run_command_async;
use crate::infrastructure::dhcp::{create_dhcp_entry_for_server, update_dhcp_config};
use crate::infrastructure::zfs::legacy::get_writeback_or_default_dataset_async;
use crate::state::AppState;
use log::{info, warn};
use sqlx::SqlitePool;

pub fn get_client_by_id(config: &crate::config::RuntimeConfig, client_id: &str) -> Option<Client> {
    let config = get_config(config);

    for client in &config.clients {
        if client.id.eq_ignore_ascii_case(client_id) {
            return Some(client.clone());
        }
    }

    None
}

/// Reject a client identity that already exists.
///
/// The runtime configuration no longer carries a client list, so uniqueness is
/// checked against the authoritative `clients` table before provisioning.
pub async fn check_duplicate_client(
    pool: &SqlitePool,
    name: &str,
    mac: &str,
    ip: &str,
) -> Result<Option<String>, sqlx::Error> {
    let conflict: Option<(String, String, String)> = sqlx::query_as(
        "SELECT name, mac, ip FROM clients \
         WHERE lower(name) = lower(?) OR upper(mac) = upper(?) OR ip = ? \
         LIMIT 1",
    )
    .bind(name)
    .bind(mac)
    .bind(ip)
    .fetch_optional(pool)
    .await?;

    Ok(conflict.map(|(existing_name, existing_mac, existing_ip)| {
        if name.eq_ignore_ascii_case(&existing_name) {
            format!("A client with name '{}' already exists", name)
        } else if ip == existing_ip {
            format!(
                "IP address {} is already in use by client '{}'",
                ip, existing_name
            )
        } else {
            format!(
                "MAC address {} is already in use by client '{}'",
                existing_mac, existing_name
            )
        }
    }))
}

fn configured_target_prefix(config: &crate::config::RuntimeConfig) -> String {
    let settings = get_config(config).settings;

    settings
        .get("iscsi")
        .and_then(|iscsi| iscsi.get("target_prefix"))
        .and_then(|value| value.as_str())
        .or_else(|| {
            settings
                .get("iscsi_target_prefix")
                .and_then(|value| value.as_str())
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("iqn.2024-01.com.diskless")
        .to_string()
}

/// Storage resources calculated for a diskless client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientStoragePaths {
    /// ZFS dataset used for the client's boot/writeback volume.
    pub dataset: String,

    /// iSCSI Qualified Name assigned to the client.
    pub target_iqn: String,

    /// LIO/targetcli backstore owned by the client.
    pub backstore: String,
}

impl ClientStoragePaths {
    /// Derive the iSCSI names without querying live ZFS state.
    ///
    /// Callers that only need the target IQN and backstore name must not pay
    /// for a `zfs list`; `new` adds the writeback dataset lookup on top.
    pub fn for_client(config: &crate::config::RuntimeConfig, client_id: &str) -> Self {
        let target_iqn = TargetIqn::for_client_name(&configured_target_prefix(config), client_id);

        Self {
            dataset: String::new(),
            target_iqn: target_iqn.as_str().to_string(),
            backstore: format!("block_{}", client_id.to_lowercase()),
        }
    }

    /// Build the default storage paths for a client.
    ///
    /// Resolves the writeback dataset with an async `zfs list`; callers must
    /// await this rather than block an async worker.
    pub async fn new(
        config: &crate::config::RuntimeConfig,
        client_id: &str,
        _client_mac: &str,
    ) -> Self {
        Self {
            dataset: get_writeback_or_default_dataset_async(config, client_id).await,
            ..Self::for_client(config, client_id)
        }
    }

    /// Replace the calculated dataset while preserving
    /// the iSCSI resources.
    pub fn with_dataset(mut self, dataset: impl Into<String>) -> Self {
        self.dataset = dataset.into();
        self
    }
}

pub async fn get_client_paths_with_master(
    config: &crate::config::RuntimeConfig,
    client_id: &str,
    client_mac: &str,
    _master: &str,
) -> ClientStoragePaths {
    let mut paths = ClientStoragePaths::new(config, client_id, client_mac).await;

    if let Some(client) = get_client_by_id(config, client_id) {
        if let Some(target_iqn) = client.target_iqn.filter(|value| !value.trim().is_empty()) {
            paths.target_iqn = target_iqn;
        }
    }

    paths
}

pub async fn save_client_config(
    config: &crate::config::RuntimeConfig,
    pool: &SqlitePool,
    client_data: &Client,
) -> bool {
    let mut cfg = get_config(config);
    let mut found = false;

    for client in cfg.clients.iter_mut() {
        if client.id.eq_ignore_ascii_case(&client_data.id) {
            *client = client_data.clone();
            found = true;
            break;
        }
    }

    if !found {
        cfg.clients.push(client_data.clone());
    }

    match crate::config::persist_config_client(pool, client_data).await {
        Ok(_) => {
            crate::config::set_config(config, &cfg);
            true
        }

        Err(error) => {
            warn!("Error saving client config: {}", error);
            false
        }
    }
}

/// Delete persisted client metadata after its infrastructure has been cleaned up.
pub async fn delete_client_config(
    config: &crate::config::RuntimeConfig,
    pool: &SqlitePool,
    client_id: &str,
) -> bool {
    info!("Deleting client config: {}", client_id);

    let mut cfg = get_config(config);

    cfg.clients
        .retain(|client| !client.id.eq_ignore_ascii_case(client_id));

    let id = match crate::domain::ClientId::from_string(client_id) {
        Ok(id) => id,
        Err(error) => {
            warn!("Invalid client id: {error}");
            return false;
        }
    };
    match crate::persistence::ClientRepository::new(pool.clone())
        .delete(&id)
        .await
    {
        Ok(_) => {
            crate::config::set_config(config, &cfg);
            true
        }
        Err(error) => {
            warn!("Error deleting client config: {error}");
            false
        }
    }
}

pub struct AddClientProvisioningRequest {
    pub name: String,
    pub mac: String,
    pub ip: String,
    pub master: String,
    pub snapshot: String,
    pub keep_writeback: Option<bool>,
    pub use_game_disk: Option<bool>,
}

/// Provision a client and atomically clean up resources if any
/// provisioning step fails.
///
/// The transaction covers:
///
/// 1. ZFS clone creation
/// 2. iSCSI target creation
/// 3. DHCP configuration
/// 4. Client configuration persistence
pub async fn add_client_provisioning(
    state: &AppState,
    request: AddClientProvisioningRequest,
) -> Result<serde_json::Value, AppError> {
    if request.master.is_empty() {
        return add_client_without_master(state, &request).await;
    }

    let AddClientProvisioningRequest {
        name,
        mac,
        ip,
        master,
        snapshot,
        keep_writeback,
        use_game_disk,
    } = request;

    // -----------------------------------------------------------------
    // Validate duplicates.
    // -----------------------------------------------------------------

    if let Some(duplicate) = check_duplicate_client(&state.db_pool, &name, &mac, &ip)
        .await
        .map_err(|error| {
            AppError::Internal(format!("failed to validate client identity: {error}"))
        })?
    {
        return Err(AppError::Validation(duplicate));
    }

    // -----------------------------------------------------------------
    // Calculate storage resources.
    // -----------------------------------------------------------------

    let mut paths = get_client_paths_with_master(&state.config, &name, &mac, &master).await;

    info!("Client storage paths: {:?}", paths);

    // -----------------------------------------------------------------
    // Create outer transaction.
    // -----------------------------------------------------------------

    let mut transaction = ProvisioningTransaction::new(state, name.clone());

    // -----------------------------------------------------------------
    // Step 1: Create ZFS resource.
    // -----------------------------------------------------------------

    let used_master_directly;

    if snapshot.is_empty() {
        paths.dataset = master.clone();
        used_master_directly = true;
    } else {
        used_master_directly = false;

        if let Err(error) = run_command_async(["zfs", "clone", &snapshot, &paths.dataset]).await {
            let provisioning_error = AppError::Command(format!(
                "Failed to create ZFS clone {} from {}: {}",
                paths.dataset, snapshot, error
            ));

            return Err(transaction.rollback_with_error(provisioning_error).await);
        }

        transaction.record_zfs_clone(paths.dataset.clone());
    }

    // -----------------------------------------------------------------
    // Step 2: Create iSCSI target.
    // -----------------------------------------------------------------

    let block_device = format!("/dev/zvol/{}", paths.dataset);

    let storage_spec = ClientStorageSpec {
        installer_iso: None,
        client_id: name.clone(),
        client_name: name.clone(),

        source: if used_master_directly {
            StorageSource::ExistingVolume(master.clone())
        } else {
            StorageSource::ExistingClientVolume(paths.dataset.clone())
        },

        dataset: paths.dataset.clone(),

        backstore: paths.backstore.clone(),

        target_iqn: paths.target_iqn.clone(),

        lun: 0,

        use_game_disk: use_game_disk.unwrap_or(false),

        // Legacy provisioning path: no per-client game selection.
        game_disks: Vec::new(),

        // Legacy provisioning path: preserves the open portal.
        chap: None,
    };

    let (_storage, iscsi_result) = match state
        .application
        .storage
        .create_client_storage_transaction(&storage_spec)
    {
        Ok(result) => result,

        Err(error) => {
            let provisioning_error = AppError::Command(format!(
                "Failed to setup iSCSI target '{}': {}",
                paths.target_iqn, error
            ));

            return Err(transaction.rollback_with_error(provisioning_error).await);
        }
    };

    // Register the exact resources created by the iSCSI
    // transaction.
    transaction.record_iscsi_target(
        paths.target_iqn.clone(),
        iscsi_result.backstores_created.clone(),
    );

    // -----------------------------------------------------------------
    // Step 3: Update DHCP.
    // -----------------------------------------------------------------

    let server_ip = state.settings.read().await.dhcp.next_server_ip.clone();
    let dhcp_entry = create_dhcp_entry_for_server(&name, &mac, &ip, &paths.target_iqn, &server_ip);

    if let Err(error) = update_dhcp_config(&name, &dhcp_entry, true).await {
        let provisioning_error =
            AppError::Config(format!("Failed to update DHCP config: {}", error));

        return Err(transaction.rollback_with_error(provisioning_error).await);
    }

    transaction.record_dhcp_entry(name.clone());

    // -----------------------------------------------------------------
    // Step 4: Persist configuration.
    // -----------------------------------------------------------------

    let now = chrono::Utc::now();

    let client_data = Client {
        installer_media_id: None,
        id: name.clone(),

        name: name.to_uppercase(),

        mac: mac.clone(),

        ip: ip.clone(),

        master: master.clone(),

        enabled: true,

        created_at: now,

        updated_at: now,

        snapshot: if used_master_directly {
            None
        } else {
            Some(snapshot.clone())
        },

        target_iqn: Some(paths.target_iqn.clone()),

        block_device: Some(block_device.clone()),

        block_store: Some(paths.backstore.clone()),

        writeback: if used_master_directly {
            None
        } else {
            Some(paths.dataset.clone())
        },

        last_modified: Some(now.format("%Y-%m-%d %H:%M:%S").to_string()),

        status: None,

        mode: if used_master_directly {
            Some("super".to_string())
        } else {
            None
        },

        pxe_mode: Some("uefi".to_string()),

        keep_writeback: keep_writeback.or(Some(true)),

        use_game_disk,
        chap_user: None,
        chap_secret: None,
        chap_enabled: None,
    };

    if !save_client_config(&state.config, &state.db_pool, &client_data).await {
        let provisioning_error =
            AppError::Config(format!("Failed to save client configuration for {}", name));

        return Err(transaction.rollback_with_error(provisioning_error).await);
    }

    // -----------------------------------------------------------------
    // Step 5: Restart DHCP.
    // -----------------------------------------------------------------

    if let Err(error) = run_command_async([
        "systemctl",
        "restart",
        crate::platform::detect().dhcp_service(),
    ])
    .await
    {
        warn!(
            "Failed to restart DHCP service after adding client {}: {}",
            name, error
        );
    }

    // -----------------------------------------------------------------
    // Commit.
    // -----------------------------------------------------------------

    transaction.commit();

    info!("Client {} provisioning completed successfully", name);

    Ok(serde_json::json!({
        "message": format!("Client {} added successfully", name)
    }))
}

/// Register a client that has no master image yet (the no-image enrollment path).
async fn add_client_without_master(
    state: &AppState,
    request: &AddClientProvisioningRequest,
) -> Result<serde_json::Value, AppError> {
    let now = chrono::Utc::now();

    let client_data = Client {
        installer_media_id: None,
        id: request.name.clone(),
        name: request.name.to_uppercase(),
        mac: request.mac.clone(),
        ip: request.ip.clone(),
        master: request.master.clone(),
        enabled: true,
        created_at: now,
        updated_at: now,
        snapshot: if request.snapshot.is_empty() {
            None
        } else {
            Some(request.snapshot.clone())
        },
        target_iqn: None,
        block_device: None,
        block_store: None,
        writeback: None,
        last_modified: Some(now.format("%Y-%m-%d %H:%M:%S").to_string()),
        status: None,
        mode: None,
        pxe_mode: Some("uefi".to_string()),
        keep_writeback: request.keep_writeback.or(Some(true)),
        use_game_disk: request.use_game_disk,
        chap_user: None,
        chap_secret: None,
        chap_enabled: None,
    };

    if !save_client_config(&state.config, &state.db_pool, &client_data).await {
        return Err(AppError::Config(format!(
            "Failed to save client configuration for {}",
            request.name
        )));
    }

    Ok(serde_json::json!({
        "message": format!(
            "Client {} added to configuration (no image selected)",
            request.name
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn client_storage_paths_build_expected_target_iqn() {
        let paths = ClientStoragePaths::new(
            &crate::config::RuntimeConfig::default(),
            "client_1",
            "00:11:22:33:44:55",
        )
        .await;

        assert_eq!(paths.target_iqn, "iqn.2024-01.com.diskless:client.client_1");
    }

    #[tokio::test]
    async fn client_storage_paths_build_expected_backstore() {
        let paths = ClientStoragePaths::new(
            &crate::config::RuntimeConfig::default(),
            "CLIENT_1",
            "00:11:22:33:44:55",
        )
        .await;

        assert_eq!(paths.backstore, "block_client_1");
    }

    #[tokio::test]
    async fn client_storage_paths_can_replace_dataset() {
        let paths = ClientStoragePaths::new(
            &crate::config::RuntimeConfig::default(),
            "client_1",
            "00:11:22:33:44:55",
        )
        .await
        .with_dataset("tank/writeback/CLIENT_1-disk");

        assert_eq!(paths.dataset, "tank/writeback/CLIENT_1-disk");

        assert_eq!(paths.target_iqn, "iqn.2024-01.com.diskless:client.client_1");

        assert_eq!(paths.backstore, "block_client_1");
    }

    #[tokio::test]
    async fn duplicate_client_identity_is_checked_against_the_database() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('client', 'PC001', '00:11:22:33:44:55', '192.168.1.101', 'diskless/image-disk/test', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let name = check_duplicate_client(&pool, "PC001", "00:11:22:33:44:66", "192.168.1.102")
            .await
            .unwrap()
            .unwrap();
        assert!(name.contains("name"), "{name}");

        let mac = check_duplicate_client(&pool, "PC002", "00:11:22:33:44:55", "192.168.1.102")
            .await
            .unwrap()
            .unwrap();
        assert!(mac.contains("MAC"), "{mac}");

        let ip = check_duplicate_client(&pool, "PC002", "00:11:22:33:44:66", "192.168.1.101")
            .await
            .unwrap()
            .unwrap();
        assert!(ip.contains("IP address"), "{ip}");

        assert!(
            check_duplicate_client(&pool, "PC002", "00:11:22:33:44:66", "192.168.1.102")
                .await
                .unwrap()
                .is_none()
        );
    }
}
