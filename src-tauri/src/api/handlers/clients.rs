use crate::persistence::repositories::client;
use crate::persistence::repositories::image;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use chrono::Utc;
use log::{error, info};
use serde::Serialize;
use std::process::Command;

use crate::{
    application::image_service::{ImageService, SuperMasterAssignmentReserved},
    core::client::{Client, ClientManager, CreateClientRequest, UpdateClientRequest},
    domain::storage::{ClientStorage, ClientStorageSpec, StorageSource, StorageVolume},
    persistence::repositories::image::ImageRepository,
    state::AppState,
    validation::{validate_ip_address, validate_mac_address},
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

#[derive(Debug)]
pub struct ErrorResponse {
    pub status: u16,
    pub error: String,
}

impl Serialize for ErrorResponse {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        crate::api::error::serialize_api_error(
            self.status,
            &self.error,
            serde_json::json!({}),
            serializer,
        )
    }
}

impl IntoResponse for ErrorResponse {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(self),
        )
            .into_response()
    }
}

/// Result shape shared by the client update handler and its action helpers.
type UpdateClientResult = Result<Json<Client>, (StatusCode, Json<ErrorResponse>)>;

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

async fn installer_media_for_assignment(
    state: &AppState,
    media_id: Option<&str>,
    verify_checksum: bool,
) -> anyhow::Result<Option<crate::persistence::InstallerMedia>> {
    let Some(media_id) = media_id else {
        return Ok(None);
    };
    let media = if verify_checksum {
        state
            .installer_media_service()
            .await
            .verify_integrity(media_id)
            .await?
    } else {
        state
            .application
            .installer_media
            .get(media_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("installer media '{media_id}' is not cataloged"))?
    };
    anyhow::ensure!(
        media.validation_state == crate::persistence::StructuralValidationState::Valid,
        "installer media has not passed structural validation"
    );
    Ok(Some(media))
}

async fn ensure_installation_master_is_exclusive(
    state: &AppState,
    master: &str,
    client_id: Option<&str>,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    let assigned_client: Option<String> = if let Some(client_id) = client_id {
        client::first_other_client_for_master(&state.db_pool, master, client_id).await
    } else {
        client::first_client_for_master(&state.db_pool, master).await
    }
    .map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                status: 500,
                error: format!("Failed to check installation image assignments: {error}"),
            }),
        )
    })?;

    if let Some(name) = assigned_client {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                status: 409,
                error: format!(
                    "Installation image '{master}' is already assigned to client '{name}'"
                ),
            }),
        ));
    }
    Ok(())
}

