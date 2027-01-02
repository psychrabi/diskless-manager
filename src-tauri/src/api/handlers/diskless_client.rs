//! Check-ins of Diskless Client, the service inside a running Linux client,
//! and the administrator's view of it.
//!
//! A check-in carries no bearer token: like a console registration, it is
//! accepted only from the address connected to the client's own disk.

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::net::SocketAddr;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use super::remote_console::{booted_client, normalize};
use crate::api::error::{api_error, require_admin, ApiResult};
use crate::application::client_messages::{self, Outcome, Receipt};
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
    diskless_client::check_in(
        &state.db_pool,
        &state.application.client_messages,
        client.id.as_str(),
        &address,
        report,
    )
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMessage {
    pub text: String,
}

/// `POST /api/clients/{id}/diskless-client/message`: show plain text to the
/// client's user. Succeeds only when the client says its desktop accepted the
/// message. The text is not logged.
pub async fn send_message(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    Json(message): Json<NewMessage>,
) -> ApiResult<StatusCode> {
    require_admin(&claims)?;
    let refuse = |status, text: &str| Err(api_error(status, text, Value::Null));
    if !client_messages::is_valid(&message.text) {
        return refuse(
            StatusCode::BAD_REQUEST,
            "A message needs 1 to 500 characters, without tabs or control characters",
        );
    }
    let status = diskless_client::status(&state.db_pool, &id)
        .await
        .map_err(|error| internal("The client's report could not be loaded", error))?;
    match status.filter(|status| status.online) {
        None => {
            return refuse(
                StatusCode::CONFLICT,
                "Diskless Client is not running on this client",
            )
        }
        Some(status) if !status.details.shows_messages => {
            return refuse(
                StatusCode::CONFLICT,
                "Diskless Client on this client is too old to show messages",
            )
        }
        Some(_) => {}
    }
    let outcome = state
        .application
        .client_messages
        .send(&id, &message.text)
        .await;
    tracing::info!(client_id = %id, administrator = %claims.username, ?outcome, "message to a client");
    let (status, text) = match outcome {
        Outcome::Receipt(Receipt::Shown) => return Ok(StatusCode::NO_CONTENT),
        Outcome::Receipt(Receipt::NobodySignedIn) => (
            StatusCode::CONFLICT,
            "Not shown: nobody is signed in on this client",
        ),
        Outcome::Receipt(Receipt::Refused) => (
            StatusCode::CONFLICT,
            "Not shown: the client's desktop did not accept the message",
        ),
        Outcome::Receipt(Receipt::Invalid) => (
            StatusCode::CONFLICT,
            "Not shown: the client did not accept the text",
        ),
        Outcome::Receipt(Receipt::Unconfirmed) | Outcome::Unknown => (
            StatusCode::CONFLICT,
            "The client received the message, but it is unknown whether it was shown",
        ),
        Outcome::NotTaken => (
            StatusCode::CONFLICT,
            "Not shown: the client did not fetch the message in time",
        ),
        Outcome::Busy => (
            StatusCode::CONFLICT,
            "Another message is on its way to this client",
        ),
        Outcome::TooManyWaiting => (
            StatusCode::TOO_MANY_REQUESTS,
            "Too many messages are on their way. Try again in a few seconds",
        ),
    };
    refuse(status, text)
}

#[derive(Deserialize)]
pub struct MessageReceipt {
    pub target_iqn: String,
    pub id: String,
    pub outcome: Receipt,
}

/// `POST /api/pxe/diskless-client/message-receipt`: what became of a message.
/// Trusted like a check-in.
pub async fn confirm_message(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(receipt): Json<MessageReceipt>,
) -> ApiResult<Json<Value>> {
    let client = booted_client(&state, None, Some(&receipt.target_iqn), peer.ip()).await?;
    state
        .application
        .client_messages
        .confirm(client.id.as_str(), &receipt.id, receipt.outcome);
    Ok(Json(serde_json::json!({})))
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

    #[tokio::test]
    async fn only_administrators_send_valid_messages_to_running_clients() {
        let state = state().await;
        let send = |role, text: &str| {
            send_message(
                State(state.clone()),
                claims(role),
                Path("pc".to_owned()),
                Json(NewMessage { text: text.into() }),
            )
        };
        let (status, _) = send("user", "hello").await.unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send("admin", "\u{1b}[31m").await.unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = send("admin", "hello").await.unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);

        let messages = &state.application.client_messages;
        let poll = |shows_messages: bool| {
            let report = serde_json::from_value(serde_json::json!({
                "target_iqn": "iqn.2024-01.test:client.pc", "version": "1",
                "details": {"shows_messages": shows_messages},
            }))
            .unwrap();
            diskless_client::check_in(&state.db_pool, messages, "pc", "192.0.2.1", report)
        };
        poll(false).await.unwrap();
        let (_, Json(body)) = send("admin", "hello").await.unwrap_err();
        assert!(body["message"].as_str().unwrap().contains("too old"));

        poll(true).await.unwrap();
        for (receipt, expected) in [
            (Receipt::Shown, Ok(StatusCode::NO_CONTENT)),
            (Receipt::NobodySignedIn, Err("nobody is signed in")),
            (Receipt::Unconfirmed, Err("unknown whether")),
        ] {
            let (sent, ()) = tokio::join!(send("admin", "hello"), async {
                let message = loop {
                    if let Some(message) = poll(true).await.unwrap().message {
                        break message;
                    }
                };
                messages.confirm("pc", &message.id, receipt);
            });
            match (sent, expected) {
                (Ok(status), Ok(expected)) => assert_eq!(status, expected),
                (Err((status, Json(body))), Err(expected)) => {
                    assert_eq!(status, StatusCode::CONFLICT);
                    assert!(body["message"].as_str().unwrap().contains(expected));
                }
                (sent, _) => panic!("{receipt:?}: {sent:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_receipt_needs_the_clients_own_disk_session() {
        let receipt = serde_json::from_value(serde_json::json!({
            "target_iqn": "iqn.2024-01.test:client.pc", "id": "a", "outcome": "shown",
        }))
        .unwrap();
        let peer = ConnectInfo("192.0.2.1:50000".parse().unwrap());
        let (status, _) = confirm_message(State(state().await), peer, Json(receipt))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}
