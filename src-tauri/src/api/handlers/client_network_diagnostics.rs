use std::net::SocketAddr;
use std::path::PathBuf;

use axum::{
    extract::{rejection::JsonRejection, ConnectInfo, Extension, Path, State},
    http::{header, StatusCode},
    Json,
};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    api::error::{api_error, require_admin, ApiResult},
    domain::{
        network_diagnostics::{NetworkReport, ECHO_COUNT, ECHO_TIMEOUT_MS},
        ClientId,
    },
    persistence::repositories::network_diagnostics,
    state::AppState,
    types::Claims,
};

fn internal(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    tracing::error!(%error, "network diagnostics request failed");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Network diagnostics request failed",
        Value::Null,
    )
}

/// Queue diagnostics for the next PXE request. The client's existing boot
/// assignment and power state are independent of this request.
pub async fn queue(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    require_admin(&claims)?;
    let id = ClientId::from_string(id)
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string(), Value::Null))?;
    let client = state
        .application
        .clients
        .get(&id)
        .await
        .map_err(internal)?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "Client not found", Value::Null))?;
    if !matches!(client.ip, std::net::IpAddr::V4(ip) if !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast())
    {
        return Err(api_error(
            StatusCode::CONFLICT,
            "Network diagnostics requires a registered IPv4 address",
            Value::Null,
        ));
    }
    let root = PathBuf::from(&state.settings.read().await.http.root_dir).join("boot/winpe");
    for asset in ["wimboot", "BCD", "boot.sdi", "boot-network-diagnostics.wim"] {
        match tokio::fs::metadata(root.join(asset)).await {
            Ok(metadata) if metadata.is_file() && metadata.len() > 0 => continue,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(internal(error)),
        }
        return Err(api_error(
            StatusCode::CONFLICT,
            format!("WinPE diagnostics asset is missing or empty: {asset}"),
            Value::Null,
        ));
    }
    let queued = network_diagnostics::queue(
        &state.db_pool,
        id.as_str(),
        &client.ip.to_string(),
        chrono::Utc::now().timestamp(),
    )
    .await
    .map_err(internal)?;
    if !queued {
        return Err(api_error(
            StatusCode::CONFLICT,
            "Network diagnostics is unavailable while the client is disabled, already has an active diagnostics run, or has a pending boot or maintenance operation",
            Value::Null,
        ));
    }
    Ok(StatusCode::ACCEPTED)
}

fn forbidden() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::FORBIDDEN,
        "No active diagnostics boot for this client address",
        Value::Null,
    )
}

/// iPXE injects this run identifier into the WinPE RAM disk.
pub(crate) async fn run_id(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
) -> ApiResult<([(header::HeaderName, &'static str); 1], String)> {
    let id = Uuid::parse_str(&id).map_err(|_| forbidden())?.to_string();
    let allowed = network_diagnostics::authorized(
        &state.db_pool,
        &id,
        &peer.ip().to_canonical().to_string(),
        chrono::Utc::now().timestamp(),
    )
    .await
    .map_err(internal)?;
    if !allowed {
        return Err(forbidden());
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], id))
}