async fn ensure_public_image_assignment(
    state: &AppState,
    master: &str,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    let status: Option<String> = image::stored_image_status(&state.db_pool, master)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: "Could not validate image assignment".into(),
                }),
            )
        })?;
    if status.is_some_and(|value| value != "ready") {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                status: 400,
                error: "Only published ready images can be assigned".into(),
            }),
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
fn resolve_effective_game_selection(
    state: &AppState,
    use_game_disk: bool,
    stored_or_requested: &[String],
) -> anyhow::Result<Vec<String>> {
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
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    client::replace_game_selection(pool, client_id, selection)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: error.to_string(),
                }),
            )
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
) -> Result<Json<crate::domain::Client>, (StatusCode, Json<ErrorResponse>)> {
    // Serialize uniqueness checks and same-name storage provisioning without pausing existing clients.
    let _client_guard = state
        .client_mutations
        .lock_resource("client-creation")
        .await;
    if validate_ip_address(&request.ip).is_err() || validate_mac_address(&request.mac).is_err() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                status: StatusCode::BAD_REQUEST.as_u16(),
                error: "Invalid client IP address or MAC address".to_string(),
            }),
        ));
    }
    if request.installer_media_id.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                status: 400,
                error: "Installer media is selected when creating an isolated image session".into(),
            }),
        ));
    }

    info!("Creating client: {:?}", request);

    let settings = state.settings.read().await.clone();

    ensure_public_image_assignment(&state, &request.master).await?;

    let installer_media: Option<crate::persistence::InstallerMedia> = None;
    let _installation_master_guard = if installer_media.is_some() {
        let resource = format!("installation-master:{}", request.master);
        Some(state.client_mutations.lock_resource(&resource).await)
    } else {
        None
    };
    if installer_media.is_some()
        && (request
            .snapshot
            .as_deref()
            .is_some_and(|snapshot| !snapshot.trim().is_empty())
            || request.use_game_disk.unwrap_or(false)
            || request.keep_writeback.unwrap_or(false))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                status: 400,
                error: "OS installation requires the master directly with writeback and game disks disabled".into(),
            }),
        ));
    }
    if installer_media.is_some() {
        ensure_installation_master_is_exclusive(&state, &request.master, None).await?;
    }

    if request.chap_enabled == Some(true) && !settings.client_features.enable_chap_authentication {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                status: StatusCode::FORBIDDEN.as_u16(),
                error: "CHAP authentication is disabled in System Settings".to_string(),
            }),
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

        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                status: StatusCode::BAD_REQUEST.as_u16(),
                error: format!("Invalid storage configuration: {error}"),
            }),
        )
    })?;
    storage_spec.installer_iso = installer_media.map(|media| media.managed_path);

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

        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                error: format!("Failed to resolve game selection: {error:#}"),
            }),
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

                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ErrorResponse {
                            status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                            error: format!("Failed to generate client CHAP credentials: {error:#}"),
                        }),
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
            error!("Failed to create client '{}': {:#}", request.name, error);

            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error: format!("Failed to create client: {error:#}"),
                }),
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
    Path(id): Path<String>,
    Extension(claims): Extension<crate::types::Claims>,
    Json(mut request): Json<UpdateClientRequest>,
) -> Result<Json<Client>, (StatusCode, Json<ErrorResponse>)> {
    request.writeback = None;
    info!("Updating client");
    let _client_guard = state.client_mutations.lock_client(&id).await;

    // ------------------------------------------------------------------------
    // Validate request.
    // ------------------------------------------------------------------------

    if let Some(ip) = &request.ip {
        if validate_ip_address(ip).is_err() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    status: StatusCode::BAD_REQUEST.as_u16(),
                    error: "Invalid IPv4 address".to_string(),
                }),
            ));
        }
    }

    if let Some(mac) = &request.mac {
        if validate_mac_address(mac).is_err() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    status: StatusCode::BAD_REQUEST.as_u16(),
                    error: "Invalid MAC address".to_string(),
                }),
            ));
        }
    }

    let manager = ClientManager::new(state.db_pool.clone());

    let existing_client = manager.get(&id).await.map_err(|error| {
        tracing::error!(client_id = %id, %error, "failed to load client for update");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                error: "Failed to load client".to_string(),
            }),
        )
    })?;

    // Drafts and verification candidates are session-owned; only a verified
    // publication may make an image assignable. UI hiding is supplemental.
    if let Some(master) = request.master.as_deref() {
        if !master.trim().is_empty() && master != "pending" {
            let image = ImageRepository::new(state.db_pool.clone())
                .get(master)
                .await
                .map_err(|error| {
                    tracing::error!(client_id = %id, %error, "failed to validate image assignment");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ErrorResponse {
                            status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                            error: "Failed to validate the assigned image".into(),
                        }),
                    )
                })?;
            if image.is_some_and(|image| matches!(image.status.as_str(), "draft" | "verifying")) {
                return Err((
                    StatusCode::CONFLICT,
                    Json(ErrorResponse {
                        status: StatusCode::CONFLICT.as_u16(),
                        error: "Image is still in the image factory and cannot be assigned until verified publication".into(),
                    }),
                ));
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
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                status: 500,
                error: "Failed to check client storage reservation".into(),
            }),
        )
    })?;
    if reserved && !matches!(request.action.as_deref(), Some("shutdown")) {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                status: 409,
                error: "Client storage is reserved by an installer session or hardware profile; close recovery or remove the profile before changing it".into(),
            }),
        ));
    }

    if request.chap_enabled == Some(true)
        && !state
            .settings
            .read()
            .await
            .client_features
            .enable_chap_authentication
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                status: StatusCode::FORBIDDEN.as_u16(),
                error: "CHAP authentication is disabled in System Settings".to_string(),
            }),
        ));
    }

    if request.action.as_deref().map_or(true, |action| {
        !matches!(action, "wake" | "reboot" | "shutdown")
    }) {
        let recovering: i64 = client::pending_reset_count(&state.db_pool, &id)
            .await
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        status: 500,
                        error: error.to_string(),
                    }),
                )
            })?;
        if recovering != 0 {
            return Err((
                StatusCode::CONFLICT,
                Json(ErrorResponse {
                    status: 409,
                    error: "Client storage recovery is pending; retry after recovery completes"
                        .into(),
                }),
            ));
        }
    }

    if request.installer_media_id.is_some() {
        return Err((StatusCode::BAD_REQUEST, Json(ErrorResponse { status: 400, error: "Installer media cannot be attached to a client target; use an isolated image session".into() })));
    }
    let full_form_update = request.master.is_some();
    let effective_master = request.master.as_deref().unwrap_or(&existing_client.master);
    if full_form_update {
        ensure_public_image_assignment(&state, effective_master).await?;
    }
    let effective_media_id: Option<&str> = None;
    let media_changed = effective_media_id != existing_client.installer_media_id.as_deref();
    let installer_media = installer_media_for_assignment(&state, effective_media_id, media_changed)
        .await
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    status: 400,
                    error: format!("Invalid installation media: {error:#}"),
                }),
            )
        })?;
    let _installation_master_guard = if installer_media.is_some() {
        let resource = format!("installation-master:{effective_master}");
        Some(state.client_mutations.lock_resource(&resource).await)
    } else {
        None
    };
    let effective_snapshot = if full_form_update {
        request.snapshot.as_deref()
    } else {
        existing_client.snapshot.as_deref()
    };
    if installer_media.is_some()
        && (effective_snapshot.is_some_and(|snapshot| !snapshot.trim().is_empty())
            || request
                .use_game_disk
                .unwrap_or(existing_client.use_game_disk.unwrap_or(false))
            || request
                .keep_writeback
                .unwrap_or(existing_client.keep_writeback.unwrap_or(false)))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                status: 400,
                error: "OS installation requires the master directly with writeback and game disks disabled".into(),
            }),
        ));
    }
    if installer_media.is_some() {
        ensure_installation_master_is_exclusive(&state, effective_master, Some(&id)).await?;
    }

    // ========================================================================
    // Action-based requests
    // ========================================================================

    if let Some(action) = &request.action {
        match action.as_str() {
            "wake" => return wake_client(&existing_client).await,
            "reboot" => return reboot_client(&state, &existing_client).await,
            "shutdown" => return shutdown_client(&state, &existing_client).await,
            "remote" => {
                info!("Remote control for client: {}", existing_client.name);
                return Ok(Json(existing_client));
            }
            "super" => {
                return toggle_super_mode(&state, &claims, &existing_client, &request).await;
            }
            "reset" => return reset_client_writeback(&state, &existing_client).await,
            "reset_clean" => return reset_client_clean(&state, &existing_client).await,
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
        runtime.block_on(update_client_assignment(
            state,
            manager,
            id,
            existing_client,
            request,
            installer_media,
        ))
    })
    .await
    .map_err(|error| {
        tracing::error!(%error, "Client assignment worker failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                status: 500,
                error: "Client assignment worker failed".into(),
            }),
        )
    })?
}

