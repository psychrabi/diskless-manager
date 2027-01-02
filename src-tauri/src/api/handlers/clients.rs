use crate::persistence::repositories::client;
use crate::persistence::repositories::image;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use log::{error, info};
use serde_json::Value;

use crate::{
    api::error::{api_error, ApiResult},
    application::{
        client_boot::{self, InventoryBootError},
        image_service::{ImageService, SuperMasterAssignmentReserved},
    },
    core::client::{Client, ClientManager, CreateClientRequest, UpdateClientRequest},
    domain::storage::{ClientStorage, ClientStorageSpec, StorageSource, StorageVolume},
    persistence::repositories::image::ImageRepository,
    state::AppState,
    validation::{validate_ip_address, validate_mac_address},
};

mod actions;
mod assignment;

pub(crate) use assignment::apply_assignment_locked;
use assignment::update_client_assignment;

use actions::{
    reboot_client, reset_client_clean, reset_client_writeback, shutdown_client, toggle_super_mode,
    wake_client,
};

/// An explicit saved snapshot must belong to this master and never fall back.
fn select_super_snapshot<'a>(
    snapshots: &'a [crate::core::image::Image],
    master: &str,
    requested: Option<&str>,
) -> Result<Option<&'a crate::core::image::Image>, String> {
    if let Some(requested) = requested {
        return snapshots
            .iter()
            .find(|snapshot| format!("{master}@{}", snapshot.name) == requested)
            .map(Some)
            .ok_or_else(|| {
                "Requested Super snapshot does not belong to the assigned image or no longer exists"
                    .into()
            });
    }
    Ok(snapshots
        .iter()
        .find(|snapshot| snapshot.is_default)
        .or_else(|| snapshots.iter().max_by_key(|snapshot| snapshot.created_at)))
}

fn image_service(state: &AppState) -> ImageService {
    ImageService::with_backend(
        ImageRepository::new(state.db_pool.clone()),
        std::sync::Arc::new(crate::infrastructure::image::ZfsImageBackend::with_config(
            state.config.clone(),
        )),
    )
}

/// Log a client handler failure with its cause and return a generic 500.
/// The cause stays in the server log; the response carries only `message`.
pub(crate) fn client_internal_error(
    client_id: &str,
    message: &'static str,
    error: impl std::fmt::Display,
) -> (StatusCode, Json<serde_json::Value>) {
    tracing::error!(%client_id, error = %format_args!("{error:#}"), "{message}");
    crate::api::error::api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        message,
        serde_json::Value::Null,
    )
}

/// Convert a domain client into the legacy API row shared by the update
/// handler family.
pub(super) fn domain_to_legacy(client: crate::domain::Client) -> Client {
    use crate::domain::{BootMode, ClientStatus, PxeMode};

    Client {
        installer_media_id: client.installer_media_id,
        id: client.id.to_string(),
        name: client.name,
        mac: client.mac.to_string(),
        ip: client.ip.to_string(),
        master: client.master,
        enabled: client.enabled,
        created_at: client.created_at,
        updated_at: client.updated_at,
        snapshot: client.snapshot,
        block_store: client.block_store,
        target_iqn: client.target_iqn,
        writeback: client.writeback,
        last_modified: client
            .last_modified
            .map(|value| value.format("%Y-%m-%d %H:%M:%S").to_string()),
        block_device: client.block_device,
        status: Some(
            match client.status {
                ClientStatus::Provisioning => "Provisioning",
                ClientStatus::Ready => "Ready",
                ClientStatus::Online => "Online",
                ClientStatus::Offline => "Offline",
                ClientStatus::Error => "Error",
                ClientStatus::Disabled => "Disabled",
            }
            .to_string(),
        ),
        mode: Some(
            match client.mode {
                BootMode::Normal => "normal",
                BootMode::Super => "super",
            }
            .to_string(),
        ),
        pxe_mode: Some(
            match client.pxe_mode {
                PxeMode::Uefi => "uefi",
                PxeMode::Bios => "bios",
            }
            .to_string(),
        ),
        keep_writeback: Some(client.keep_writeback),
        use_game_disk: Some(client.use_game_disk),
        chap_user: client.chap_user,
        chap_secret: client.chap_secret,
        chap_enabled: Some(client.chap_enabled),
    }
}

// ============================================================================
// Storage helpers
// ============================================================================

