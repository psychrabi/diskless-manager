//! Screen consoles for booted clients.
//!
//! Preboot endpoints accept a client's console registration, and serve the
//! pinned UltraVNC files to Windows images from before Diskless Client had its
//! own screen server. Registration carries no bearer token: like driver
//! reports, it is trusted only when the request comes from an address holding
//! a live connection to the client's own disk. Admin endpoints return the
//! registered password and relay the browser to the client's VNC port.

use crate::{
    api::handlers::network_drivers::{resolve_report_client, verify_report_session},
    application::{installation_service::winpe_console_active, remote_console},
    domain::Client,
    infrastructure::pxe::ultravnc,
    persistence::repositories::installation::InstallationRepository,
    state::AppState,
    types::Claims,
};
use axum::{
    extract::{ws::WebSocketUpgrade, ConnectInfo, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};
use tokio::time;

type ApiError = (StatusCode, Json<Value>);

fn error(status: StatusCode, code: &str, message: &str) -> ApiError {
    (
        status,
        Json(json!({
            "code": code,
            "message": message,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "details": null,
        })),
    )
}

fn internal(context: &str, error_value: anyhow::Error) -> ApiError {
    tracing::error!(error = %format!("{error_value:#}"), "{context}");
    error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", context)
}

fn admin(claims: &Claims) -> Result<(), ApiError> {
    if claims.is_admin() {
        Ok(())
    } else {
        Err(error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Administrator access required",
        ))
    }
}

async fn boot_root(state: &AppState) -> PathBuf {
    PathBuf::from(&state.settings.read().await.http.root_dir)
}

async fn boot_server(state: &AppState) -> Result<Ipv4Addr, ApiError> {
    state
        .settings
        .read()
        .await
        .dhcp
        .next_server_ip
        .parse()
        .map_err(|_| {
            error(
                StatusCode::CONFLICT,
                "state_conflict",
                "Remote consoles require an IPv4 boot server address",
            )
        })
}

/// `GET /api/pxe/remote-console/ultravnc`: the pinned release's file list.
pub async fn ultravnc_manifest(
    State(state): State<AppState>,
) -> Result<Json<ultravnc::UltraVncManifest>, ApiError> {
    let root = boot_root(&state).await;
    tokio::task::spawn_blocking(move || ultravnc::installed(&root))
        .await
        .map_err(|error| internal("UltraVNC lookup failed", error.into()))?
        .map_err(|error| internal("UltraVNC release is unreadable", error))?
        .map(Json)
        .ok_or_else(|| {
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "UltraVNC has not been downloaded to this server",
            )
        })
}

/// `GET /api/pxe/remote-console/ultravnc/{name}`: one file of the release.
pub async fn ultravnc_file(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let path = ultravnc::file_path(&boot_root(&state).await, &name)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "not_found", "Unknown UltraVNC file"))?;
    let bytes = tokio::fs::read(&path).await.map_err(|_| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "UltraVNC has not been downloaded to this server",
        )
    })?;
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response())
}

#[derive(Deserialize)]
pub struct RegisterConsole {
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    target_iqn: Option<String>,
    password: String,
}

/// The client a request from inside a booted system belongs to. Trusted only
/// from the address holding the live iSCSI session on the client's own target,
/// or the connection to its NVMe export.
pub(super) async fn booted_client(
    state: &AppState,
    client_id: Option<&str>,
    target_iqn: Option<&str>,
    peer: IpAddr,
) -> Result<Client, ApiError> {
    let client = resolve_report_client(state, client_id, target_iqn)
        .await
        .map_err(|(status, body)| error(status, "client_not_resolved", &body.0.error))?;
    let target_iqn = client.target_iqn.clone().ok_or_else(|| {
        error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "client has no active iSCSI target",
        )
    })?;
    if !verify_report_session(state, &client, &target_iqn, peer).await {
        return Err(error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "no active iSCSI session or NVMe connection for this client from the requesting address",
        ));
    }
    Ok(client)
}

/// `POST /api/pxe/remote-console/register`: a booted client records the
/// password its screen server accepts.
///
/// The response names the only address the console may accept connections
/// from: the boot server address the admin relay binds.
pub async fn register(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(request): Json<RegisterConsole>,
) -> Result<Json<Value>, ApiError> {
    remote_console::validate_password(&request.password).map_err(|validation| {
        error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            &validation.to_string(),
        )
    })?;
    let client = booted_client(
        &state,
        request.client_id.as_deref(),
        request.target_iqn.as_deref(),
        peer.ip(),
    )
    .await?;
    let allowed_host = boot_server(&state).await?;
    remote_console::register(
        &state.db_pool,
        client.id.as_ref(),
        &request.password,
        &normalize(peer.ip()).to_string(),
    )
    .await
    .map_err(|failure| internal("Failed to register the client console", failure))?;
    tracing::info!(client_id = %client.id.as_ref(), "client console registered");
    Ok(Json(json!({
        "allowed_host": allowed_host.to_string(),
        "port": crate::api::vnc_relay::CONSOLE_PORT,
    })))
}

pub(super) fn normalize(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(address),
        other => other,
    }
}