async fn wake_client(client: &Client) -> UpdateClientResult {
    let mac = &client.mac;

    info!(
        "Attempting to send WOL packet to client {} ({})",
        client.name, mac
    );

    let mut wake_cmd = Command::new(crate::platform::wol_binary());
    wake_cmd.arg(mac);
    let result = crate::api::util::run_command(&mut wake_cmd).await;

    match result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);

            let stderr = String::from_utf8_lossy(&output.stderr);

            if output.status.success() {
                info!(
                    "Successfully sent WOL packet using wakeonlan to client {} ({}). Output: {}",
                    client.name, mac, stdout
                );

                return Ok(Json(client.clone()));
            }

            error!(
                "wakeonlan failed for client {} ({}). Status: {:?}, Stderr: {}",
                client.name, mac, output.status, stderr
            );
        }

        Err(e) => {
            error!("wakeonlan command not found or failed: {}", e);
        }
    }

    // Fallback to etherwake.
    let mut ether_cmd = Command::new("etherwake");
    ether_cmd.args(["-b", mac]);
    let ether_result = crate::api::util::run_command(&mut ether_cmd).await;

    match ether_result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);

            let stderr = String::from_utf8_lossy(&output.stderr);

            if output.status.success() {
                info!(
                    "Successfully sent WOL packet using etherwake to client {} ({}). Output: {}",
                    client.name, mac, stdout
                );

                return Ok(Json(client.clone()));
            }

            let error_msg = format!(
                "etherwake failed for client {} ({}): {}",
                client.name, mac, stderr
            );

            error!("{}", error_msg);

            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error: error_msg,
                }),
            ))
        }

        Err(e) => {
            let error_msg = format!(
                "Failed to execute etherwake for client {} ({}): {}",
                client.name, mac, e
            );

            error!("{}", error_msg);

            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error: error_msg,
                }),
            ))
        }
    }
}

async fn reboot_client(state: &AppState, client: &Client) -> UpdateClientResult {
    let ip = &client.ip;

    if ip.is_empty() {
        let error_msg = format!("IP address not found for '{}'", client.name);

        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                error: error_msg,
            }),
        ));
    }

    let master_os = super::control::resolve_master_os(&state.db_pool, &client.master)
        .await
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse { status: 400, error }),
            )
        })?;
    let mut cmd = super::control::build_power_command(
        "reboot",
        ip,
        &master_os,
        master_os == "windows",
        "diskless",
    );
    let output = crate::api::util::run_command(&mut cmd)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: error.to_string(),
                }),
            )
        })?;
    if !output.status.success() {
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse {
                status: 502,
                error: format!(
                    "Failed to reboot client: {}",
                    String::from_utf8_lossy(&output.stderr)
                ),
            }),
        ));
    }

    info!("Reboot command sent to {} ({})", client.name, ip);

    Ok(Json(client.clone()))
}

async fn shutdown_client(state: &AppState, client: &Client) -> UpdateClientResult {
    let ip = &client.ip;

    if ip.is_empty() {
        let error_msg = format!("IP address not found for '{}'", client.name);

        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                error: error_msg,
            }),
        ));
    }

    let master_os = super::control::resolve_master_os(&state.db_pool, &client.master)
        .await
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse { status: 400, error }),
            )
        })?;
    let mut cmd = super::control::build_power_command(
        "shutdown",
        ip,
        &master_os,
        master_os == "windows",
        "diskless",
    );
    let output = crate::api::util::run_command(&mut cmd)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: error.to_string(),
                }),
            )
        })?;
    if !output.status.success() {
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(ErrorResponse {
                status: 502,
                error: format!(
                    "Failed to shutdown client: {}",
                    String::from_utf8_lossy(&output.stderr)
                ),
            }),
        ));
    }

    info!("Shutdown command sent to {} ({})", client.name, ip);

    Ok(Json(client.clone()))
}