/// Build the desired storage specification for a client.
///
/// When a snapshot is configured:
///
/// ```text
/// snapshot
///     │
///     ▼
/// ZFS clone
///     │
///     ▼
/// iSCSI LUN
/// ```
///
/// When no snapshot is configured, the client references the existing
/// master ZVOL instead:
///
/// ```text
/// existing master ZVOL
///     │
///     ▼
/// iSCSI LUN
/// ```
async fn build_storage_spec(
    config: &crate::config::RuntimeConfig,
    settings: &crate::core::config::Settings,
    client_id: &str,
    client_name: &str,
    master: &str,
    snapshot: Option<&str>,
    use_game_disk: bool,
) -> Result<ClientStorageSpec, String> {
    let client_name = client_name.trim();

    if client_name.is_empty() {
        return Err("Client name cannot be empty".to_string());
    }

    if master.trim().is_empty() {
        return Err("Master image cannot be empty".to_string());
    }

    let target_iqn = format!(
        "{}:client.{}",
        settings.iscsi.target_prefix,
        client_name.to_lowercase()
    );

    let backstore = format!("block_{}", client_name.to_lowercase());

    match snapshot {
        Some(snapshot) if !snapshot.trim().is_empty() => {
            let dataset =
                crate::infrastructure::zfs::legacy::get_writeback_or_default_dataset_async(
                    config,
                    client_name,
                )
                .await;

            Ok(ClientStorageSpec {
                installer_iso: None,
                client_id: client_id.to_string(),
                client_name: client_name.to_string(),
                source: StorageSource::Snapshot(snapshot.to_string()),
                dataset,
                backstore,
                target_iqn,
                lun: 0,
                use_game_disk,
                // Resolved selection is filled in by callers that manage
                // game disks (create/update); otherwise empty.
                game_disks: Vec::new(),
                // Same for CHAP: callers that enforce resolve credentials.
                chap: None,
            })
        }

        _ => {
            crate::validation::validate_managed_dataset(
                master,
                &crate::config::get_zpool_name(config),
            )
            .map_err(|error| format!("Invalid master dataset: {error}"))?;

            Ok(ClientStorageSpec {
                installer_iso: None,
                client_id: client_id.to_string(),
                client_name: client_name.to_string(),
                source: StorageSource::ExistingVolume(master.to_string()),
                dataset: master.to_string(),
                backstore,
                target_iqn,
                lun: 0,
                use_game_disk,
                game_disks: Vec::new(),
                chap: None,
            })
        }
    }
}

/// Replace a generated target IQN with the persisted IQN for an existing client.
///
/// New clients receive an IQN generated from the configured prefix. Existing
/// clients keep their persisted IQN so legacy targets are never renamed by a
/// reset, update, or delete operation.
fn preserve_persisted_target_iqn(spec: &mut ClientStorageSpec, client: &Client) {
    if let Some(target_iqn) = client
        .target_iqn
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        spec.target_iqn = target_iqn.to_string();
    }
}

/// Convert application storage information into the legacy client fields
/// stored in the clients table.
fn apply_storage_to_update_request(request: &mut UpdateClientRequest, storage: &ClientStorage) {
    // `block_store` is the LIO backstore NAME (reconciliation rebuilds LUN
    // specs from it); the device path lives in `block_device`. Storing a
    // device path here breaks repair, so never mix the two.
    request.block_store = Some(storage.backstore().to_string());

    request.block_device = Some(storage.block_device().display().to_string());

    request.target_iqn = Some(storage.target_iqn().to_string());

    // Persist the writeback dataset so inspection and repair can rebuild
    // the spec. Only snapshot clones own a writeback dataset.
    if matches!(storage.source, StorageSource::Snapshot(_)) {
        request.writeback = Some(storage.dataset().to_string());
    }
}

fn storage_configuration_changed(client: &Client, request: &UpdateClientRequest) -> bool {
    request
        .name
        .as_deref()
        .is_some_and(|name| name != client.name)
        || request
            .master
            .as_deref()
            .is_some_and(|master| master != client.master)
        || request.snapshot != client.snapshot
        || (request.master.is_some() && request.installer_media_id != client.installer_media_id)
}

async fn ensure_public_image_assignment(state: &AppState, master: &str) -> ApiResult<()> {
    let status: Option<String> = image::stored_image_status(&state.db_pool, master)
        .await
        .map_err(|error| {
            tracing::error!(%master, error = %format_args!("{error:#}"), "failed to validate image assignment");
            api_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not validate image assignment", Value::Null)
        })?;
    if status.is_some_and(|value| value != "ready") {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Only published ready images can be assigned",
            Value::Null,
        ));
    }
    Ok(())
}

fn is_unprovisioned_enrollment(client: &Client) -> bool {
    client.master == "pending"
        && client.snapshot.is_none()
        && client.target_iqn.is_none()
        && client.block_store.is_none()
        && client.block_device.is_none()
        && client.writeback.is_none()
}

/// Whether the game-disk configuration changed.
///
/// Game-only changes take a lightweight path that never touches the boot
/// clone: the flag flipped, or an explicit selection differs from storage.
fn game_configuration_changed(
    existing_use_game_disk: bool,
    stored_game_disks: &[String],
    request: &UpdateClientRequest,
) -> bool {
    request
        .use_game_disk
        .is_some_and(|enabled| enabled != existing_use_game_disk)
        || request
            .game_disks
            .as_ref()
            .is_some_and(|selection| selection.as_slice() != stored_game_disks)
}

/// Resolve an effective game selection against discovered masters.
///
/// Empty + switch on means all currently discovered masters; otherwise
/// the stored/requested list intersected with discovery.
pub(super) fn resolve_effective_game_selection(
    state: &AppState,
    use_game_disk: bool,
    stored_or_requested: &[String],
) -> anyhow::Result<Vec<String>> {
    // Without game disks the answer does not depend on the pool.
    if !use_game_disk && stored_or_requested.is_empty() {
        return Ok(Vec::new());
    }
    let discovered = state
        .application
        .storage
        .discover_game_masters()?
        .into_iter()
        .map(|master| master.dataset)
        .collect::<Vec<_>>();
    Ok(crate::application::storage_service::resolve_game_selection(
        use_game_disk,
        stored_or_requested,
        &discovered,
    ))
}

/// Replace a client's stored game master selection wholesale.
async fn persist_game_selection(
    pool: &sqlx::SqlitePool,
    client_id: &str,
    selection: &[String],
) -> ApiResult<()> {
    client::replace_game_selection(pool, client_id, selection)
        .await
        .map_err(|error| {
            client_internal_error(client_id, "Failed to save the game disk selection", error)
        })
}

