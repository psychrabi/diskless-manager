use crate::persistence::repositories::{client, image};
use axum::{extract::State, http::StatusCode, Json};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::ws::fetch_metrics;
use crate::metrics::MetricsUpdate;
use crate::state::AppState;

#[derive(Debug, Serialize, Deserialize)]
pub struct ClientOverviewResponse {
    pub total: i64,
    pub online: i64,
    pub offline: i64,
}

pub async fn get_default_image(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    match image::default_image_location(&state.db_pool).await {
        Ok(Some((name, path))) => {
            // Now get ZFS info for this image
            let output = crate::infrastructure::command::run_command_output_no_sudo_async([
                "zfs",
                "get",
                "creation,clones",
                "-o",
                "value",
                "-H",
                &path,
            ])
            .await;

            match output {
                Ok(content) => {
                    let lines: Vec<&str> = content.lines().collect();

                    if lines.len() >= 2 {
                        Ok(Json(json!({
                            "name": name,
                            "creation_date": lines[0],
                            "clones": lines[1]
                        })))
                    } else {
                        Ok(Json(json!({
                            "name": name,
                            "creation_date": null,
                            "clones": null,
                            "message": "Could not retrieve ZFS info"
                        })))
                    }
                }
                Err(error) => {
                    tracing::warn!(dataset = %path, %error, "Default image dataset is not accessible");
                    Ok(Json(json!({
                        "name": name,
                        "creation_date": null,
                        "clones": null,
                        "message": "ZFS dataset not accessible"
                    })))
                }
            }
        }
        Ok(None) => Ok(Json(json!({
            "name": null,
            "creation_date": null,
            "clones": null,
            "message": "No default image set"
        }))),
        Err(error) => {
            tracing::error!(%error, "Failed to read the default image");
            Ok(Json(json!({
                "name": null,
                "creation_date": null,
                "clones": null,
                "message": "Database error"
            })))
        }
    }
}

pub async fn get_client_overview(
    State(state): State<AppState>,
) -> Result<Json<ClientOverviewResponse>, StatusCode> {
    let total = client::count_clients(&state.db_pool).await.unwrap_or(0);

    let online = client::count_online_clients(&state.db_pool)
        .await
        .unwrap_or(0);

    let offline = total - online;

    Ok(Json(ClientOverviewResponse {
        total,
        online,
        offline,
    }))
}

pub async fn get_client_io_metrics(
    State(state): State<AppState>,
) -> Result<Json<MetricsUpdate>, StatusCode> {
    fetch_metrics(&state).await.map(Json).map_err(|error| {
        log::error!("failed to collect dashboard metrics: {error}");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}
