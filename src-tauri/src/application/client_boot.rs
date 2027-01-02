use crate::{
    core::{client::ClientManager, reconciliation::storage_spec_for_client},
    domain::ClientId,
    persistence::{
        repositories::{client, installation::InstallationRepository},
        ClientRepository,
    },
    state::AppState,
};
use anyhow::{Context, Result};
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub(crate) enum InventoryBootError {
    #[error("Client not found: {0}")]
    NotFound(String),
    #[error("client has an open installation session; finish or close it before requesting an inventory boot")]
    InstallationOpen,
    #[error("client is in a Super session; finish it before requesting an inventory boot")]
    SuperOpen,
    #[error("client is no longer eligible for an inventory boot; finish or close its installation or Super session and retry")]
    EligibilityChanged,
    #[error("WinPE inventory image is missing or empty: {0}; publish it before requesting an inventory boot")]
    AssetMissing(&'static str),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

/// Request one WinPE inventory boot for an enrolled client, provisioned or not.
/// The PXE dispatcher consumes the flag; this never modifies client storage.
/// Installation and Super sessions own the next boot until they close.
pub(crate) async fn request_inventory_boot(
    pool: &sqlx::SqlitePool,
    http_root: &std::path::Path,
    client_id: &str,
) -> Result<String, InventoryBootError> {
    // `client_id` may be a name or MAC; every query below uses the ID.
    let existing = ClientManager::new(pool.clone())
        .find(client_id)
        .await
        .context("Failed to load client")?
        .ok_or_else(|| InventoryBootError::NotFound(client_id.to_owned()))?;
    if InstallationRepository::new(pool.clone())
        .active(&existing.id)
        .await
        .context("Failed to check installation sessions")?
        .is_some()
    {
        return Err(InventoryBootError::InstallationOpen);
    }
    if client::has_open_super_session(pool, &existing.id)
        .await
        .context("Failed to check Super sessions")?
        || existing.is_super_client()
    {
        return Err(InventoryBootError::SuperOpen);
    }
    // Without its WinPE files the client would fail the boot it was sent to.
    for asset in ["wimboot", "BCD", "boot.sdi", "boot-inventory.wim"] {
        match tokio::fs::metadata(http_root.join("boot/winpe").join(asset)).await {
            Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {}
            Ok(_) => return Err(InventoryBootError::AssetMissing(asset)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(InventoryBootError::AssetMissing(asset));
            }
            Err(error) => {
                return Err(InventoryBootError::Internal(
                    anyhow::Error::new(error).context("Failed to check the WinPE inventory image"),
                ));
            }
        }
    }
    // Re-check session ownership in the write. The lookups above only select
    // the error to show, and cannot guarantee no session has opened since.
    if client::request_inventory_boot(pool, &existing.id)
        .await
        .context("Failed to request inventory boot")?
        == 0
    {
        return Err(InventoryBootError::EligibilityChanged);
    }
    tracing::info!(client_id = %existing.id, "requested WinPE NIC inventory boot");
    Ok(existing.name)
}

fn boot_server_ip(settings: &crate::core::config::Settings) -> String {
    let next = settings.dhcp.next_server_ip.trim();
    if next.is_empty() {
        settings.server.ip_address.trim().to_string()
    } else {
        next.to_string()
    }
}

/// A super client outside any managed session. Booting it would export its
/// image as writable storage, so it must exit Super mode first. This includes
/// rows assigned an image directly without the stored super flag.
fn is_legacy_super(client: &crate::domain::Client, has_incomplete_session: bool) -> bool {
    client.is_super_client() && !has_incomplete_session
}

fn client_menu_path(
    client: &crate::domain::Client,
    settings: &crate::core::config::Settings,
) -> Result<PathBuf> {
    let root = PathBuf::from(&settings.http.root_dir);
    let relative = crate::infrastructure::pxe::client_mac_script_path(client.mac.as_str());
    anyhow::ensure!(
        crate::infrastructure::pxe::is_managed_script_path(&root, &relative),
        "refusing unsafe iPXE menu path: {relative}"
    );
    Ok(root.join(relative))
}

pub async fn read_custom_client_menu(
    client: &crate::domain::Client,
    settings: &crate::core::config::Settings,
) -> Result<Option<String>> {
    let path = client_menu_path(client, settings)?;
    let contents = match tokio::fs::read_to_string(path).await {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            crate::infrastructure::command::read_file_with_sudo(&client_menu_path(
                client, settings,
            )?)
            .map_err(|error| anyhow::anyhow!("cannot read client iPXE menu: {error}"))?
            .context("client iPXE menu does not exist")?
        }
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        contents.starts_with("#!ipxe"),
        "existing client menu is invalid"
    );
    Ok((!crate::infrastructure::pxe::is_manager_generated_menu(&contents)).then_some(contents))
}

pub async fn restore_client_menu(
    client: &crate::domain::Client,
    settings: &crate::core::config::Settings,
    contents: &str,
) -> Result<()> {
    anyhow::ensure!(
        contents.starts_with("#!ipxe"),
        "saved client menu is invalid"
    );
    crate::infrastructure::dhcp::restore_client_ipxe_menu(settings, client.mac.as_str(), contents)
        .await
}

pub async fn backup_custom_client_menu(
    clients: &ClientRepository,
    client: &crate::domain::Client,
    settings: &crate::core::config::Settings,
) -> Result<()> {
    if let Some(contents) = read_custom_client_menu(client, settings).await? {
        clients
            .save_boot_menu_backup(client.id.as_str(), &contents)
            .await?;
    }
    Ok(())
}

pub async fn render_client_menu(
    clients: &ClientRepository,
    client: &crate::domain::Client,
    settings: &crate::core::config::Settings,
    super_boot: Option<crate::infrastructure::dhcp::SuperBootReservation>,
    assigned_windows: bool,
    computer_name: Option<String>,
) -> Result<String> {
    if super_boot.is_none() {
        if let Some(contents) = clients.boot_menu_backup(client.id.as_str()).await? {
            restore_client_menu(client, settings, &contents).await?;
            clients.delete_boot_menu_backup(client.id.as_str()).await?;
            return Ok(contents);
        }
        if let Some(contents) = read_custom_client_menu(client, settings).await? {
            return Ok(contents);
        }
    }

    let target_iqn = client
        .target_iqn
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let target_iqn = match (target_iqn, super_boot.as_ref()) {
        (Some(iqn), _) => iqn,
        (None, Some(crate::infrastructure::dhcp::SuperBootReservation::Deny)) => "",
        _ => anyhow::bail!("client has no target IQN for iPXE menu"),
    };
    let chap = match (
        client.chap_enabled,
        client.chap_user.as_deref(),
        client.chap_secret.as_deref(),
    ) {
        (true, Some(username), Some(password))
            if !username.trim().is_empty() && !password.is_empty() =>
        {
            Some(crate::infrastructure::iscsi::ChapCredentials {
                username: username.to_string(),
                password: password.to_string(),
            })
        }
        _ => None,
    };
    let reservation = crate::infrastructure::dhcp::BootReservation {
        client_name: client.name.clone(),
        computer_name,
        mac: client.mac.to_string(),
        ip: client.ip.to_string(),
        target_iqn: target_iqn.to_string(),
        server_ip: boot_server_ip(settings),
        chap,
        super_boot,
        assigned_windows,
        boot_file: None,
    };
    Ok(crate::infrastructure::dhcp::render_client_ipxe(
        &reservation,
    ))
}

/// Restore a menu saved by an earlier Super-session implementation.
pub async fn restore_legacy_client_menu_backup(
    clients: &ClientRepository,
    client: &crate::domain::Client,
    settings: &crate::core::config::Settings,
) -> Result<()> {
    if let Some(contents) = clients.boot_menu_backup(client.id.as_str()).await? {
        restore_client_menu(client, settings, &contents).await?;
        clients.delete_boot_menu_backup(client.id.as_str()).await?;
    }
    Ok(())
}

/// Complete boot storage readiness and render the client's final iPXE script.
pub async fn ensure_client_boot_ready(
    state: &AppState,
    id: &str,
    requesting_mac: &str,
) -> Result<String> {
    let id = ClientId::from_string(id.to_owned()).map_err(|error| anyhow::anyhow!(error))?;
    let readiness_started = std::time::Instant::now();
    let clients = ClientRepository::new(state.db_pool.clone());
    let client = clients
        .find_by_id(&id)
        .await?
        .context("client disappeared while waiting for boot readiness")?;
    let requesting_mac = crate::domain::MacAddress::parse(requesting_mac)
        .map_err(|error| anyhow::anyhow!("invalid requesting MAC: {error}"))?;
    let current_mac_owner = clients
        .find_by_mac(&requesting_mac)
        .await?
        .context("requesting MAC was reassigned while waiting for boot readiness")?;
    anyhow::ensure!(
        current_mac_owner.id == client.id && client.mac == requesting_mac,
        "requesting MAC no longer belongs to this client"
    );
    anyhow::ensure!(client.enabled, "client was disabled before boot readiness");
    if let Some(script) =
        crate::application::installation_service::InstallationService::new(state.clone())
            .boot_for_client(id.as_str())
            .await?
    {
        return Ok(script);
    }
    let pending_legacy_exit: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM legacy_super_exits WHERE client_id = ?")
            .bind(id.as_str())
            .fetch_one(&state.db_pool)
            .await?;
    anyhow::ensure!(
        pending_legacy_exit == 0,
        "Legacy Super exit recovery is pending; an administrator must retry the offline exit before this client can boot"
    );
    let session = state
        .application
        .super_sessions
        .get_for_client(id.as_str())
        .await?;
    let has_incomplete_session = session
        .as_ref()
        .is_some_and(|session| session.state != crate::persistence::SuperSessionState::Completed);
    if is_legacy_super(&client, has_incomplete_session) {
        anyhow::bail!("Legacy Super client requires an administrator to exit Super mode offline and select a managed image snapshot");
    }
    anyhow::ensure!(
        !client.master.trim().is_empty() && client.master != "pending",
        "client has no assigned boot image"
    );
    if client
        .target_iqn
        .as_deref()
        .map_or(true, |value| value.trim().is_empty())
    {
        anyhow::bail!("client has no persisted iSCSI target IQN");
    }
    anyhow::ensure!(
        client
            .block_store
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty()),
        "client has no persisted iSCSI backstore"
    );
    let dataset = if client
        .snapshot
        .as_deref()
        .is_some_and(|snapshot| !snapshot.trim().is_empty())
    {
        client
            .writeback
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .context("snapshot-backed client has no persisted writeback dataset")?
    } else {
        client.master.as_str()
    };
    let expected_device = format!("/dev/zvol/{dataset}");
    anyhow::ensure!(
        client.block_device.as_deref() == Some(expected_device.as_str()),
        "client block device does not match its persisted boot dataset"
    );
    crate::application::client_lifecycle::validate_boot_storage_owner(state, &client).await?;
    crate::application::client_lifecycle::retry_pending_recovery(state, id.as_str()).await?;
    let session = state
        .application
        .super_sessions
        .get_for_client(id.as_str())
        .await?;
    let mut spec = storage_spec_for_client(
        &state.config,
        &state.application.storage,
        &state.db_pool,
        &client,
    )
    .await?
    .context("client has no storage configuration")?;
    let super_boot = match session.as_ref() {
        Some(session) if session.state == crate::persistence::SuperSessionState::Active => {
            let result = async {
                anyhow::ensure!(
                    client.is_super_mode(),
                    "active Super session and client boot mode are inconsistent"
                );
                let media = match session.installer_media_id.as_deref() {
                    Some(media_id) => Some(
                        state
                            .installer_media_service()
                            .await
                            .verify_integrity(media_id)
                            .await?,
                    ),
                    None => None,
                };
                if let Some((master, checkpoint)) = session.master_checkpoint() {
                    anyhow::ensure!(
                        master == client.master,
                        "Super Client master assignment changed"
                    );
                    let (master, checkpoint) = (master.to_owned(), checkpoint.to_owned());
                    let images = state.application.images.clone();
                    let exists = tokio::task::spawn_blocking(move || {
                        images.has_super_checkpoint(&master, &checkpoint)
                    })
                    .await??;
                    anyhow::ensure!(exists, "Super checkpoint is missing");
                }
                if let Some((master, base)) = session.isolated_base() {
                    anyhow::ensure!(
                        master == client.master,
                        "Super Client master assignment changed"
                    );
                    let origin = format!("{master}@{base}");
                    let working = session.working_clone.clone();
                    let images = state.application.images.clone();
                    tokio::task::spawn_blocking(move || {
                        images.verify_super_working_volume(&working, &origin)
                    })
                    .await??;
                }
                spec.dataset = session.boot_dataset().to_owned();
                spec.source =
                    crate::domain::storage::StorageSource::ExistingVolume(spec.dataset.clone());
                spec.backstore =
                    crate::application::StorageService::super_session_working_backstore(
                        &session.working_clone,
                    );
                spec.use_game_disk = false;
                spec.game_disks.clear();
                let installer_iso = media.as_ref().map(|media| media.managed_path.clone());
                let target = crate::application::StorageService::build_super_session_iscsi_spec(
                    &spec,
                    installer_iso,
                )?;
                state
                    .application
                    .storage
                    .verify_super_session_target(&target)?;
                Ok::<_, anyhow::Error>(match media {
                    Some(media) => crate::infrastructure::dhcp::SuperBootReservation::Installer {
                        media_type: media.media_type,
                        firmware: client.pxe_mode.clone(),
                    },
                    None => crate::infrastructure::dhcp::SuperBootReservation::WorkingClone,
                })
            }
            .await;
            match result {
                Ok(boot) => Some(boot),
                Err(error) => {
                    return Err(error).context("active Super-session boot validation failed")
                }
            }
        }
        Some(session) if session.state != crate::persistence::SuperSessionState::Completed => {
            anyhow::bail!(
                "Super session is {:?} and cannot boot until recovery completes",
                session.state
            )
        }
        _ => {
            // A prewarmed spare may satisfy this boot; the normal additive
            // readiness below still validates and exposes the result. A bad
            // or missing spare is never allowed to block a safe boot.
            let adopted = crate::application::writeback_spare_service::try_consume_for_boot(
                state, &client, &spec,
            )
            .await?;
            let storage = state.application.storage.clone();
            let desired = spec.clone();
            let storage_started = std::time::Instant::now();
            tokio::task::spawn_blocking(move || storage.ensure_client_storage_for_boot(&desired))
                .await??;
            tracing::info!(
                client_id = id.as_str(),
                adopted_spare = adopted,
                elapsed_ms = storage_started.elapsed().as_millis(),
                "PXE storage readiness ensured"
            );
            None
        }
    };

    // CHAP may have been generated while building the spec; render from the
    // canonical persisted metadata consumed by iPXE.
    let client = clients
        .find_by_id(&id)
        .await?
        .context("client disappeared after boot storage readiness")?;
    let settings = state.settings.read().await.clone();
    let assigned_windows = state
        .application
        .images
        .get(&client.master)
        .await
        .map(|image| image.os_type == crate::core::image::OsType::Windows)
        .unwrap_or(false);
    // A durable installation session owns the boot payload: scoped credentials, the
    // recipe's boot commands and its disk-identity gate. A session that fails
    // validation denies boot instead of silently falling back to the generic
    // installer menu, which is bound to neither the client's disk size nor session.
    // A computer name chosen for this client wins over one made from its name.
    let computer_name =
        crate::application::client_personalization::load(&state.db_pool, id.as_str())
            .await?
            .and_then(|stored| stored.plan.computer_name)
            .or_else(|| crate::infrastructure::pxe::derive_computer_name(&client.name));
    let ordinary_boot = super_boot.is_none();
    let script = render_client_menu(
        &clients,
        &client,
        &settings,
        super_boot,
        assigned_windows,
        computer_name,
    )
    .await?;
    let script = if ordinary_boot && settings.client_features.enable_experimental_nvme_target {
        state
            .application
            .nvmeof_boot
            .boot_script(
                &id,
                std::path::Path::new(&settings.http.root_dir),
                &boot_server_ip(&settings),
                script,
            )
            .await?
    } else {
        script
    };
    let fingerprint =
        crate::application::client_lifecycle::lifecycle_fingerprint(state, &client).await?;
    sqlx::query("INSERT INTO client_offline_resets(client_id, fingerprint, offline_since, completed, failures, retry_after, last_error) VALUES (?, ?, NULL, 0, 0, 0, NULL) ON CONFLICT(client_id) DO UPDATE SET fingerprint = excluded.fingerprint, offline_since = NULL, completed = 0, failures = 0, retry_after = 0, last_error = NULL")
        .bind(id.as_str())
        .bind(&fingerprint)
        .execute(&state.db_pool)
        .await?;
    sqlx::query("DELETE FROM client_boot_failures WHERE client_id = ?")
        .bind(id.as_str())
        .execute(&state.db_pool)
        .await?;
    // iPXE closes its iSCSI session before the OS opens its own to the same
    // LUN. Record the bounded handoff before the script leaves the server so
    // the lifecycle sweep cannot start its reset timer mid-boot. The record is
    // bookkeeping, not a safety gate: storage is already published and
    // verified above, and deletion still requires a confirmed disconnection
    // plus the full reset delay, so a write failure warns instead of denying.
    if let Err(error) = crate::application::boot_handoff_service::arm(
        &state.db_pool,
        id.as_str(),
        &fingerprint,
        i64::from(settings.client_lifecycle.boot_handoff_seconds),
        chrono::Utc::now().timestamp(),
    )
    .await
    {
        tracing::warn!(
            client_id = id.as_str(),
            %error,
            "failed to record the boot handoff window"
        );
    }
    if let Err(error) = crate::infrastructure::iscsi::discard_closed_connections(client.ip).await {
        tracing::warn!(client_id = id.as_str(), %error, "could not discard closed iSCSI connections");
    }
    tracing::info!(
        client_id = id.as_str(),
        elapsed_ms = readiness_started.elapsed().as_millis(),
        "PXE boot readiness completed"
    );
    Ok(script)
}