/// Reconstruct the application-level storage object from the persisted
/// client record.
///
/// This is required when deleting/resetting a client because the actual
/// application storage object is not persisted separately.
async fn storage_from_client(
    config: &crate::config::RuntimeConfig,
    settings: &crate::core::config::Settings,
    client: &Client,
) -> Result<ClientStorage, String> {
    let mut spec = build_storage_spec(
        config,
        settings,
        &client.id,
        &client.name,
        &client.master,
        client.snapshot.as_deref(),
        client.use_game_disk.unwrap_or(false),
    )
    .await?;

    preserve_persisted_target_iqn(&mut spec, client);

    Ok(ClientStorage {
        client_id: spec.client_id.clone(),
        source: spec.source.clone(),
        volume: StorageVolume::new(
            spec.dataset.clone(),
            spec.block_device(),
            spec.backstore.clone(),
            spec.target_iqn.clone(),
            spec.lun,
        ),
        use_game_disk: spec.use_game_disk,
    })
}

/// Regenerate DHCP configuration after a client change.
pub(super) async fn refresh_dhcp(
    state: &AppState,
    settings: &crate::core::config::Settings,
    operation: &str,
) {
    if !settings.dhcp.enabled {
        return;
    }

    let dhcp_service = crate::services::DhcpService::new(settings.clone(), state.db_pool.clone());

    if let Err(e) = dhcp_service.reload_clients().await {
        tracing::warn!("Failed to reload DHCP service after {}: {}", operation, e);
    } else {
        info!("DHCP service reloaded successfully after {}", operation);
    }
}

// ============================================================================
// Client CRUD
// ============================================================================

pub async fn create_client(
    State(state): State<AppState>,
    Json(request): Json<CreateClientRequest>,
) -> ApiResult<Json<crate::domain::Client>> {
    // Serialize uniqueness checks and same-name storage provisioning without pausing existing clients.
    let _client_guard = state.client_mutations.lock_client_addresses().await;
    if validate_ip_address(&request.ip).is_err() || validate_mac_address(&request.mac).is_err() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Invalid client IP address or MAC address",
            Value::Null,
        ));
    }
    if request.installer_media_id.is_some() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Installer media is selected when creating an isolated image session",
            Value::Null,
        ));
    }

    info!("Creating client: {:?}", request);

    let settings = state.settings.read().await.clone();

    ensure_public_image_assignment(&state, &request.master).await?;

    if request.chap_enabled == Some(true) && !settings.client_features.enable_chap_authentication {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "CHAP authentication is disabled in System Settings",
            Value::Null,
        ));
    }

    // ------------------------------------------------------------------------
    // Build desired storage state.
    // ------------------------------------------------------------------------

    let mut storage_spec = build_storage_spec(
        &state.config,
        &settings,
        &request.name,
        &request.name,
        &request.master,
        request.snapshot.as_deref(),
        request.use_game_disk.unwrap_or(false),
    )
    .await
    .map_err(|error| {
        error!(
            "Invalid storage configuration for client '{}': {}",
            request.name, error
        );

        api_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid storage configuration: {error}"),
            Value::Null,
        )
    })?;

    // Resolve the game selection up front: empty + switch on means all
    // currently discovered masters.
    storage_spec.game_disks = resolve_effective_game_selection(
        &state,
        request.use_game_disk.unwrap_or(false),
        request.game_disks.as_deref().unwrap_or(&[]),
    )
    .map_err(|error| {
        error!(
            "Failed to resolve game selection for client '{}': {}",
            request.name, error
        );

        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to resolve game selection",
            Value::Null,
        )
    })?;

    // New clients only use CHAP when explicitly selected. Credentials
    // are generated up front (no client id exists yet), applied to the
    // provisioned target, and persisted after the insert succeeds. The
    // dispatcher reads the saved credentials when the client boots.
    let chap_enabled = request.chap_enabled.unwrap_or(false);
    storage_spec.chap = if chap_enabled {
        Some(
            crate::infrastructure::iscsi::ChapCredentials::generate(&request.name).map_err(
                |error| {
                    error!(
                        "Failed to generate CHAP credentials for client '{}': {}",
                        request.name, error
                    );

                    api_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to generate client CHAP credentials",
                        Value::Null,
                    )
                },
            )?,
        )
    } else {
        None
    };

    // ------------------------------------------------------------------------
    // Provision storage and persist the client through one application
    // transaction shared by every transport adapter.
    // ------------------------------------------------------------------------

    let create = crate::domain::CreateClient {
        installer_media_id: request.installer_media_id.clone(),
        enabled: request.enabled,
        name: request.name.clone(),
        mac: request.mac.clone(),
        ip: request.ip.clone(),
        master: request.master.clone(),
        snapshot: request.snapshot.clone(),
        block_store: None,
        block_device: None,
        target_iqn: None,
        pxe_mode: crate::domain::PxeMode::Uefi,
        keep_writeback: request.keep_writeback.unwrap_or(false),
        use_game_disk: request.use_game_disk.unwrap_or(false),
        game_disks: request.game_disks.clone().unwrap_or_default(),
        chap_enabled: request.chap_enabled.unwrap_or(false),
    };

    let client = state
        .application
        .provisioning
        .create_client(create, storage_spec, &settings.dhcp.next_server_ip)
        .await
        .map_err(|error| {
            if error.is::<SuperMasterAssignmentReserved>() {
                return client_master_reservation_conflict();
            }
            if error.is::<crate::application::provisioning_service::ClientIdentityTaken>()
                || error.is::<crate::application::provisioning_service::DirectImageInUse>()
            {
                return api_error(StatusCode::CONFLICT, error.to_string(), Value::Null);
            }
            error!("Failed to create client '{}': {:#}", request.name, error);

            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to create client",
                Value::Null,
            )
        })?;

    info!("Created client: {}", client.name);

    // Refresh client IP cache.
    if let Err(e) = state.refresh_client_ips().await {
        tracing::warn!("Failed to refresh client IPs cache: {}", e);
    }

    Ok(Json(client))
}

