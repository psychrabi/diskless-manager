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
    core::client::{Client, UpdateClientRequest},
    domain::UpdateClient,
    state::AppState,
    validation::{validate_ip_address, validate_mac_address},
};

fn can_use_typed_update(request: &UpdateClientRequest) -> bool {
    request.installer_media_id.is_none()
        && request.action.is_none()
        && request.make_super.is_none()
        && request.name.is_none()
        && request.master.is_none()
        && request.snapshot.is_none()
        && request.use_game_disk.is_none()
        && request.game_disks.is_none()
        && request.chap_enabled.is_none()
        && request.enabled.is_none()
        && request.block_store.is_none()
        && request.block_device.is_none()
        && request.target_iqn.is_none()
        && request.writeback.is_none()
}

/// Compatibility update entrypoint.
///
/// Low-risk persistence-only updates are handled by the typed application
/// service. Storage/game/auth/action updates still delegate to the established
/// legacy orchestrator until their dedicated application services are ready.
pub async fn update_client(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Extension(claims): Extension<crate::types::Claims>,
    Json(request): Json<UpdateClientRequest>,
) -> ApiResult<Json<Client>> {
    if !can_use_typed_update(&request) {
        return super::clients::update_client(
            State(state),
            Path(id),
            Extension(claims),
            Json(request),
        )
        .await;
    }

    let _client_guard = if request.ip.is_some() {
        state.client_mutations.lock_client_and_addresses(&id).await
    } else {
        state.client_mutations.lock_client(&id).await
    };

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

    let current = state
        .application
        .clients
        .get_by_string(&id)
        .await
        .map_err(|error| client_internal_error(&id, "Failed to load client", error))?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "Client not found", Value::Null))?;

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

    let stops_keeping = request.keep_writeback == Some(false) && current.keep_writeback;
    let update = save_update(&state, &id, &current, request);
    if stops_keeping {
        super::clients::update_stopping_persistence(&state, &id, update).await
    } else {
        update.await
    }
}

async fn save_update(
    state: &AppState,
    id: &str,
    current: &crate::domain::Client,
    request: UpdateClientRequest,
) -> ApiResult<Json<Client>> {
    super::nvmeof::release_for_identity_change(
        state,
        id,
        (&current.name, &current.ip.to_string()),
        None,
        request.ip.as_deref(),
    )
    .await?;

    let settings = state.settings.read().await.clone();

    let update = UpdateClient {
        mac: request.mac,
        ip: request.ip,
        keep_writeback: request.keep_writeback,
        ..UpdateClient::default()
    };

    let client = state
        .application
        .clients
        .update_by_string(id, update)
        .await
        .map_err(|error| client_internal_error(id, "Failed to update client", error))?;

    if let Err(error) = state.refresh_client_ips().await {
        tracing::warn!(%error, "failed to refresh client IP cache after update");
    }
    super::clients::refresh_dhcp(state, &settings, "updating client").await;

    Ok(Json(domain_to_legacy(client)))
}

#[cfg(test)]
mod tests {
    use super::{can_use_typed_update, UpdateClientRequest};

    fn empty_request() -> UpdateClientRequest {
        UpdateClientRequest {
            installer_media_id: None,
            name: None,
            mac: None,
            ip: None,
            master: None,
            snapshot: None,
            keep_writeback: None,
            use_game_disk: None,
            game_disks: None,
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

    #[test]
    fn simple_identity_and_keep_writeback_updates_use_typed_path() {
        let mut request = empty_request();
        request.ip = Some("192.168.1.42".into());
        request.keep_writeback = Some(false);
        assert!(can_use_typed_update(&request));
    }

    #[test]
    fn storage_and_action_updates_stay_on_legacy_path() {
        let mut request = empty_request();
        request.master = Some("tank/windows".into());
        assert!(!can_use_typed_update(&request));
        request.master = None;
        request.action = Some("reset".into());
        assert!(!can_use_typed_update(&request));
    }
}