async fn toggle_super_mode(
    state: &AppState,
    claims: &crate::types::Claims,
    client: &Client,
    request: &UpdateClientRequest,
) -> UpdateClientResult {
    let Some(make_super) = request.make_super else {
        return Ok(Json(client.clone()));
    };

    if !claims.is_admin() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                status: 403,
                error: "Only administrators can change Super mode".into(),
            }),
        ));
    }
    if make_super {
        return Err((
                            StatusCode::CONFLICT,
                            Json(ErrorResponse {
                                    status: StatusCode::CONFLICT.as_u16(),
                                    error: "Use the managed Super session API; the legacy toggle can export a shared image as writable storage".into(),
                            }),
                    ));
    }
    if client.is_super_mode() {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                status: 409,
                error:
                    "Use the administrator-only legacy Super exit operation and select a snapshot"
                        .into(),
            }),
        ));
    }
    let settings = state.settings.read().await;

    let master = client.master.trim().to_string();

    if master.is_empty() || master == "pending" {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                status: StatusCode::BAD_REQUEST.as_u16(),
                error: format!(
                    "Cannot toggle Super mode for '{}': no master image configured",
                    client.name
                ),
            }),
        ));
    }

    // The assignment decides what "currently super" means. A
    // client that boots a snapshot clone has no direct image
    // writes to return, and rebuilding its storage anyway would
    // discard the clone it is meant to keep.
    if !client.is_super_client() {
        return Err((
                            StatusCode::CONFLICT,
                            Json(ErrorResponse {
                                    status: StatusCode::CONFLICT.as_u16(),
                                    error: format!(
                                            "Cannot disable Super mode for '{}': it boots a snapshot clone, not an image directly. Nothing was changed.",
                                            client.name
                                    ),
                            }),
                    ));
    }

    if crate::utils::network::is_online(&client.ip).await {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                status: StatusCode::CONFLICT.as_u16(),
                error: format!(
                    "Cannot toggle Super mode for '{}': client must be offline",
                    client.name
                ),
            }),
        ));
    }

    let mut client = client.clone();

    {
        // -------------------------------------------------------
        // Disable Super mode: revert the client to a snapshot
        // clone of the master.
        // -------------------------------------------------------
        info!(
            "Disabling Super mode for client '{}' using master '{}'",
            client.name, master
        );

        let image = image_service(state).get(&master).await.map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error: format!("Failed to look up master image '{}': {}", master, e),
                }),
            )
        })?;

        let snapshots = image_service(state)
            .snapshots(&image.id)
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                        error: format!("Failed to list snapshots for master '{}': {}", master, e),
                    }),
                )
            })?;

        let snapshot_image =
            select_super_snapshot(&snapshots, &master, request.snapshot.as_deref()).map_err(
                |error| {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(ErrorResponse { status: 400, error }),
                    )
                },
            )?;

        let Some(snapshot_image) = snapshot_image else {
            return Err((
                                    StatusCode::BAD_REQUEST,
                                    Json(ErrorResponse {
                                            status: StatusCode::BAD_REQUEST.as_u16(),
                                            error: format!(
                                                    "Cannot disable Super mode for '{}': no snapshots found for master '{}'. Client remains in Super mode.",
                                                    client.name, master
                                            ),
                                    }),
                            ));
        };

        let snapshot_source = format!("{}@{}", master, snapshot_image.name);

        let current_storage = storage_from_client(&state.config, &settings, &client)
            .await
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                        error,
                    }),
                )
            })?;

        if let Err(error) = state
            .application
            .storage
            .destroy_client_storage(&current_storage)
        {
            tracing::warn!(
                "Failed to remove existing storage before disabling Super mode for '{}': {}",
                client.name,
                error
            );
        }

        let mut spec = build_storage_spec(
            &state.config,
            &settings,
            &client.id,
            &client.name,
            &master,
            Some(&snapshot_source),
            client.use_game_disk.unwrap_or(false),
        )
        .await
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    status: StatusCode::BAD_REQUEST.as_u16(),
                    error,
                }),
            )
        })?;

        preserve_persisted_target_iqn(&mut spec, &client);

        // A super-mode rebuild must not silently drop target
        // authentication.
        spec.chap = crate::core::reconciliation::ensure_chap_credentials(
            &state.db_pool,
            &client.id,
            &client.name,
            client.chap_enabled.unwrap_or(false),
        )
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error: format!("Failed to resolve CHAP credentials: {}", error),
                }),
            )
        })?;

        let storage = state
            .application
            .storage
            .create_client_storage(&spec)
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                        error: format!("Failed to rebuild client storage from snapshot: {}", error),
                    }),
                )
            })?;

        client.mode = None;
        client.master = master;
        client.snapshot = Some(snapshot_source.clone());
        client.block_device = Some(format!("/dev/zvol/{}", storage.dataset()));
        client.block_store = Some(storage.backstore().to_string());
        client.target_iqn = Some(storage.target_iqn().to_string());

        info!(
            "Super mode disabled for client '{}': storage rebuilt from snapshot '{}'",
            client.name, snapshot_source
        );
    }

    client.updated_at = Utc::now();

    client.last_modified = Some(client.updated_at.format("%Y-%m-%d %H:%M:%S").to_string());

    client::persist_client_runtime_state(&client, &state.db_pool)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error: format!("Failed to persist Super mode state: {}", e),
                }),
            )
        })?;

    info!(
        "Super mode state saved for client '{}': mode={:?}, device={}",
        client.name,
        client.mode,
        client.block_device.as_deref().unwrap_or_default()
    );

    drop(settings);

    if let Err(e) = state.refresh_client_ips().await {
        tracing::warn!("Failed to refresh client IPs cache: {}", e);
    }

    let settings = state.settings.read().await;

    refresh_dhcp(state, &settings, "toggling super mode").await;

    Ok(Json(client))
}

async fn reset_client_writeback(state: &AppState, client: &Client) -> UpdateClientResult {
    info!("Reset writeback for client: {}", client.name);

    let snapshot = match client.snapshot.as_deref() {
        Some(value) if !value.trim().is_empty() => value,

        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse {
                    status: StatusCode::BAD_REQUEST.as_u16(),
                    error: "Cannot reset writeback: client has no snapshot configured".to_string(),
                }),
            ));
        }
    };

    let settings = state.settings.read().await;

    let mut spec = build_storage_spec(
        &state.config,
        &settings,
        &client.id,
        &client.name,
        &client.master,
        Some(snapshot),
        client.use_game_disk.unwrap_or(false),
    )
    .await
    .map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                status: StatusCode::BAD_REQUEST.as_u16(),
                error,
            }),
        )
    })?;

    preserve_persisted_target_iqn(&mut spec, client);

    let current = storage_from_client(&state.config, &settings, client)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error,
                }),
            )
        })?;

    state
        .application
        .storage
        .reset_client_storage(&current, &spec)
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error: format!("Failed to reset client storage: {error:#}"),
                }),
            )
        })?;

    info!("Successfully reset writeback for client '{}'", client.name);

    Ok(Json(client.clone()))
}

async fn reset_client_clean(state: &AppState, client: &Client) -> UpdateClientResult {
    info!("Reset to clean state for client: {}", client.name);

    let settings = state.settings.read().await;

    let source = client
        .snapshot
        .as_deref()
        .filter(|value| !value.trim().is_empty());

    let mut spec = build_storage_spec(
        &state.config,
        &settings,
        &client.id,
        &client.name,
        &client.master,
        source,
        client.use_game_disk.unwrap_or(false),
    )
    .await
    .map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                status: StatusCode::BAD_REQUEST.as_u16(),
                error,
            }),
        )
    })?;

    preserve_persisted_target_iqn(&mut spec, client);

    let current = storage_from_client(&state.config, &settings, client)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error,
                }),
            )
        })?;

    state
        .application
        .storage
        .reset_client_storage(&current, &spec)
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error: format!("Failed to reset client storage: {error:#}"),
                }),
            )
        })?;

    info!("Successfully reset client '{}' to clean state", client.name);

    Ok(Json(client.clone()))
}

fn client_master_reservation_conflict() -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::CONFLICT,
        Json(ErrorResponse {
            status: 409,
            error: SuperMasterAssignmentReserved.to_string(),
        }),
    )
}