/// A client's console target and password, when its registration still
/// belongs to the client's current address.
async fn console_target(state: &AppState, id: &str) -> Result<(Client, String), ApiError> {
    let client = state
        .application
        .clients
        .get_by_string(id)
        .await
        .map_err(|failure| internal("Failed to load the client", failure))?
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "not_found", "Client not found"))?;
    let (password, registered_ip) = remote_console::registration(&state.db_pool, id)
        .await
        .map_err(|failure| internal("Failed to load the client console", failure))?
        .ok_or_else(|| {
            error(
                StatusCode::CONFLICT,
                "state_conflict",
                "This client has not registered a console. Boot it into an image that has Diskless Client.",
            )
        })?;
    if registered_ip != client.ip.to_string() {
        return Err(error(
            StatusCode::CONFLICT,
            "state_conflict",
            "The client's address changed since its console registered; reboot the client",
        ));
    }
    Ok((client, password))
}

/// `GET /api/remote-consoles`: every console an administrator could open now.
///
/// A client in WinPE is listed with its installation session instead of the
/// registration its installed Windows left behind. No password is included.
pub async fn list(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> Result<Json<Value>, ApiError> {
    admin(&claims)?;
    // An expired session must not hide the client's own console.
    let mut sessions = InstallationRepository::new(state.db_pool.clone())
        .running_windows_sessions()
        .await
        .map_err(|failure| internal("Failed to list WinPE consoles", failure))?;
    sessions.retain(winpe_console_active);
    let registered = remote_console::registered_clients(&state.db_pool)
        .await
        .map_err(|failure| internal("Failed to list client consoles", failure))?;
    let mut consoles: Vec<Value> = sessions
        .iter()
        .map(|session| {
            json!({"client_id": session.client_id, "kind": "winpe", "session_id": session.id})
        })
        .collect();
    consoles.extend(
        registered
            .iter()
            .filter(|id| !sessions.iter().any(|session| &session.client_id == *id))
            .map(|id| json!({"client_id": id, "kind": "client", "session_id": null})),
    );
    Ok(Json(json!(consoles)))
}

/// `GET /api/clients/{id}/console`: the registered password for the browser
/// viewer. Never cached.
pub async fn credentials(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    admin(&claims)?;
    let (_, password) = console_target(&state, &id).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"password": password})),
    ))
}

/// `GET /ws/client-console/{id}`: relay the browser to the client's console.
///
/// The relay closes when the admin session ends or the client registers a
/// different console (for example after a reboot).
pub async fn socket(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    admin(&claims)?;
    let (client, password) = console_target(&state, &id).await?;
    let source = boot_server(&state).await?;
    let target = SocketAddr::new(client.ip, crate::api::vnc_relay::CONSOLE_PORT);
    let tcp = time::timeout(
        Duration::from_secs(3),
        crate::api::vnc_relay::connect_console(source, target),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .ok_or_else(|| {
        error(
            StatusCode::BAD_GATEWAY,
            "upstream_unavailable",
            "The client did not accept the console connection; check that it is online",
        )
    })?;
    Ok(ws
        .protocols(["diskless-auth"])
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |socket| async move {
            let validate = async {
                let mut interval = time::interval(Duration::from_secs(5));
                loop {
                    interval.tick().await;
                    let admin_valid = crate::auth::validate_session(&state.db_pool, &claims)
                        .await
                        .is_ok_and(|claims| claims.is_admin());
                    let same_console = console_target(&state, &id).await.is_ok_and(
                        |(current, current_password)| {
                            current.ip == client.ip && current_password == password
                        },
                    );
                    if !admin_valid || !same_console {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = crate::api::vnc_relay::relay_console(socket, tcp) => {}
                _ = validate => {}
            }
        }))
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
        for (id, mac, ip) in [
            ("booted", "00:11:22:33:44:01", "192.0.2.1"),
            ("winpe", "00:11:22:33:44:02", "192.0.2.2"),
            ("expired", "00:11:22:33:44:03", "192.0.2.3"),
            ("moved", "00:11:22:33:44:04", "192.0.2.4"),
        ] {
            sqlx::query("INSERT INTO clients (id, name, mac, ip, master, keep_writeback, use_game_disk, enabled, created_at, updated_at) VALUES (?, ?, ?, ?, 'pool/master', 0, 0, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
                .bind(id).bind(id).bind(mac).bind(ip)
                .execute(&pool).await.unwrap();
            let registered = if id == "moved" { "192.0.2.99" } else { ip };
            remote_console::register(&pool, id, "Abcd1234", registered)
                .await
                .unwrap();
        }
        for (client, deadline) in [
            ("winpe", "2999-01-01T00:00:00Z"),
            ("expired", "2020-01-01T00:00:00Z"),
        ] {
            sqlx::query("INSERT INTO installation_sessions (id, client_id, kind, recipe, source_ip, firmware, state, phase_deadline, created_at, updated_at) VALUES (?, ?, 'factory', 'windows', '192.0.2.2', 'uefi', 'installing', ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
                .bind(format!("session-{client}")).bind(client).bind(deadline)
                .execute(&pool).await.unwrap();
        }
        AppState::for_tests(pool)
    }

    #[tokio::test]
    async fn the_list_names_only_consoles_that_can_be_opened_and_no_password() {
        let Json(consoles) = list(State(state().await), claims("admin")).await.unwrap();
        let mut found: Vec<_> = consoles
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["client_id"].as_str().unwrap(),
                    entry["kind"].as_str().unwrap(),
                    entry["session_id"].as_str(),
                )
            })
            .collect();
        found.sort_unstable();
        assert_eq!(
            found,
            [
                ("booted", "client", None),
                ("expired", "client", None),
                ("winpe", "winpe", Some("session-winpe")),
            ]
        );
        assert!(!consoles.to_string().contains("Abcd1234"));
    }

    #[tokio::test]
    async fn the_list_requires_an_administrator() {
        let (status, _) = list(State(state().await), claims("user"))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}
