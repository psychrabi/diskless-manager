//! Check-ins of Diskless Client, the service inside a running Linux client,
//! and the administrator's view of it.
//!
//! A check-in carries no bearer token: like a console registration, it is
//! accepted only from the address holding the client's live iSCSI session.

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::Serialize;
use serde_json::Value;
use std::net::SocketAddr;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use super::remote_console::{booted_client, normalize};
use crate::api::error::{api_error, require_admin, ApiResult};
use crate::application::diskless_client::{self, CheckIn, Instructions, SettingsChange, Status};
use crate::infrastructure::pxe::linux_client_tools;
use crate::state::AppState;
use crate::types::Claims;

fn internal(context: &'static str, error: anyhow::Error) -> (StatusCode, Json<Value>) {
    tracing::error!(error = %format_args!("{error:#}"), "{context}");
    api_error(StatusCode::INTERNAL_SERVER_ERROR, context, Value::Null)
}

/// `POST /api/pxe/diskless-client/check-in`
pub async fn check_in(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(report): Json<CheckIn>,
) -> ApiResult<Json<Instructions>> {
    let client = booted_client(&state, None, Some(&report.target_iqn), peer.ip()).await?;
    let address = normalize(peer.ip()).to_string();
    diskless_client::check_in(&state.db_pool, client.id.as_str(), &address, report)
        .await
        .map(Json)
        .map_err(|error| internal("The check-in could not be stored", error))
}

/// `GET /api/pxe/diskless-client/download`: the program itself. It holds no
/// secret, and a client needs it before it can check in.
pub async fn download(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> ApiResult<Response> {
    let root = state.settings.read().await.http.root_dir.clone();
    let mime = header::HeaderValue::from_static("application/octet-stream");
    let response = ServeFile::new(linux_client_tools::program_path(root.as_ref()))
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {});
    if matches!(
        response.status(),
        StatusCode::NOT_FOUND | StatusCode::INTERNAL_SERVER_ERROR
    ) {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Diskless Client is not published on this server",
            Value::Null,
        ));
    }
    let mut response = response.into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, mime);
    Ok(response)
}

/// `status` is null while the client has never run Diskless Client.
#[derive(Debug, Serialize)]
pub struct DisklessClientView {
    pub status: Option<Status>,
    /// Address a client installs from and reports to.
    pub server_url: String,
}

async fn view(state: &AppState, id: &str) -> ApiResult<Json<DisklessClientView>> {
    let status = diskless_client::status(&state.db_pool, id)
        .await
        .map_err(|error| internal("The client's report could not be loaded", error))?;
    let settings = state.settings.read().await;
    Ok(Json(DisklessClientView {
        status,
        server_url:
            crate::application::installation_service::InstallationService::installer_api_base(
                &settings,
            ),
    }))
}

/// `GET /api/clients/{id}/diskless-client`
pub async fn get(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> ApiResult<Json<DisklessClientView>> {
    require_admin(&claims)?;
    view(&state, &id).await
}

/// `PUT /api/clients/{id}/diskless-client`: turn SSH or screen sharing on or off.
pub async fn configure(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    Json(change): Json<SettingsChange>,
) -> ApiResult<Json<DisklessClientView>> {
    require_admin(&claims)?;
    let known = diskless_client::configure(&state.db_pool, &id, change)
        .await
        .map_err(|error| internal("The settings could not be stored", error))?;
    if !known {
        return Err(api_error(
            StatusCode::CONFLICT,
            "This client has not run Diskless Client yet",
            Value::Null,
        ));
    }
    tracing::info!(client_id = %id, administrator = %claims.username, ?change, "client settings changed");
    view(&state, &id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(role: &str) -> Extension<Claims> {
        Extension(Claims {
            sub: "tester".into(),
            username: "tester".into(),
            role: role.into(),
            exp: i64::MAX,
            iat: 0,
            session_version: 0,
        })
    }

    async fn state() -> AppState {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, target_iqn, keep_writeback, use_game_disk, enabled, created_at, updated_at) VALUES ('pc', 'pc', '00:11:22:33:44:01', '192.0.2.1', 'pool/linux', 'iqn.2024-01.test:client.pc', 0, 0, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        AppState::for_tests(pool)
    }

    #[tokio::test]
    async fn a_check_in_needs_the_clients_own_disk_session() {
        let state = state().await;
        for (target, expected) in [
            ("iqn.2024-01.test:client.pc", StatusCode::FORBIDDEN),
            ("iqn.2024-01.test:client.other", StatusCode::NOT_FOUND),
        ] {
            let report = serde_json::from_value(
                serde_json::json!({"target_iqn": target, "version": "1.0.0"}),
            )
            .unwrap();
            let peer = ConnectInfo("192.0.2.1:50000".parse().unwrap());
            let (status, _) = check_in(State(state.clone()), peer, Json(report))
                .await
                .unwrap_err();
            assert_eq!(status, expected, "{target}");
        }
        assert!(diskless_client::status(&state.db_pool, "pc")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn only_administrators_see_or_change_a_client() {
        let state = state().await;
        let id = || Path("pc".to_owned());
        let change = SettingsChange {
            ssh: Some(true),
            remote_access: None,
        };
        let (status, _) = get(State(state.clone()), claims("user"), id())
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = configure(State(state.clone()), claims("user"), id(), Json(change))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);

        let Json(view) = get(State(state.clone()), claims("admin"), id())
            .await
            .unwrap();
        assert!(view.status.is_none());
        let (status, _) = configure(State(state), claims("admin"), id(), Json(change))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
    }
}