fn is_recorded_writeback_destination(client: &Client, desired: &ClientStorageSpec) -> bool {
    desired.owns_dataset()
        && client.writeback.as_deref() == Some(desired.dataset.as_str())
        && client.master != desired.dataset
        && desired.dataset.rsplit('/').next()
            == Some(format!("{}-disk", client.name.trim().to_uppercase()).as_str())
}

async fn recover_recorded_writeback(
    state: &AppState,
    client: &Client,
    desired: &ClientStorageSpec,
    current: &mut ClientStorage,
) -> anyhow::Result<()> {
    let storage = &state.application.storage;
    let dataset = &desired.dataset;
    crate::validation::validate_managed_dataset(
        dataset,
        &crate::config::get_zpool_name(&state.config),
    )?;
    if !storage.volume_exists(dataset)? {
        return Ok(());
    }

    let origin = storage
        .clone_origin(dataset)?
        .filter(|origin| {
            origin
                .split_once('@')
                .is_some_and(|(master, _)| master == client.master)
        })
        .ok_or_else(|| {
            anyhow::anyhow!("writeback clone origin does not match the recorded master")
        })?;

    let mut owned = desired.clone();
    owned.target_iqn = current.target_iqn().to_owned();
    owned.backstore = current.backstore().to_owned();
    crate::application::client_lifecycle::validate_unshared_storage(state, &client.id, &owned)
        .await?;
    anyhow::ensure!(
        storage.volume_exists(desired.source.value())?,
        "replacement snapshot does not exist"
    );
    storage.validate_unmounted(dataset)?;
    let device = owned.block_device();
    anyhow::ensure!(
        !crate::infrastructure::nvmeof::block_device_is_exported(&device)?,
        "writeback is exported over NVMe-oF"
    );
    current.source = StorageSource::Snapshot(origin);
    current.volume.dataset.clone_from(dataset);
    current.volume.block_device = device;
    Ok(())
}