/// WinPE reports its link before probing, so a lost connection leaves a partial result.
pub(crate) async fn report(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    payload: Result<Json<NetworkReport>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let id = Uuid::parse_str(&id).map_err(|_| forbidden())?.to_string();
    let Json(report) = payload.map_err(|error| {
        api_error(
            error.status(),
            "Invalid network diagnostics report",
            Value::Null,
        )
    })?;
    let valid = match &report {
        NetworkReport::Link { link } => {
            !link.adapter.is_empty()
                && link.adapter.chars().count() <= 256
                && !link.adapter.chars().any(char::is_control)
                && link.receive_bps <= 10_000_000_000_000
                && link.transmit_bps <= 10_000_000_000_000
        }
        NetworkReport::Probe { probe } => {
            probe.replies <= ECHO_COUNT
                && probe.average_ms.is_some() == (probe.replies > 0)
                && probe.average_ms.unwrap_or_default() <= ECHO_TIMEOUT_MS
        }
    };
    if !valid {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Invalid network diagnostics measurements",
            Value::Null,
        ));
    }
    let accepted = network_diagnostics::record(
        &state.db_pool,
        &id,
        &peer.ip().to_canonical().to_string(),
        chrono::Utc::now().timestamp(),
        report,
    )
    .await
    .map_err(internal)?;
    if !accepted {
        return Err(forbidden());
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
        Router,
    };
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;

    async fn request(
        app: &Router,
        method: &str,
        path: &str,
        peer: [u8; 4],
        token: &str,
        body: Value,
    ) -> (StatusCode, String) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .extension(ConnectInfo(SocketAddr::from((peer, 12345))))
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 16_384).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn diagnostics_boot_is_one_shot_and_keeps_only_reports_for_its_client() {
        let (state, app, admin, user) = crate::api::security_tests::setup().await;
        let root = tempfile::tempdir().unwrap();
        let winpe = root.path().join("boot/winpe");
        std::fs::create_dir_all(&winpe).unwrap();
        state.settings.write().await.http.root_dir = root.path().to_str().unwrap().into();
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at)
            VALUES ('diag', 'Diagnostics client', '02:00:00:00:00:0e', '192.0.2.14', 'pending', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool).await.unwrap();
        let pxe = crate::api::enroll::enroll_router(state.clone());
        let queue_path = "/api/clients/diag/network-diagnostics-boot";
        let enroll_path = "/enroll/02:00:00:00:00:0e";
        let view_path = "/api/clients/diag/boot-diagnostics";
        let client = [192, 0, 2, 14];
        let other = [192, 0, 2, 15];
        assert_eq!(
            request(&app, "POST", queue_path, other, &user, Value::Null)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(&app, "POST", queue_path, other, &admin, Value::Null)
                .await
                .0,
            StatusCode::CONFLICT
        );
        for file in ["wimboot", "BCD", "boot.sdi", "boot-network-diagnostics.wim"] {
            std::fs::write(winpe.join(file), b"fixture").unwrap();
        }
        assert_eq!(
            request(&app, "POST", queue_path, other, &admin, Value::Null)
                .await
                .0,
            StatusCode::ACCEPTED
        );
        assert_eq!(
            request(&app, "POST", queue_path, other, &admin, Value::Null)
                .await
                .0,
            StatusCode::CONFLICT
        );
        assert!(!request(&pxe, "GET", enroll_path, other, "", Value::Null)
            .await
            .1
            .contains("boot-network-diagnostics.wim"));
        // A Super session that starts after queueing still owns the boot.
        sqlx::query("UPDATE clients SET mode = 'super' WHERE id = 'diag'")
            .execute(&state.db_pool)
            .await
            .unwrap();
        assert!(!request(&pxe, "GET", enroll_path, client, "", Value::Null)
            .await
            .1
            .contains("boot-network-diagnostics.wim"));
        sqlx::query("UPDATE clients SET mode = 'normal' WHERE id = 'diag'")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let (_, script) = request(&pxe, "GET", enroll_path, client, "", Value::Null).await;
        assert!(script.contains("boot-network-diagnostics.wim"));
        assert!(!script.contains("sanboot") && !script.contains("sanhook"));
        assert!(!request(&pxe, "GET", enroll_path, client, "", Value::Null)
            .await
            .1
            .contains("boot-network-diagnostics.wim"));

        let id = script
            .split_once("/boot/network-diagnostics/")
            .unwrap()
            .1
            .split('/')
            .next()
            .unwrap();
        let run_file = format!("/boot/network-diagnostics/{id}/run.txt");
        let report_path = format!("/boot/network-diagnostics/{id}/report");
        assert_eq!(
            request(&pxe, "GET", &run_file, other, "", Value::Null)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(&pxe, "GET", &run_file, client, "", Value::Null).await,
            (StatusCode::OK, id.into())
        );
        let link = json!({"stage":"link","link":{"adapter":"Lab Ethernet","receive_bps":2_500_000_000u64,"transmit_bps":2_500_000_000u64}});
        let probe = json!({"stage":"probe","probe":{"replies":19,"average_ms":2,"receive_errors":1,"transmit_errors":0}});
        assert_eq!(
            request(&pxe, "POST", &report_path, other, "", link.clone())
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(&pxe, "POST", &report_path, client, "", probe.clone())
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(&pxe, "POST", &report_path, client, "", link)
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let (_, body) = request(&app, "GET", view_path, other, &admin, Value::Null).await;
        let view: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["network_diagnostics"]["status"], "testing");
        assert_eq!(
            view["network_diagnostics"]["link"]["adapter"],
            "Lab Ethernet"
        );
        assert!(view["network_diagnostics"]["probe"].is_null());
        assert_eq!(
            request(&pxe, "POST", &report_path, client, "", probe.clone())
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            request(&pxe, "POST", &report_path, client, "", probe)
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        let (_, body) = request(&app, "GET", view_path, other, &admin, Value::Null).await;
        let view: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["network_diagnostics"]["status"], "complete");
        assert_eq!(view["network_diagnostics"]["probe"]["replies"], 19);
        assert!(!body.contains(id));
        assert_eq!(view["assigned_image"], "pending");
        assert_eq!(
            request(&app, "POST", queue_path, other, &admin, Value::Null)
                .await
                .0,
            StatusCode::ACCEPTED
        );
        sqlx::query("UPDATE network_diagnostics_boots SET expires_at = 0 WHERE client_id = 'diag'")
            .execute(&state.db_pool)
            .await
            .unwrap();
        assert!(!request(&pxe, "GET", enroll_path, client, "", Value::Null)
            .await
            .1
            .contains("boot-network-diagnostics.wim"));
        let (_, body) = request(&app, "GET", view_path, other, &admin, Value::Null).await;
        let view: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["network_diagnostics"]["status"], "expired");
    }
}