pub async fn update_client(
    State(state): State<AppState>,
    Path(requested): Path<String>,
    Extension(claims): Extension<crate::types::Claims>,
    Json(mut request): Json<UpdateClientRequest>,
) -> ApiResult<Json<Client>> {
    request.writeback = None;
    info!("Updating client");
    let manager = ClientManager::new(state.db_pool.clone());
    let not_found = || {
        api_error(
            StatusCode::NOT_FOUND,
            format!("Client not found: {requested}"),
            Value::Null,
        )
    };
    // The path may name the client by ID, name or MAC. Resolve it first: the
    // mutation lock and the reservation and recovery checks below are keyed
    // by ID, so an alias would bypass them.
    let id = manager
        .find(&requested)
        .await
        .map_err(|error| client_internal_error(&requested, "Failed to load client", error))?
        .ok_or_else(not_found)?
        .id;
    let _client_guard = if request.ip.is_some() {
        state.client_mutations.lock_client_and_addresses(&id).await
    } else {
        state.client_mutations.lock_client(&id).await
    };

    // ------------------------------------------------------------------------
    // Validate request.
    // ------------------------------------------------------------------------

    if let Some(ip) = &request.ip {
        if validate_ip_address(ip).is_err() {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "Invalid IPv4 address",
                Value::Null,
            ));
        }
    }

    if let Some(mac) = &request.mac {
        if validate_mac_address(mac).is_err() {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "Invalid MAC address",
                Value::Null,
            ));
        }
    }

    // Re-read under the lock: the client may have changed or been deleted.
    let existing_client = manager
        .find_by_id(&id)
        .await
        .map_err(|error| client_internal_error(&id, "Failed to load client", error))?
        .ok_or_else(not_found)?;

    // Drafts and verification candidates are session-owned; only a verified
    // publication may make an image assignable. UI hiding is supplemental.
    if let Some(master) = request.master.as_deref() {
        if !master.trim().is_empty() && master != "pending" {
            let image = ImageRepository::new(state.db_pool.clone())
                .get(master)
                .await
                .map_err(|error| {
                    tracing::error!(client_id = %id, %error, "failed to validate image assignment");
                    api_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to validate the assigned image",
                        Value::Null,
                    )
                })?;
            if image.is_some_and(|image| matches!(image.status.as_str(), "draft" | "verifying")) {
                return Err(api_error(StatusCode::CONFLICT, "Image is still in the image factory and cannot be assigned until verified publication", Value::Null));
            }
        }
    }

    let reserved = crate::application::client_storage_reservations::has_storage_reservation(
        &state.db_pool,
        &id,
    )
    .await
    .map_err(|error| {
        tracing::error!(client_id = %id, %error, "failed to check client storage reservation");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to check client storage reservation",
            Value::Null,
        )
    })?;
    if reserved && !matches!(request.action.as_deref(), Some("shutdown")) {
        return Err(api_error(StatusCode::CONFLICT, "Client storage is reserved by an installer session or hardware profile; close recovery or remove the profile before changing it", Value::Null));
    }

    if request.chap_enabled == Some(true)
        && !state
            .settings
            .read()
            .await
            .client_features
            .enable_chap_authentication
    {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "CHAP authentication is disabled in System Settings",
            Value::Null,
        ));
    }

    if request.action.as_deref().map_or(true, |action| {
        !matches!(action, "wake" | "reboot" | "shutdown")
    }) {
        let recovering: i64 = client::pending_reset_count(&state.db_pool, &id)
            .await
            .map_err(|error| {
                client_internal_error(&id, "Failed to check pending storage recovery", error)
            })?;
        if recovering != 0 {
            return Err(api_error(
                StatusCode::CONFLICT,
                "Client storage recovery is pending; retry after recovery completes",
                Value::Null,
            ));
        }
    }

    if request.installer_media_id.is_some() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Installer media cannot be attached to a client target; use an isolated image session",
            Value::Null,
        ));
    }
    if let Some(master) = request.master.as_deref() {
        ensure_public_image_assignment(&state, master).await?;
    }

    // ========================================================================
    // Action-based requests
    // ========================================================================

    if let Some(action) = &request.action {
        match action.as_str() {
            "wake" => return wake_client(&existing_client).await,
            "reboot" => return reboot_client(&state, &existing_client).await,
            "shutdown" => return shutdown_client(&state, &existing_client).await,
            "super" => {
                return toggle_super_mode(&state, &claims, &existing_client, &request).await;
            }
            "reset" | "reset_clean" => {
                let writeback = action == "reset";
                return tokio::spawn(async move {
                    let _guard = _client_guard;
                    if writeback {
                        reset_client_writeback(&state, &existing_client).await
                    } else {
                        reset_client_clean(&state, &existing_client).await
                    }
                })
                .await
                .map_err(|error| client_internal_error(&id, "Client reset task failed", error))?;
            }
            _ => {
                tracing::warn!("Unknown client action: {}", action);
            }
        }
    }

    // ========================================================================
    // Normal client update
    // ========================================================================

    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let _client_guard = _client_guard;
        runtime.block_on(async move {
            let stops_keeping = request.keep_writeback == Some(false)
                && existing_client.keep_writeback != Some(false);
            let update = update_client_assignment(
                state.clone(),
                manager,
                id.clone(),
                existing_client,
                request,
            );
            if stops_keeping {
                update_stopping_persistence(&state, &id, update).await
            } else {
                update.await
            }
        })
    })
    .await
    .map_err(|error| {
        tracing::error!(%error, "Client assignment worker failed");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Client assignment worker failed",
            Value::Null,
        )
    })?
}