async fn update_client_assignment(
    state: AppState,
    manager: ClientManager,
    id: String,
    existing_client: Client,
    mut request: UpdateClientRequest,
    installer_media: Option<crate::persistence::InstallerMedia>,
) -> UpdateClientResult {
    let settings = state.settings.read().await;

    // A persistence-only PATCH must retain the selected snapshot. A full form
    // explicitly supplies master, allowing a null snapshot to select it directly.
    if request.master.is_none() && request.snapshot.is_none() {
        request.snapshot = existing_client.snapshot.clone();
    }
    if is_unprovisioned_enrollment(&existing_client)
        || request
            .master
            .as_ref()
            .is_some_and(|master| master != &existing_client.master)
    {
        request.master = Some(
            request
                .master
                .clone()
                .unwrap_or_else(|| existing_client.master.clone()),
        );
    }
    let stored_game_disks = crate::core::reconciliation::stored_game_selection(&state.db_pool, &id)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: error.to_string(),
                }),
            )
        })?;
    let existing_game_flag = existing_client.use_game_disk.unwrap_or(false);
    let boot_changed = storage_configuration_changed(&existing_client, &request);
    let game_changed = game_configuration_changed(existing_game_flag, &stored_game_disks, &request);
    let _master_guard = if boot_changed
        && !request
            .snapshot
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty())
    {
        let master = request.master.as_deref().unwrap_or(&existing_client.master);
        Some(
            state
                .application
                .images
                .lock_direct_assignment(master)
                .await
                .map_err(|error| {
                    if error.is::<SuperMasterAssignmentReserved>() {
                        client_master_reservation_conflict()
                    } else {
                        tracing::error!(%error, "Could not check direct master reservation");
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(ErrorResponse {
                                status: 500,
                                error: "Could not check master image availability".into(),
                            }),
                        )
                    }
                })?,
        )
    } else {
        None
    };

    // CHAP: resolve once for every path below. Generation is idempotent
    // (read-first), so resolving on every update is cheap and keeps all
    // provisioning paths converged without per-branch duplication.
    let existing_chap = existing_client.chap_enabled.unwrap_or(false);
    let chap_enabled = request.chap_enabled.unwrap_or(existing_chap);
    let chap_changed = request
        .chap_enabled
        .is_some_and(|value| value != existing_chap);
    let chap_name = request.name.as_deref().unwrap_or(&existing_client.name);
    let chap_creds = if chap_enabled {
        crate::core::reconciliation::ensure_chap_credentials(&state.db_pool, &id, chap_name, true)
            .await
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        status: 500,
                        error: format!("Failed to ensure CHAP credentials: {}", error),
                    }),
                )
            })?
    } else {
        None
    };

    // Live-apply an auth flip without a storage rebuild: existing sessions
    // persist (authentication happens at login), new logins follow the new
    // state. Skipped when no target exists yet (provisioning enforces).
    if chap_changed {
        if let Some(target_iqn) = existing_client
            .target_iqn
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            state
                .application
                .storage
                .set_target_chap(target_iqn, chap_creds.as_ref())
                .map_err(|error| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ErrorResponse {
                            status: 500,
                            error: format!("Failed to apply CHAP change: {}", error),
                        }),
                    )
                })?;
        }
    }

    if !boot_changed && !game_changed {
        request.block_store = existing_client.block_store.clone();
        request.block_device = existing_client.block_device.clone();
        request.target_iqn = existing_client.target_iqn.clone();
        // Persist an explicit selection even on persistence-only updates.
        if request.game_disks.is_some() {
            persist_game_selection(
                &state.db_pool,
                &id,
                request.game_disks.as_deref().unwrap_or(&[]),
            )
            .await?;
        }
        let client = manager.update(&id, request).await.map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: error.to_string(),
                }),
            )
        })?;
        client::clear_idle_reset_on_policy_change(
            &state.db_pool,
            &id,
            client.keep_writeback,
            existing_client.keep_writeback,
        )
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: error.to_string(),
                }),
            )
        })?;
        let _ = state.refresh_client_ips().await;
        refresh_dhcp(&state, &settings, "updating client").await;
        return Ok(Json(client));
    }

    if !boot_changed {
        // Game-only change: synchronize clones and LUNs without touching
        // the boot clone.
        let effective_flag = request.use_game_disk.unwrap_or(existing_game_flag);
        let effective_stored = request
            .game_disks
            .clone()
            .unwrap_or_else(|| stored_game_disks.clone());
        let resolved = resolve_effective_game_selection(&state, effective_flag, &effective_stored)
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        status: 500,
                        error: format!("Failed to resolve game selection: {}", error),
                    }),
                )
            })?;
        let target_iqn = existing_client.target_iqn.clone().unwrap_or_else(|| {
            format!(
                "{}:client.{}",
                settings.iscsi.target_prefix,
                existing_client.name.trim().to_lowercase()
            )
        });
        state
            .application
            .storage
            .sync_game_storage(
                &id,
                &existing_client.name,
                &target_iqn,
                &resolved,
                chap_creds.as_ref(),
            )
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        status: 500,
                        error: format!("Failed to synchronize game storage: {}", error),
                    }),
                )
            })?;
        persist_game_selection(&state.db_pool, &id, &effective_stored).await?;
        let client = manager.update(&id, request).await.map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: error.to_string(),
                }),
            )
        })?;
        let _ = state.refresh_client_ips().await;
        refresh_dhcp(&state, &settings, "updating client").await;
        return Ok(Json(client));
    }

    let new_name = request.name.as_deref().unwrap_or(&existing_client.name);

    let new_master = request.master.as_deref().unwrap_or(&existing_client.master);

    let new_snapshot = request.snapshot.as_deref();

    let mut storage_spec = build_storage_spec(
        &state.config,
        &settings,
        &existing_client.id,
        new_name,
        new_master,
        new_snapshot,
        request
            .use_game_disk
            .or(existing_client.use_game_disk)
            .unwrap_or(false),
    )
    .await
    .map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                status: StatusCode::BAD_REQUEST.as_u16(),
                error,
            }),
        )
    })?;
    storage_spec.installer_iso = installer_media
        .as_ref()
        .map(|media| media.managed_path.clone());

    // Resolve the game selection for the rebuild: explicit request wins,
    // otherwise the stored selection (empty + switch on = all discovered).
    let effective_game_flag = request
        .use_game_disk
        .or(existing_client.use_game_disk)
        .unwrap_or(false);
    let effective_game_stored = request
        .game_disks
        .clone()
        .unwrap_or_else(|| stored_game_disks.clone());
    storage_spec.game_disks =
        resolve_effective_game_selection(&state, effective_game_flag, &effective_game_stored)
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        status: 500,
                        error: format!("Failed to resolve game selection: {}", error),
                    }),
                )
            })?;

    // Enforcement travels into the rebuilt target; absence preserves the
    // legacy open portal.
    storage_spec.chap = chap_creds.clone();

    preserve_persisted_target_iqn(&mut storage_spec, &existing_client);

    if !is_unprovisioned_enrollment(&existing_client) {
        let mut current_storage = storage_from_client(&state.config, &settings, &existing_client)
            .await
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                        error,
                    }),
                )
            })?;

        if let Some(dataset) = existing_client.writeback.as_deref().filter(|value| {
            current_storage.owns_dataset()
                && !value.is_empty()
                && *value != current_storage.dataset()
        }) {
            crate::validation::validate_managed_dataset(
                dataset,
                &crate::config::get_zpool_name(&state.config),
            )
            .map_err(|error| {
                (
                    StatusCode::CONFLICT,
                    Json(ErrorResponse {
                        status: 409,
                        error: format!("Invalid persisted client writeback: {error}"),
                    }),
                )
            })?;
            if dataset == existing_client.master {
                return Err((
                    StatusCode::CONFLICT,
                    Json(ErrorResponse {
                        status: 409,
                        error: "Client writeback cannot be its master image".into(),
                    }),
                ));
            }
            current_storage.volume.block_device = format!("/dev/zvol/{dataset}").into();
            current_storage.volume.dataset = dataset.to_owned();
        }
        if let Some(backstore) = existing_client
            .block_store
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            current_storage.volume.backstore = backstore.to_owned();
        }

        // Legacy records can retain a writeback after losing their snapshot assignment.
        // Only inspect the recorded clone when it would block this reassignment.
        if !current_storage.owns_dataset()
            && is_recorded_writeback_destination(&existing_client, &storage_spec)
        {
            recover_recorded_writeback(
                &state,
                &existing_client,
                &storage_spec,
                &mut current_storage,
            )
            .await
            .map_err(|error| {
                (
                    StatusCode::CONFLICT,
                    Json(ErrorResponse {
                        status: 409,
                        error: format!("Cannot replace existing writeback: {error:#}"),
                    }),
                )
            })?;
        }

        // Refuse to rebuild storage under an active session; tearing down its LUN corrupts it.
        let sessions =
            crate::infrastructure::iscsi::target_has_active_sessions(current_storage.target_iqn())
                .map_err(|error| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ErrorResponse {
                            status: 500,
                            error: format!("Failed to check iSCSI sessions: {}", error),
                        }),
                    )
                })?;
        crate::core::reconciliation::ensure_storage_repair_safe(
            current_storage.target_iqn(),
            sessions,
        )
        .map_err(|error| {
            (
                StatusCode::CONFLICT,
                Json(ErrorResponse {
                    status: 409,
                    error: error.to_string(),
                }),
            )
        })?;

        state
            .application
            .storage
            .destroy_client_storage(&current_storage)
            .map_err(|error| {
                tracing::error!(
                    "Failed to remove existing storage for client '{}': {:#}",
                    existing_client.name,
                    error
                );
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ErrorResponse {
                        status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                        error: format!("Failed to remove existing storage: {error:#}"),
                    }),
                )
            })?;
    }

    let storage = state
        .application
        .storage
        .create_client_storage(&storage_spec)
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error: format!("Failed to provision new client storage: {}", error),
                }),
            )
        })?;

    apply_storage_to_update_request(&mut request, &storage);

    // ------------------------------------------------------------------------
    // Persist the new client configuration.
    // ------------------------------------------------------------------------

    let client = manager.update(&id, request).await.map_err(|e| {
        // Database update failed. Remove newly created storage.
        if let Err(cleanup_error) = state.application.storage.destroy_client_storage(&storage) {
            error!(
                "Failed to rollback newly created storage after database update failure: {}",
                cleanup_error
            );
        }

        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                error: format!("Failed to update client: {}", e),
            }),
        )
    })?;

    // Renaming rebuilds the initiator ACL, so the menu must use the saved identity.
    // Persist the effective selection and destroy clone datasets that are
    // no longer selected (their LUNs were already pruned by provisioning).
    // Clone cleanup is best-effort: the boot storage above is healthy, and
    // orphans are retried on the next sync.
    persist_game_selection(&state.db_pool, &id, &effective_game_stored).await?;
    if let Err(error) = state
        .application
        .storage
        .destroy_game_clones_except(&id, &storage_spec.game_disks)
    {
        tracing::warn!(
            "Failed to destroy deselected game clones for client '{}': {}",
            client.name,
            error
        );
    }

    info!("Updated client: {}", client.name);

    // Refresh IP cache.
    if let Err(e) = state.refresh_client_ips().await {
        tracing::warn!("Failed to refresh client IPs cache: {}", e);
    }

    // Regenerate DHCP.
    refresh_dhcp(&state, &settings, "updating client").await;

    Ok(Json(client))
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
) -> Result<Json<crate::domain::Client>, (StatusCode, Json<ErrorResponse>)> {
    if !claims.is_admin() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(ErrorResponse {
                status: 403,
                error: "Only administrators can exit legacy Super mode".into(),
            }),
        ));
    }
    let current = ClientManager::new(state.db_pool.clone())
        .get(&id)
        .await
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    status: 404,
                    error: "Client not found".into(),
                }),
            )
        })?;
    if crate::utils::network::is_online(&current.ip).await {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                status: 409,
                error: "Legacy Super exit requires the client to be offline".into(),
            }),
        ));
    }
    state
        .super_client_service()
        .await
        .exit_legacy(&id, &request.snapshot)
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
            let status = if conflict {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (
                status,
                Json(ErrorResponse {
                    status: status.as_u16(),
                    error: if conflict {
                        "Legacy Super exit conflicts with the client's current state".into()
                    } else {
                        "Legacy Super exit could not be completed".into()
                    },
                }),
            )
        })
}

