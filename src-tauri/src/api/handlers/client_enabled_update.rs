use crate::persistence::repositories::client;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};

use super::clients::{domain_to_legacy, ErrorResponse};
use crate::{
    core::client::{Client, UpdateClientRequest},
    state::AppState,
};

fn is_enabled_only_update(request: &UpdateClientRequest) -> bool {
    request.enabled.is_some()
        && request.installer_media_id.is_none()
        && request.action.is_none()
        && request.make_super.is_none()
        && request.name.is_none()
        && request.mac.is_none()
        && request.ip.is_none()
        && request.master.is_none()
        && request.snapshot.is_none()
        && request.keep_writeback.is_none()
        && request.use_game_disk.is_none()
        && request.game_disks.is_none()
        && request.chap_enabled.is_none()
        && request.block_store.is_none()
        && request.block_device.is_none()
        && request.target_iqn.is_none()
        && request.writeback.is_none()
}

/// `PUT /api/clients/{id}`.
///
/// Each handler serves the narrowest update it recognizes and passes the rest
/// down the chain:
/// 1. here: enable or disable only;
/// 2. [`client_game_update`](super::client_game_update): game disks only;
/// 3. [`client_identity_update`](super::client_identity_update): MAC, IP and
///    keep-writeback;
/// 4. [`clients::update_client`](super::clients::update_client): everything
///    else, including storage, actions and Super changes.
pub async fn update_client(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Extension(claims): Extension<crate::types::Claims>,
    Json(request): Json<UpdateClientRequest>,
) -> Result<Json<Client>, (StatusCode, Json<ErrorResponse>)> {
    if !is_enabled_only_update(&request) {
        return super::client_game_update::update_client(
            State(state),
            Path(id),
            Extension(claims),
            Json(request),
        )
        .await;
    }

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
                error: "Client storage is reserved by an installer session or hardware profile; close recovery or remove the profile before changing it".into(),
            }),
        ));
    }

    let _existing = state
        .application
        .clients
        .get_by_string(&id)
        .await
        .map_err(|error| {
            tracing::error!(client_id = %id, %error, "failed to load client for enablement update");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    status: StatusCode::INTERNAL_SERVER_ERROR.as_u16(),
                    error: "Failed to load client".to_string(),
                }),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    status: StatusCode::NOT_FOUND.as_u16(),
                    error: "Client not found".to_string(),
                }),
            )
        })?;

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
                error: "Client storage recovery is pending; retry after recovery completes".into(),
            }),
        ));
    }

    let enabled = request
        .enabled
        .expect("enabled-only request has enabled value");
    let settings = state.settings.read().await.clone();

    let client = state
        .application
        .clients
        .set_enabled_flag(&id, enabled)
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
        tracing::warn!(%error, "failed to refresh client IP cache after enabled-state update");
    }
    super::clients::refresh_dhcp(&state, &settings, "enabled-state update").await;

    Ok(Json(domain_to_legacy(client)))
}

#[cfg(test)]
mod tests {
    use super::is_enabled_only_update;
    use crate::core::client::UpdateClientRequest;

    fn request() -> UpdateClientRequest {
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
            enabled: Some(false),
            block_store: None,
            block_device: None,
            target_iqn: None,
            writeback: None,
            action: None,
            make_super: None,
        }
    }

    #[test]
    fn enabled_only_request_uses_typed_path() {
        assert!(is_enabled_only_update(&request()));
    }

    #[test]
    fn enabled_plus_other_changes_delegate() {
        let mut ip_request = request();
        ip_request.ip = Some("192.168.1.42".into());
        assert!(!is_enabled_only_update(&ip_request));

        let mut chap_request = request();
        chap_request.chap_enabled = Some(true);
        assert!(!is_enabled_only_update(&chap_request));

        let mut game_request = request();
        game_request.game_disks = Some(vec!["tank/game/a".into()]);
        assert!(!is_enabled_only_update(&game_request));
    }
}