/// Run an update that turns a client's persistence off. Refused when the client
/// has saved changes; when it turns out to have written until the update was
/// stored, persistence is turned back on. The caller holds the client's
/// mutation lock.
pub(super) async fn update_stopping_persistence(
    state: &AppState,
    id: &str,
    update: impl std::future::Future<Output = ApiResult<Json<Client>>>,
) -> ApiResult<Json<Client>> {
    use crate::application::client_groups::{refuse_saved_changes, verify_stopped, GroupError};
    let group_error = super::client_groups::group_error;
    refuse_saved_changes(state, id).await.map_err(group_error)?;
    let result = update.await;
    if result.is_err() {
        if let Err(error) = client::restore_unverified_policy(&state.db_pool, Some(id)).await {
            tracing::error!(client_id = %id, %error, "could not turn persistence back on after a failed update; the next lifecycle check does");
        }
        return result;
    }
    verify_stopped(state, id).await.map_err(|error| {
        let refused = matches!(error, GroupError::SavedChanges(_));
        let (status, Json(mut body)) = group_error(error);
        if refused {
            let message = body["message"].as_str().unwrap_or_default();
            body["message"] = Value::from(format!(
                "{message} Persistence stays on; any other changes in this request were saved."
            ));
        }
        (status, Json(body))
    })?;
    result
}

fn client_master_reservation_conflict() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::CONFLICT,
        SuperMasterAssignmentReserved.to_string(),
        Value::Null,
    )
}

#[derive(Debug, serde::Deserialize)]
pub struct LegacySuperExitRequest {
    /// Fully qualified selected assignment, such as `pool/windows@ready`.
    pub snapshot: String,
}

/// Explicitly move an unmanaged legacy Super client to a selected image snapshot.
pub async fn exit_legacy_super(
    State(state): State<AppState>,
    Extension(claims): Extension<crate::types::Claims>,
    Path(id): Path<String>,
    Json(request): Json<LegacySuperExitRequest>,
) -> ApiResult<Json<crate::domain::Client>> {
    if !claims.is_admin() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Only administrators can exit legacy Super mode",
            Value::Null,
        ));
    }
    let current = ClientManager::new(state.db_pool.clone())
        .get(&id)
        .await
        .map_err(|_| api_error(StatusCode::NOT_FOUND, "Client not found", Value::Null))?;
    if crate::utils::network::is_online(&current.ip).await {
        return Err(api_error(
            StatusCode::CONFLICT,
            "Legacy Super exit requires the client to be offline",
            Value::Null,
        ));
    }
    state
        .super_client_service()
        .await
        .exit_legacy(&current.id, &request.snapshot)
        .await
        .map(Json)
        .map_err(|error| {
            let detail = format!("{error:#}");
            let conflict = detail.contains("offline")
                || detail.contains("active iSCSI")
                || detail.contains("mounted")
                || detail.contains("pending")
                || detail.contains("legacy Super")
                || detail.contains("snapshot");
            tracing::warn!(client_id = %current.id, error = %detail, conflict, "legacy Super exit failed");
            if conflict {
                api_error(
                    StatusCode::CONFLICT,
                    "Legacy Super exit conflicts with the client's current state",
                    Value::Null,
                )
            } else {
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Legacy Super exit could not be completed",
                    Value::Null,
                )
            }
        })
}

// ============================================================================
// Delete client
// ============================================================================

/// Queue a one-shot WinPE inventory boot without changing the client's storage.
pub async fn request_inventory_boot(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let http_root = std::path::PathBuf::from(&state.settings.read().await.http.root_dir);
    let name = client_boot::request_inventory_boot(&state.db_pool, &http_root, &id)
        .await
        .map_err(|error| {
            let status = match error {
                InventoryBootError::NotFound(_) => StatusCode::NOT_FOUND,
                InventoryBootError::InstallationOpen
                | InventoryBootError::SuperOpen
                | InventoryBootError::EligibilityChanged
                | InventoryBootError::AssetMissing(_) => StatusCode::CONFLICT,
                InventoryBootError::Internal(source) => {
                    tracing::error!(client_id = %id, error = %format_args!("{source:#}"), "inventory boot request failed");
                    return api_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        source.to_string(),
                        serde_json::Value::Null,
                    );
                }
            };
            api_error(status, error.to_string(), serde_json::Value::Null)
        })?;
    Ok(Json(serde_json::json!({
        "message": format!("Inventory boot requested for '{name}'"),
    })))
}

#[cfg(test)]
mod error_contract_tests {
    use axum::http::StatusCode;

    fn admin_claims() -> crate::types::Claims {
        crate::types::Claims {
            sub: "admin".into(),
            username: "admin".into(),
            role: "admin".into(),
            exp: i64::MAX,
            iat: 0,
            session_version: 0,
        }
    }