// ============================================================================
// Delete client
// ============================================================================

/// Rotate a client's iSCSI CHAP secret without a storage rebuild.
///
/// The username is stable; only the secret changes. Enforcement turns on
/// as a side effect (rotating for an open target would be pointless), the
/// new credentials apply live to the target. The dispatcher reads the new
/// secret for the next boot response. Existing sessions persist; only new
/// logins need the new secret.
pub async fn rotate_client_chap(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    let _client_guard = state.client_mutations.lock_client(&id).await;
    if crate::application::client_storage_reservations::has_storage_reservation(&state.db_pool, &id)
        .await
        .map_err(|error| {
            tracing::error!(client_id = %id, %error, "failed to check client storage reservation");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: "Failed to check client storage reservation".into(),
                }),
            )
        })?
    {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                status: 409,
                error: "Client storage is reserved by an installer session or hardware profile"
                    .into(),
            }),
        ));
    }
    let err = |error: String| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse { status: 500, error }),
        )
    };

    let manager = ClientManager::new(state.db_pool.clone());
    let existing = manager.get(&id).await.map_err(|error| {
        tracing::error!(client_id = %id, %error, "failed to load client for CHAP rotation");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                status: 500,
                error: "Failed to load client".to_string(),
            }),
        )
    })?;

    let username = existing
        .chap_user
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| {
            crate::infrastructure::iscsi::ChapCredentials::username_for_client(&existing.name)
        });
    let mut creds = crate::infrastructure::iscsi::ChapCredentials::generate(&existing.name)
        .map_err(|error| err(format!("Failed to generate CHAP secret: {}", error)))?;
    creds.username = username.clone();

    client::enable_chap_credentials(&state.db_pool, &id, &creds.username, &creds.password)
        .await
        .map_err(|error| err(format!("Failed to persist CHAP secret: {}", error)))?;

    if let Some(target_iqn) = existing
        .target_iqn
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        state
            .application
            .storage
            .set_target_chap(target_iqn, Some(&creds))
            .map_err(|error| err(format!("Failed to apply CHAP secret: {}", error)))?;
    }

    tracing::info!(
        client_id = %id,
        user = %creds.username,
        "rotated iSCSI CHAP secret"
    );
    Ok(Json(serde_json::json!({
        "message": format!("CHAP secret rotated for '{}'", existing.name),
        "username": creds.username,
        "password": creds.password,
        "chap_enabled": true,
    })))
}

