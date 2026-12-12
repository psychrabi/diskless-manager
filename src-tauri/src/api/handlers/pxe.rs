use crate::{
    api::error::api_error,
    infrastructure::pxe::{assets, proxy},
    types::Claims,
};
use axum::Extension;
use serde_json::{json, Value};

use crate::infrastructure::pxe::{
    select_drivers, NetworkDriverInjectionPlugin, NetworkDriverSelectorInput, SelectedNetworkDriver,
};
use crate::state::AppState;
use axum::{extract::State, http::StatusCode, Json};
use serde::Deserialize;

async fn plugin_from_state(state: &AppState) -> NetworkDriverInjectionPlugin {
    let settings = state.settings.read().await;
    NetworkDriverInjectionPlugin::new(settings.http.root_dir.clone())
}

#[derive(Debug, Deserialize)]
pub struct SelectNetworkDriversRequest {
    #[serde(flatten)]
    pub selector: NetworkDriverSelectorInput,
}

/// Select the best network-driver packages for a PXE client.
///
/// Matching is deterministic: explicit package IDs win first, followed by
/// PNP device ID, MAC address, and finally driver service name.
pub async fn select_network_drivers(
    State(state): State<AppState>,
    Json(request): Json<SelectNetworkDriversRequest>,
) -> Result<Json<Vec<SelectedNetworkDriver>>, StatusCode> {
    let plugin = plugin_from_state(&state).await;
    let packages = plugin.list().map_err(|error| {
        log::error!("Failed to load network driver catalog: {error}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(Json(select_drivers(&packages, &request.selector)))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum PxeAction {
    InstallLoaders {},
    Cache { id: String },
    Proxy { enabled: bool },
}

type Response = Result<Json<Value>, (StatusCode, Json<Value>)>;

pub async fn proxy_status(Extension(claims): Extension<Claims>) -> Response {
    if !claims.is_admin() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Administrator access required",
            Value::Null,
        ));
    }
    let active = crate::services::is_systemd_service_running("diskless-proxy-dhcp")
        .await
        .map_err(|_| {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Cannot inspect proxy DHCP",
                Value::Null,
            )
        })?;
    let enabled = crate::services::is_boot_unit_enabled("diskless-proxy-dhcp")
        .await
        .map_err(|_| {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Cannot inspect proxy DHCP boot state",
                Value::Null,
            )
        })?;
    Ok(Json(json!({"active":active,"enabled":enabled})))
}

pub async fn manage_pxe(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(action): Json<PxeAction>,
) -> Response {
    if !claims.is_admin() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Administrator access required",
            Value::Null,
        ));
    }
    let invalid = |e: anyhow::Error| api_error(StatusCode::BAD_REQUEST, e.to_string(), Value::Null);
    if let PxeAction::Proxy { enabled } = action {
        let _guard = state.client_mutations.lock().await;
        let settings = state.settings.read().await.clone();
        let config = enabled
            .then(|| crate::proxy_dhcp(&settings))
            .transpose()
            .map_err(invalid)?;
        proxy::set_proxy(config).await.map_err(|e| {
            api_error(
                StatusCode::CONFLICT,
                format!("Proxy DHCP change failed: {e}"),
                Value::Null,
            )
        })?;
        return Ok(Json(json!({"active": enabled})));
    }
    let _guard = state.application.pxe_download.try_lock().map_err(|_| {
        api_error(
            StatusCode::CONFLICT,
            "A PXE download is already running",
            Value::Null,
        )
    })?;
    let settings = state.settings.read().await.clone();
    settings.validate().map_err(invalid)?;
    let failed = |e: anyhow::Error| {
        // HTTP errors may include signed redirect URLs. Expose only the stage.
        if e.downcast_ref::<reqwest::Error>().is_some() {
            api_error(
                StatusCode::BAD_GATEWAY,
                "Download failed. Check the server's HTTPS access and retry.",
                Value::Null,
            )
        } else {
            api_error(
                StatusCode::CONFLICT,
                format!("PXE files could not be published: {e}"),
                Value::Null,
            )
        }
    };
    match action {
        PxeAction::InstallLoaders {} => {
            assets::install_managed_loaders(settings.tftp.root_dir.into())
                .await
                .map_err(failed)?;
            Ok(Json(json!({"directory":assets::LOADER_DIR})))
        }
        PxeAction::Cache { id } => {
            if !assets::known_distribution(&id) {
                return Err(invalid(anyhow::anyhow!("Unknown distribution")));
            }
            let host = settings
                .http
                .server_ip
                .parse::<std::net::Ipv4Addr>()
                .map_err(|_| invalid(anyhow::anyhow!("Save a valid HTTP server address first")))?;
            assets::cache_distribution(settings.http.root_dir.into(), &id)
                .await
                .map_err(failed)?;
            // The managed Apache PXE virtual host always binds port 80.
            Ok(Json(json!({"base":format!("http://{host}/live-cache")})))
        }
        PxeAction::Proxy { .. } => unreachable!(),
    }
}