    #[test]
    fn super_save_selects_exact_snapshot_instead_of_default() {
        let snapshot = |name: &str, is_default| crate::core::image::Image {
            id: name.into(),
            name: name.into(),
            kind: crate::core::image::ImageKind::Snapshot,
            os_type: crate::core::image::OsType::Windows,
            size_gb: 1,
            path: "/tmp/unused".into(),
            format: crate::core::image::ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: Some("master-id".into()),
            source_snapshot: None,
            checksum: None,
            is_default,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let snapshots = vec![snapshot("old", true), snapshot("saved", false)];
        let selected =
            super::select_super_snapshot(&snapshots, "tank/windows", Some("tank/windows@saved"))
                .unwrap()
                .unwrap();
        assert_eq!(selected.name, "saved");
        assert!(
            super::select_super_snapshot(&snapshots, "tank/windows", Some("tank/other@saved"))
                .is_err()
        );
        assert!(super::select_super_snapshot(
            &snapshots,
            "tank/windows",
            Some("tank/windows@missing")
        )
        .is_err());
        assert_eq!(
            super::select_super_snapshot(&snapshots, "tank/windows", None)
                .unwrap()
                .unwrap()
                .name,
            "old"
        );
    }

    #[test]
    fn persistence_change_does_not_request_storage_recreation() {
        let client = super::Client::new(serde_json::from_value(serde_json::json!({
            "name": "PC001", "mac": "00:11:22:33:44:55", "ip": "192.168.1.101", "master": "pool/master", "snapshot": "pool/master@ready", "keep_writeback": false
        })).unwrap()).unwrap();
        let mut request: super::UpdateClientRequest = serde_json::from_value(serde_json::json!({"name": "PC001", "master": "pool/master", "snapshot": "pool/master@ready", "keep_writeback": true})).unwrap();
        assert!(!super::storage_configuration_changed(&client, &request));
        request.snapshot = Some("pool/master@new".into());
        assert!(super::storage_configuration_changed(&client, &request));
    }

    async fn test_state() -> super::AppState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        for (id, name, os) in [
            ("img-win", "tank/image/windows", "windows"),
            ("img-linux", "tank/image/linux", "linux"),
            ("img-rev", "tank/image/windows-rev", "windows"),
        ] {
            sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, created_at, updated_at) VALUES (?, ?, 'master', ?, 50, '/dev/zvol/x', 'raw', 'ready', ?, ?)")
                .bind(id)
                .bind(name)
                .bind(os)
                .bind(&now)
                .bind(&now)
                .execute(&pool)
                .await
                .unwrap();
        }
        super::AppState {
            server_builds: Default::default(),
            health_cache: Default::default(),
            config: crate::config::RuntimeConfig::default(),
            client_mutations: crate::state::ClientMutationLocks::default(),
            settings: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::core::config::Settings::default(),
            )),
            db_pool: pool.clone(),
            data_dir: std::path::PathBuf::new(),
            client_ips: std::sync::Arc::new(tokio::sync::RwLock::new(Vec::new())),
            metrics_collector: std::sync::Arc::new(crate::metrics::MetricsCollector::default()),
            ssh_executor: std::sync::Arc::new(crate::ssh_executor::SshExecutor::new()),
            application: std::sync::Arc::new(crate::application::ApplicationServices::new(pool)),
        }
    }

    fn client_request(master: &str) -> super::CreateClientRequest {
        super::CreateClientRequest {
            installer_media_id: None,
            enabled: None,
            name: "PC001".to_string(),
            mac: "02:00:00:00:00:09".to_string(),
            ip: "192.0.2.9".to_string(),
            master: master.to_string(),
            snapshot: Some("snap".to_string()),
            keep_writeback: None,
            use_game_disk: None,
            game_disks: None,
            chap_enabled: None,
            block_store: None,
            block_device: None,
            target_iqn: None,
        }
    }

    #[tokio::test]
    async fn assignment_recognizes_only_the_clients_recorded_writeback_collision() {
        let config = crate::config::RuntimeConfig::default();
        let settings = crate::core::config::Settings::default();
        let mut request = client_request("diskless/images/unavailable");
        request.snapshot = None;
        let mut client = super::Client::new(request).unwrap();
        let dataset = "diskless/writeback/PC001-disk";
        let mut desired = super::build_storage_spec(
            &config,
            &settings,
            &client.id,
            &client.name,
            "diskless/images/new",
            None,
            false,
        )
        .await
        .unwrap();
        assert!(!super::assignment::is_recorded_writeback_destination(
            &client, &desired
        ));

        desired.source = super::StorageSource::Snapshot("diskless/images/new@ready".into());
        desired.dataset = dataset.into();
        assert!(!super::assignment::is_recorded_writeback_destination(
            &client, &desired
        ));

        client.writeback = Some(dataset.into());
        assert!(super::assignment::is_recorded_writeback_destination(
            &client, &desired
        ));

        client.name = "PC002".into();
        assert!(!super::assignment::is_recorded_writeback_destination(
            &client, &desired
        ));

        client.name = "PC001".into();
        client.master = dataset.into();
        assert!(!super::assignment::is_recorded_writeback_destination(
            &client, &desired
        ));
    }

    async fn ready_revision(pool: &sqlx::SqlitePool, packages: &[&str]) -> String {
        let owned: Vec<String> = packages.iter().map(|value| value.to_string()).collect();
        let revision = crate::application::windows_servicing::ensure_managed_revision_with_scope(
            pool,
            "img-win",
            "snap",
            &owned,
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        crate::persistence::repositories::image::ImageRepository::new(pool.clone())
            .transition_driver_revision(
                &revision.id,
                crate::core::image::DriverRevisionStatus::AwaitingTest,
                Some("img-rev"),
            )
            .await
            .unwrap();
        crate::persistence::repositories::image::ImageRepository::new(pool.clone())
            .transition_driver_revision(
                &revision.id,
                crate::core::image::DriverRevisionStatus::Ready,
                None,
            )
            .await
            .unwrap();
        sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, parent_id, created_at, updated_at) VALUES ('img-rev-snapshot', 'serviced-test', 'snapshot', 'windows', 50, '', 'raw', 'ready', 'img-rev', ?, ?)")
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(pool)
            .await
            .unwrap();
        revision.id
    }

    #[tokio::test]
    async fn generic_toggle_cannot_enable_super_for_a_revision_image() {
        let state = test_state().await;
        ready_revision(&state.db_pool, &["pkg-1"]).await;
        let mut request = client_request("tank/image/windows-rev");
        request.snapshot = Some("tank/image/windows-rev@serviced-test".into());
        let existing = super::ClientManager::new(state.db_pool.clone())
            .create(request)
            .await
            .unwrap();
        let request =
            serde_json::from_value(serde_json::json!({"action": "super", "make_super": true}))
                .unwrap();
        let (status, error) = super::update_client(
            axum::extract::State(state),
            axum::extract::Path(existing.id),
            axum::Extension(admin_claims()),
            axum::Json(request),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(error.0["message"]
            .as_str()
            .unwrap()
            .contains("managed Super session"));
    }

    #[tokio::test]
    async fn generic_client_update_cannot_enable_legacy_shared_master_super_mode() {
        let state = test_state().await;
        let mut request = client_request("tank/image/linux");
        request.snapshot = Some("tank/image/linux@ready".into());
        let existing = super::ClientManager::new(state.db_pool.clone())
            .create(request)
            .await
            .unwrap();
        let request =
            serde_json::from_value(serde_json::json!({"action": "super", "make_super": true}))
                .unwrap();

        let (status, error) = super::update_client(
            axum::extract::State(state.clone()),
            axum::extract::Path(existing.id.clone()),
            axum::Extension(admin_claims()),
            axum::Json(request),
        )
        .await
        .expect_err("generic update must refuse the unsafe legacy Super toggle");

        assert_eq!(status, StatusCode::CONFLICT);
        assert!(error.0["message"]
            .as_str()
            .unwrap()
            .contains("managed Super session"));
        let unchanged = super::ClientManager::new(state.db_pool.clone())
            .get(&existing.id)
            .await
            .unwrap();
        assert!(!unchanged.is_super_mode());
    }

    #[tokio::test]
    async fn disabling_super_is_refused_for_a_client_booting_a_snapshot_clone() {
        let state = test_state().await;
        let mut request = client_request("tank/image/windows");
        request.snapshot = Some("tank/image/windows@clean".into());
        let existing = super::ClientManager::new(state.db_pool.clone())
            .create(request)
            .await
            .unwrap();
        assert!(!existing.is_super_client());

        let request =
            serde_json::from_value(serde_json::json!({"action": "super", "make_super": false}))
                .unwrap();
        let (status, error) = super::update_client(
            axum::extract::State(state),
            axum::extract::Path(existing.id),
            axum::Extension(admin_claims()),
            axum::Json(request),
        )
        .await
        .err()
        .unwrap();

        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            error.0["message"]
                .as_str()
                .unwrap()
                .contains("snapshot clone"),
            "{}",
            error.0
        );
    }

    /// Serve boot files from a temporary root holding the WinPE inventory set.
    async fn publish_inventory_winpe(state: &super::AppState) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let winpe = root.path().join("boot/winpe");
        std::fs::create_dir_all(&winpe).unwrap();
        for asset in ["wimboot", "BCD", "boot.sdi", "boot-inventory.wim"] {
            std::fs::write(winpe.join(asset), "fixture").unwrap();
        }
        state.settings.write().await.http.root_dir = root.path().display().to_string();
        root
    }

    #[tokio::test]
    async fn inventory_boot_is_refused_until_its_winpe_image_is_published() {
        let state = test_state().await;
        let root = publish_inventory_winpe(&state).await;
        let client = super::ClientManager::new(state.db_pool.clone())
            .create(client_request("tank/image/windows"))
            .await
            .unwrap();
        std::fs::remove_file(root.path().join("boot/winpe/boot-inventory.wim")).unwrap();
        let (status, error) = super::request_inventory_boot(
            axum::extract::State(state.clone()),
            axum::extract::Path(client.id.to_string()),
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(error.0["message"]
            .as_str()
            .unwrap()
            .contains("boot-inventory.wim"));
        let requested: i64 =
            sqlx::query_scalar("SELECT inventory_boot_requested FROM clients WHERE id = ?")
                .bind(client.id.as_str())
                .fetch_one(&state.db_pool)
                .await
                .unwrap();
        assert_eq!(requested, 0);
    }

    #[tokio::test]
    async fn provisioned_client_can_request_a_one_shot_inventory_boot() {
        let state = test_state().await;
        let _root = publish_inventory_winpe(&state).await;
        let mut request = client_request("tank/image/windows");
        request.snapshot = Some("tank/image/windows@clean".into());
        let client = super::ClientManager::new(state.db_pool.clone())
            .create(request)
            .await
            .unwrap();
        // A provisioned client owns storage. It must still be able to report a
        // new Boot NIC, because a shared Windows revision only covers the NICs
        // inventoried before it was prepared.
        sqlx::query("UPDATE clients SET target_iqn = 'iqn.test:pc001' WHERE id = ?")
            .bind(client.id.as_str())
            .execute(&state.db_pool)
            .await
            .unwrap();

        let response = super::request_inventory_boot(
            axum::extract::State(state.clone()),
            axum::extract::Path(client.id.to_string()),
        )
        .await
        .unwrap();
        assert!(response.0["message"]
            .as_str()
            .unwrap()
            .contains("Inventory boot requested"));
        let requested: i64 =
            sqlx::query_scalar("SELECT inventory_boot_requested FROM clients WHERE id = ?")
                .bind(client.id.as_str())
                .fetch_one(&state.db_pool)
                .await
                .unwrap();
        assert_eq!(requested, 1);
    }

    #[tokio::test]
    async fn inventory_boot_accepts_a_client_name_or_mac() {
        let state = test_state().await;
        let _root = publish_inventory_winpe(&state).await;
        let client = super::ClientManager::new(state.db_pool.clone())
            .create(client_request("tank/image/windows"))
            .await
            .unwrap();
        for alias in [client.name.clone(), client.mac.clone()] {
            sqlx::query("UPDATE clients SET inventory_boot_requested = 0 WHERE id = ?")
                .bind(client.id.as_str())
                .execute(&state.db_pool)
                .await
                .unwrap();
            let response = super::request_inventory_boot(
                axum::extract::State(state.clone()),
                axum::extract::Path(alias.clone()),
            )
            .await
            .unwrap_or_else(|(status, body)| panic!("{alias}: {status} {}", body.0));
            assert!(response.0["message"]
                .as_str()
                .unwrap()
                .contains(&client.name));
            let requested: i64 =
                sqlx::query_scalar("SELECT inventory_boot_requested FROM clients WHERE id = ?")
                    .bind(client.id.as_str())
                    .fetch_one(&state.db_pool)
                    .await
                    .unwrap();
            assert_eq!(requested, 1, "{alias}");
        }
    }

    #[tokio::test]
    async fn inventory_boot_refuses_a_direct_master_assignment_without_a_super_flag() {
        let state = test_state().await;
        let mut request = client_request("tank/image/windows");
        request.snapshot = None;
        let client = super::ClientManager::new(state.db_pool.clone())
            .create(request)
            .await
            .unwrap();
        let (status, error) = super::request_inventory_boot(
            axum::extract::State(state.clone()),
            axum::extract::Path(client.id.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error.0["code"], "state_conflict");
        assert!(error.0["message"]
            .as_str()
            .unwrap()
            .contains("Super session"));
        let requested: i64 =
            sqlx::query_scalar("SELECT inventory_boot_requested FROM clients WHERE id = ?")
                .bind(&client.id)
                .fetch_one(&state.db_pool)
                .await
                .unwrap();
        assert_eq!(requested, 0);
    }

    #[tokio::test]
    async fn inventory_boot_is_refused_while_an_installation_session_is_open() {
        let state = test_state().await;
        let client = super::ClientManager::new(state.db_pool.clone())
            .create(client_request("tank/image/windows"))
            .await
            .unwrap();
        sqlx::query("INSERT INTO installer_media (id, display_name, media_type, managed_path, byte_size, checksum, validation_state, is_default, created_at, updated_at) VALUES ('media', 'media', 'windows_iso', '/managed/media.iso', 2048, 'sha', 'valid', 0, '', '')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let session = crate::persistence::repositories::installation::InstallationSession {
            id: "session".into(),
            client_id: client.id.to_string(),
            media_id: Some("media".into()),
            kind: "factory".into(),
            recipe: "windows".into(),
            firmware: "uefi".into(),
            source_ip: "192.0.2.9".into(),
            state: "preparing".into(),
            assignment_state: "not_requested".into(),
            cleanup_state: "pending".into(),
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
            ..Default::default()
        };
        crate::persistence::repositories::installation::InstallationRepository::new(
            state.db_pool.clone(),
        )
        .insert(&session)
        .await
        .unwrap();

        let (status, error) = super::request_inventory_boot(
            axum::extract::State(state),
            axum::extract::Path(client.id.to_string()),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error.0["code"], "state_conflict");
        assert!(error.0["message"]
            .as_str()
            .unwrap()
            .contains("open installation session"));
    }

    #[tokio::test]
    async fn inventory_boot_is_refused_while_a_super_session_is_open() {
        let state = test_state().await;
        let mut request = client_request("tank/image/windows");
        request.snapshot = Some("tank/image/windows@clean".into());
        let client = super::ClientManager::new(state.db_pool.clone())
            .create(request)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO super_sessions (id, client_id, prior_image_id, working_clone, verification_only, state, created_at, updated_at) VALUES ('super', ?, 'img-win', 'tank/clone', 0, 'active', '', '')",
        )
        .bind(client.id.as_str())
        .execute(&state.db_pool)
        .await
        .unwrap();

        let (status, error) = super::request_inventory_boot(
            axum::extract::State(state),
            axum::extract::Path(client.id.to_string()),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error.0["code"], "state_conflict");
        assert!(error.0["message"]
            .as_str()
            .unwrap()
            .contains("Super session"));
    }

    #[tokio::test]
    async fn a_direct_image_assignment_is_the_super_client() {
        let state = test_state().await;
        let mut request = client_request("tank/image/windows");
        request.snapshot = None;
        let existing = super::ClientManager::new(state.db_pool.clone())
            .create(request)
            .await
            .unwrap();
        assert!(existing.is_super_client());
        assert!(existing.is_direct_image_assignment());
        assert!(!existing.is_super_mode());
    }
}