pub async fn record_boot_failure(state: &AppState, id: &str, error: &str) -> Result<()> {
    ClientRepository::new(state.db_pool.clone())
        .find_by_id(&ClientId::from_string(id.to_owned()).map_err(|error| anyhow::anyhow!(error))?)
        .await?
        .context("client disappeared while recording boot failure")?;
    let now = chrono::Utc::now().timestamp();
    record_boot_failure_row(&state.db_pool, id, error, now).await?;
    crate::application::boot_handoff_service::record_failure(&state.db_pool, id, error, now).await
}

/// Persist a boot-provisioning diagnostic for a client the caller already
/// validated. Background sweeps use this directly; anything reachable from a
/// request goes through [`record_boot_failure`].
pub(crate) async fn record_boot_failure_row(
    pool: &sqlx::SqlitePool,
    id: &str,
    error: &str,
    now: i64,
) -> Result<()> {
    sqlx::query("INSERT INTO client_boot_failures(client_id, failures, last_failed_at, last_error) VALUES (?, 1, ?, ?) ON CONFLICT(client_id) DO UPDATE SET failures = client_boot_failures.failures + 1, last_failed_at = excluded.last_failed_at, last_error = excluded.last_error")
        .bind(id)
        .bind(now)
        .bind(error)
        .execute(pool)
        .await
        .context("failed to persist boot provisioning diagnostics")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_legacy_super;
    use crate::{domain::Client, persistence::ClientRepository};
    use chrono::Utc;

    fn client(mode: Option<&str>) -> Client {
        Client {
            installer_media_id: None,
            id: crate::domain::ClientId::from_string("client").unwrap(),
            name: "Client".into(),
            mac: crate::domain::MacAddress::parse("00:11:22:33:44:55").unwrap(),
            ip: "192.0.2.1".parse().unwrap(),
            master: "pool/master".into(),
            enabled: true,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            snapshot: None,
            block_store: None,
            target_iqn: None,
            writeback: None,
            last_modified: None,
            block_device: None,
            status: crate::domain::ClientStatus::Offline,
            mode: if mode == Some("super") {
                crate::domain::BootMode::Super
            } else {
                crate::domain::BootMode::Normal
            },
            pxe_mode: crate::domain::PxeMode::Uefi,
            keep_writeback: false,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap_user: None,
            chap_secret: None,
            chap_enabled: false,
        }
    }

    #[test]
    fn only_super_clients_without_an_incomplete_session_are_legacy() {
        assert!(is_legacy_super(&client(Some("super")), false));
        assert!(!is_legacy_super(&client(Some("super")), true));
        let mut snapshot_clone = client(None);
        snapshot_clone.snapshot = Some("pool/master@ready".into());
        assert!(!is_legacy_super(&snapshot_clone, false));
    }

    #[test]
    fn direct_image_assignment_without_the_super_flag_is_legacy() {
        assert!(is_legacy_super(&client(None), false));
        assert!(!is_legacy_super(&client(None), true));
    }

    #[test]
    fn generated_menus_are_recognized_without_classifying_custom_menus() {
        assert!(crate::infrastructure::pxe::is_manager_generated_menu(
            "#!ipxe\n# Client-specific iPXE script generated by diskless-manager.\n"
        ));
        assert!(crate::infrastructure::pxe::is_manager_generated_menu(
            "#!ipxe\n# Super installer boot for pc\n"
        ));
        assert!(crate::infrastructure::pxe::is_manager_generated_menu(
            "#!ipxe\n# Super-session boot denied\n"
        ));
        assert!(!crate::infrastructure::pxe::is_manager_generated_menu(
            "#!ipxe\nmenu My custom boot\n"
        ));
    }

    #[tokio::test]
    async fn super_boot_policy_does_not_replace_custom_client_menus() {
        let root = tempfile::tempdir().unwrap();
        let mut settings = crate::core::config::Settings::default();
        settings.http.root_dir = root.path().to_string_lossy().into_owned();
        let mut client = client(Some("super"));
        client.target_iqn = Some("iqn.test:client".into());
        let relative = crate::infrastructure::pxe::client_mac_script_path(client.mac.as_str());
        let menu = root.path().join(relative);
        tokio::fs::create_dir_all(menu.parent().unwrap())
            .await
            .unwrap();

        let pool = crate::test_support::migrated_memory_pool().await;
        let clients = ClientRepository::new(pool);

        for (boot, expected) in [
            (
                crate::infrastructure::dhcp::SuperBootReservation::Deny,
                "Super-session boot denied",
            ),
            (
                crate::infrastructure::dhcp::SuperBootReservation::Installer {
                    media_type: crate::persistence::InstallerMediaType::LinuxIso,
                    firmware: crate::domain::PxeMode::Uefi,
                },
                "Super installer boot for client",
            ),
            (
                crate::infrastructure::dhcp::SuperBootReservation::WorkingClone,
                "Client-specific iPXE script generated by diskless-manager",
            ),
        ] {
            tokio::fs::write(&menu, "#!ipxe\necho custom boot menu\n")
                .await
                .unwrap();
            let script =
                super::render_client_menu(&clients, &client, &settings, Some(boot), false, None)
                    .await
                    .unwrap();
            let custom = tokio::fs::read_to_string(&menu).await.unwrap();
            assert!(script.contains(expected), "{script}");
            assert!(custom.contains("custom boot menu"), "{custom}");
        }
    }
}
