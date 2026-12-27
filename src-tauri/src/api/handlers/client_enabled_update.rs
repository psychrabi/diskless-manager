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
) -> ApiResult<Json<Client>> {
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
            client_internal_error(&id, "Failed to check client storage reservation", error)
        })?
    {
        return Err(api_error(StatusCode::CONFLICT, "Client storage is reserved by an installer session or hardware profile; close recovery or remove the profile before changing it", Value::Null));
    }

    let _existing = state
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

    let enabled = request
        .enabled
        .expect("enabled-only request has enabled value");
    let settings = state.settings.read().await.clone();

    let client = state
        .application
        .clients
        .set_enabled_flag(&id, enabled)
        .await
        .map_err(|error| client_internal_error(&id, "Failed to update client", error))?;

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

    mod route {
        use axum::{
            body::{to_bytes, Body},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        async fn put(
            app: &axum::Router,
            token: &str,
            id: &str,
            body: serde_json::Value,
        ) -> (StatusCode, serde_json::Value) {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri(format!("/api/clients/{id}"))
                        .header("authorization", format!("Bearer {token}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            (status, serde_json::from_slice(&body).unwrap())
        }

        #[tokio::test]
        async fn every_update_path_reports_an_unknown_client_as_not_found() {
            let (_state, app, admin, _user) = crate::api::security_tests::setup().await;
            for body in [
                serde_json::json!({"enabled": false}),
                serde_json::json!({"use_game_disk": true}),
                serde_json::json!({"mac": "02:00:00:00:00:09"}),
                serde_json::json!({"master": "tank/image/windows"}),
            ] {
                let (status, error) = put(&app, &admin, "missing", body.clone()).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
                assert_eq!(error["code"], "not_found", "{body}");
            }
        }

        #[tokio::test]
        async fn installer_media_cannot_be_attached_with_a_partial_update() {
            let (state, app, admin, _) = crate::api::security_tests::setup().await;
            sqlx::query(
                "INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at)
                 VALUES ('pc', 'PC-01', '02:00:00:00:00:01', '192.0.2.10', 'tank/image/windows', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            )
            .execute(&state.db_pool)
            .await
            .unwrap();

            let (status, error) = put(
                &app,
                &admin,
                "pc",
                serde_json::json!({
                    "installer_media_id": "media",
                }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
            assert!(error["message"]
                .as_str()
                .unwrap()
                .contains("isolated image session"));
        }

        #[tokio::test]
        async fn a_name_or_mac_cannot_bypass_the_pending_recovery_check() {
            let (state, app, admin, _user) = crate::api::security_tests::setup().await;
            sqlx::raw_sql(
                "INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at)
                 VALUES ('pc', 'PC-01', '02:00:00:00:00:01', '192.0.2.10', 'tank/image/windows', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO client_offline_resets(client_id, fingerprint, operation) VALUES ('pc', '', '{}');",
            )
            .execute(&state.db_pool)
            .await
            .unwrap();
            // A full update refused after the safety checks and before any
            // storage work, so a bypass shows up as a different refusal.
            let body = serde_json::json!({
                "master": "tank/image/windows",
                "installer_media_id": "media",
            });
            for alias in ["pc", "PC-01", "02:00:00:00:00:01"] {
                let (status, error) = put(&app, &admin, alias, body.clone()).await;
                assert_eq!(status, StatusCode::CONFLICT, "{alias}: {error}");
                assert!(
                    error["message"]
                        .as_str()
                        .unwrap()
                        .contains("recovery is pending"),
                    "{alias}: {error}"
                );
            }
        }

        #[tokio::test]
        async fn pending_recovery_blocks_enablement_and_identity_changes() {
            let (state, app, admin, _user) = crate::api::security_tests::setup().await;
            sqlx::raw_sql(
                "INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at)
                 VALUES ('pc', 'PC-01', '02:00:00:00:00:01', '192.0.2.10', 'tank/image/windows', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                 INSERT INTO client_offline_resets(client_id, fingerprint, operation) VALUES ('pc', '', '{}');",
            )
            .execute(&state.db_pool)
            .await
            .unwrap();
            for body in [
                serde_json::json!({"enabled": false}),
                serde_json::json!({"ip": "192.0.2.20"}),
            ] {
                let (status, error) = put(&app, &admin, "pc", body.clone()).await;
                assert_eq!(status, StatusCode::CONFLICT, "{body} {error}");
                assert_eq!(error["code"], "state_conflict", "{body}");
                assert!(
                    error["message"]
                        .as_str()
                        .unwrap()
                        .contains("recovery is pending"),
                    "{error}"
                );
            }
            let (enabled, ip): (bool, String) =
                sqlx::query_as("SELECT enabled, ip FROM clients WHERE id = 'pc'")
                    .fetch_one(&state.db_pool)
                    .await
                    .unwrap();
            assert!(enabled);
            assert_eq!(ip, "192.0.2.10");
        }
    }
}
