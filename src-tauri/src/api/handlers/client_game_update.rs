use crate::persistence::repositories::client;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};

use serde_json::Value;

use super::clients::{client_internal_error, domain_to_legacy};
use crate::{
    api::error::{api_error, ApiResult},
    application::storage_service::resolve_game_selection,
    core::client::{Client, UpdateClientRequest},
    domain::UpdateClient,
    state::AppState,
};

fn is_game_only_candidate(request: &UpdateClientRequest) -> bool {
    (request.use_game_disk.is_some() || request.game_disks.is_some())
        && request.installer_media_id.is_none()
        && request.action.is_none()
        && request.make_super.is_none()
        && request.name.is_none()
        && request.mac.is_none()
        && request.ip.is_none()
        && request.master.is_none()
        && request.keep_writeback.is_none()
        && request.chap_enabled.is_none()
        && request.enabled.is_none()
        && request.block_store.is_none()
        && request.block_device.is_none()
        && request.target_iqn.is_none()
        && request.writeback.is_none()
}

fn is_actual_game_only_update(
    request: &UpdateClientRequest,
    existing: &crate::domain::Client,
) -> bool {
    // Preserve the legacy storage-change check exactly. In particular,
    // snapshot omission on a snapshot-backed client is a boot-storage change.
    if request.snapshot != existing.snapshot {
        return false;
    }

    request
        .use_game_disk
        .is_some_and(|enabled| enabled != existing.use_game_disk)
        || request
            .game_disks
            .as_ref()
            .is_some_and(|selection| selection.as_slice() != existing.game_disks.as_slice())
}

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

    Ok(resolve_game_selection(
        use_game_disk,
        stored_or_requested,
        &discovered,
    ))
}

pub async fn update_client(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Extension(claims): Extension<crate::types::Claims>,
    Json(request): Json<UpdateClientRequest>,
) -> ApiResult<Json<Client>> {
    if !is_game_only_candidate(&request) {
        return super::client_identity_update::update_client(
            State(state),
            Path(id),
            Extension(claims),
            Json(request),
        )
        .await;
    }

    let client_guard = state.client_mutations.lock_client(&id).await;

    let existing = state
        .application
        .clients
        .get_by_string(&id)
        .await
        .map_err(|error| client_internal_error(&id, "Failed to load client", error))?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "Client not found", Value::Null))?;

    if !is_actual_game_only_update(&request, &existing) {
        drop(client_guard);
        return super::client_identity_update::update_client(
            State(state),
            Path(id),
            Extension(claims),
            Json(request),
        )
        .await;
    }

    if crate::application::client_storage_reservations::has_storage_reservation(&state.db_pool, &id)
        .await
        .map_err(|error| {
            client_internal_error(&id, "Failed to check client storage reservation", error)
        })?
    {
        return Err(api_error(StatusCode::CONFLICT, "Client storage is reserved by an installer session or hardware profile; close recovery or remove the profile before changing it", Value::Null));
    }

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

    let settings = state.settings.read().await.clone();
    let effective_flag = request.use_game_disk.unwrap_or(existing.use_game_disk);
    let effective_stored = request
        .game_disks
        .clone()
        .unwrap_or_else(|| existing.game_disks.clone());
    let resolved = resolve_effective_game_selection(&state, effective_flag, &effective_stored)
        .map_err(|error| client_internal_error(&id, "Failed to resolve game selection", error))?;

    let chap = if existing.chap_enabled {
        crate::core::reconciliation::ensure_chap_credentials(
            &state.db_pool,
            &id,
            &existing.name,
            true,
        )
        .await
        .map_err(|error| client_internal_error(&id, "Failed to ensure CHAP credentials", error))?
    } else {
        None
    };

    let target_iqn = existing.target_iqn.clone().unwrap_or_else(|| {
        format!(
            "{}:client.{}",
            settings.iscsi.target_prefix,
            existing.name.trim().to_lowercase()
        )
    });

    state
        .application
        .storage
        .sync_game_storage(&id, &existing.name, &target_iqn, &resolved, chap.as_ref())
        .map_err(|error| client_internal_error(&id, "Failed to synchronize game storage", error))?;

    state
        .application
        .clients
        .set_game_selection(&id, &effective_stored)
        .await
        .map_err(|error| {
            client_internal_error(&id, "Failed to save the game disk selection", error)
        })?;

    let client = state
        .application
        .clients
        .update_by_string(
            &id,
            UpdateClient {
                use_game_disk: request.use_game_disk,
                ..UpdateClient::default()
            },
        )
        .await
        .map_err(|error| client_internal_error(&id, "Failed to update client", error))?;

    if let Err(error) = state.refresh_client_ips().await {
        tracing::warn!(%error, "failed to refresh client IP cache after game-disk update");
    }
    super::clients::refresh_dhcp(&state, &settings, "game-disk update").await;

    Ok(Json(domain_to_legacy(client)))
}

#[cfg(test)]
mod tests {
    use super::{is_actual_game_only_update, is_game_only_candidate};
    use crate::{
        core::client::UpdateClientRequest,
        domain::{Client, CreateClient, PxeMode},
    };

    fn request() -> UpdateClientRequest {
        UpdateClientRequest {
            installer_media_id: None,
            name: None,
            mac: None,
            ip: None,
            master: None,
            snapshot: None,
            keep_writeback: None,
            use_game_disk: Some(true),
            game_disks: Some(vec!["tank/game/a".into()]),
            chap_enabled: None,
            enabled: None,
            block_store: None,
            block_device: None,
            target_iqn: None,
            writeback: None,
            action: None,
            make_super: None,
        }
    }

    fn client(snapshot: Option<&str>) -> Client {
        let mut client = Client::create(CreateClient {
            installer_media_id: None,
            enabled: None,
            name: "PC001".into(),
            mac: "00:11:22:33:44:55".into(),
            ip: "192.168.1.10".into(),
            master: "tank/master".into(),
            snapshot: snapshot.map(str::to_string),
            block_store: None,
            block_device: None,
            target_iqn: None,
            pxe_mode: PxeMode::Uefi,
            keep_writeback: true,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap_enabled: false,
        })
        .unwrap();
        client.game_disks = Vec::new();
        client
    }

    #[test]
    fn plain_game_request_is_a_candidate() {
        assert!(is_game_only_candidate(&request()));
    }

    #[test]
    fn omitted_snapshot_on_snapshot_backed_client_stays_legacy() {
        let existing = client(Some("tank/master@ready"));
        assert!(!is_actual_game_only_update(&request(), &existing));
    }

    #[test]
    fn matching_snapshot_and_changed_game_settings_are_game_only() {
        let existing = client(Some("tank/master@ready"));
        let mut request = request();
        request.snapshot = existing.snapshot.clone();
        assert!(is_actual_game_only_update(&request, &existing));
    }

    #[test]
    fn unchanged_game_values_delegate_instead_of_forcing_game_sync() {
        let mut existing = client(None);
        existing.use_game_disk = true;
        existing.game_disks = vec!["tank/game/a".into()];
        assert!(!is_actual_game_only_update(&request(), &existing));
    }
}