/// Ask a client to boot WinPE for NIC inventory on its next enrollment.
///
/// The flag is consumed when the PXE handler dispatches the inventory boot, so
/// the boot after that returns to normal dispatch. A provisioned client may
/// request one too: a shared Windows image revision only carries the Boot NICs
/// that were inventoried before it was prepared, so a machine with a different
/// adapter must report its Boot NIC before the server can widen that revision.
/// The dispatcher serves the inventory script before storage readiness, so this
/// request never creates, exposes or changes the client's iSCSI target.
pub async fn request_inventory_boot(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorResponse>)> {
    let manager = ClientManager::new(state.db_pool.clone());
    let existing = manager.get(&id).await.map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                status: 404,
                error: format!("Client not found: {}", id),
            }),
        )
    })?;
    // An open installation session owns this client's next boot. An inventory
    // request would divert the installer that is still writing the image.
    let active_installation =
        crate::persistence::repositories::installation::InstallationRepository::new(
            state.db_pool.clone(),
        )
        .active(existing.id.as_str())
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: format!("Failed to check installation sessions for: {}", id),
                }),
            )
        })?;
    if active_installation.is_some() {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                status: 409,
                error: "client has an open installation session; finish or close it before requesting an inventory boot"
                    .to_string(),
            }),
        ));
    }
    // A Super session also owns the client's next boot: WinPE inventory would
    // replace the session's image boot. The repository re-checks this and the
    // installation session atomically with the write, so a session that starts
    // after this message-selecting read still cannot lose its boot.
    let active_super: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM super_sessions WHERE client_id = ? AND state != 'completed')",
    )
    .bind(existing.id.as_str())
    .fetch_one(&state.db_pool)
    .await
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorResponse {
                status: 500,
                error: format!("Failed to check Super sessions for: {}", id),
            }),
        )
    })?;
    if active_super || existing.is_super_mode() {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                status: 409,
                error:
                    "client is in a Super session; finish it before requesting an inventory boot"
                        .to_string(),
            }),
        ));
    }
    let requested = client::request_inventory_boot(&state.db_pool, &id)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: 500,
                    error: format!("Failed to request inventory boot: {error}"),
                }),
            )
        })?;
    if requested == 0 {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                status: 409,
                error: "client is no longer eligible for an inventory boot; finish or close its installation or Super session and retry"
                    .to_string(),
            }),
        ));
    }
    tracing::info!(client_id = %id, "requested WinPE NIC inventory boot");
    Ok(Json(serde_json::json!({
        "message": format!("Inventory boot requested for '{}'", existing.name),
    })))
}

#[cfg(test)]
mod error_contract_tests {
    use super::ErrorResponse;
    use axum::{body::to_bytes, http::StatusCode, response::IntoResponse};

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

    #[tokio::test]
    async fn client_errors_use_the_shared_structured_contract() {
        let response = ErrorResponse {
            status: StatusCode::BAD_REQUEST.as_u16(),
            error: "invalid client".to_string(),
        }
        .into_response();
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(payload["code"], "invalid_request");
        assert_eq!(payload["message"], "invalid client");
        assert!(payload["operation_id"].as_str().is_some());
        assert_eq!(payload["details"], serde_json::json!({}));
        assert!(payload.get("error").is_none());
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
            config: crate::config::RuntimeConfig::default(),
            client_mutations: crate::state::ClientMutationLocks::default(),
            settings: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::core::config::Settings::default(),
            )),
            db_pool: pool.clone(),
            config_path: std::path::PathBuf::new(),
            client_ips: std::sync::Arc::new(tokio::sync::RwLock::new(Vec::new())),
            metrics_collector: std::sync::Arc::new(crate::metrics::MetricsCollector::default()),
            ssh_executor: std::sync::Arc::new(crate::ssh_executor::SshExecutor::new()),
            application: std::sync::Arc::new(crate::application::ApplicationServices::new(pool)),
        }
    }

    #[tokio::test]
    async fn installer_media_assignment_accepts_every_catalog_media_type() {
        let state = test_state().await;
        let now = chrono::Utc::now().to_rfc3339();
        for (index, media_type) in ["windows_iso", "winpe", "linux_iso", "other_iso"]
            .into_iter()
            .enumerate()
        {
            let id = format!("media-{index}");
            sqlx::query("INSERT INTO installer_media (id, display_name, media_type, managed_path, byte_size, checksum, validation_state, is_default, created_at, updated_at) VALUES (?, ?, ?, ?, 2048, 'sha', 'valid', 0, ?, ?)")
                .bind(&id)
                .bind(&id)
                .bind(media_type)
                .bind(format!("/managed/{id}.iso"))
                .bind(&now)
                .bind(&now)
                .execute(&state.db_pool)
                .await
                .unwrap();

            let selected = super::installer_media_for_assignment(&state, Some(&id), false)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(selected.id, id);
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
        assert!(!super::is_recorded_writeback_destination(&client, &desired));

        desired.source = super::StorageSource::Snapshot("diskless/images/new@ready".into());
        desired.dataset = dataset.into();
        assert!(!super::is_recorded_writeback_destination(&client, &desired));

        client.writeback = Some(dataset.into());
        assert!(super::is_recorded_writeback_destination(&client, &desired));

        client.name = "PC002".into();
        assert!(!super::is_recorded_writeback_destination(&client, &desired));

        client.name = "PC001".into();
        client.master = dataset.into();
        assert!(!super::is_recorded_writeback_destination(&client, &desired));
    }

    async fn ready_revision(pool: &sqlx::SqlitePool, packages: &[&str]) -> String {
        let owned: Vec<String> = packages.iter().map(|value| value.to_string()).collect();
        let revision = crate::application::windows_servicing::ensure_managed_revision(
            pool, "img-win", "snap", &owned,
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
        assert!(error.0.error.contains("managed Super session"));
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
        assert!(error.0.error.contains("managed Super session"));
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
            error.0.error.contains("snapshot clone"),
            "{:?}",
            error.0.error
        );
    }

    #[tokio::test]
    async fn provisioned_client_can_request_a_one_shot_inventory_boot() {
        let state = test_state().await;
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
            media_id: "media".into(),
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
        assert!(
            error.0.error.contains("open installation session"),
            "{:?}",
            error.0.error
        );
    }

    #[tokio::test]
    async fn inventory_boot_is_refused_while_a_super_session_is_open() {
        let state = test_state().await;
        let client = super::ClientManager::new(state.db_pool.clone())
            .create(client_request("tank/image/windows"))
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
        assert!(
            error.0.error.contains("Super session"),
            "{:?}",
            error.0.error
        );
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
