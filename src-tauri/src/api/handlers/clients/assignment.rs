//! Storage assignment for `PUT /api/clients/{id}`: changing a client's image,
//! snapshot, writeback or game disks, rebuilding its storage to match, and
//! recovering a writeback destination recorded by an interrupted change.
//!
//! Callers hold the client's mutation lock for the whole assignment.

use axum::{http::StatusCode, Json};
use log::{error, info};

use super::{
    apply_storage_to_update_request, build_storage_spec, client_master_reservation_conflict,
    ensure_public_image_assignment, game_configuration_changed, is_unprovisioned_enrollment,
    persist_game_selection, preserve_persisted_target_iqn, refresh_dhcp,
    resolve_effective_game_selection, storage_configuration_changed, storage_from_client,
    ErrorResponse, UpdateClientResult,
};
use crate::{
    application::image_service::SuperMasterAssignmentReserved,
    core::client::{Client, ClientManager, UpdateClientRequest},
    domain::storage::{ClientStorage, ClientStorageSpec, StorageSource},
    persistence::repositories::client,
    state::AppState,
};

pub(super) fn is_recorded_writeback_destination(
    client: &Client,
    desired: &ClientStorageSpec,
) -> bool {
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

/// Applies an assignment change on behalf of a caller that already holds the
/// client's mutation lock, with the same guards as the HTTP update.
pub(crate) async fn apply_assignment_locked(
    state: &AppState,
    id: &str,
    request: UpdateClientRequest,
) -> anyhow::Result<()> {
    let manager = ClientManager::new(state.db_pool.clone());
    let existing = manager.get(id).await?;
    anyhow::ensure!(
        !crate::application::client_storage_reservations::has_storage_reservation(
            &state.db_pool,
            id
        )
        .await?,
        "client storage is reserved by an installer session or hardware profile"
    );
    anyhow::ensure!(
        client::pending_reset_count(&state.db_pool, id).await? == 0,
        "client storage recovery is pending"
    );
    let handler_error =
        |(_, Json(body)): (StatusCode, Json<ErrorResponse>)| anyhow::anyhow!(body.error);
    if let Some(master) = request.master.as_deref() {
        ensure_public_image_assignment(state, master)
            .await
            .map_err(handler_error)?;
    }
    let runtime = tokio::runtime::Handle::current();
    let (state, id) = (state.clone(), id.to_string());
    tokio::task::spawn_blocking(move || {
        runtime.block_on(update_client_assignment(
            state, manager, id, existing, request, None,
        ))
    })
    .await?
    .map(|_| ())
    .map_err(handler_error)
}

pub(super) async fn update_client_assignment(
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
        if let Err(error) = state.refresh_client_ips().await {
            tracing::warn!(%error, "failed to refresh client IP cache after client update");
        }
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
        if let Err(error) = state.refresh_client_ips().await {
            tracing::warn!(%error, "failed to refresh client IP cache after client update");
        }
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
