//! `/api/network-cards`: network cards kept from adapted Windows images.
use crate::{
    api::error::{api_error, require_admin, ApiResult},
    application::saved_network_cards::{self, SaveCardsRequest, SavedNetworkCard},
    state::AppState,
    types::Claims,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use serde_json::{json, Value};

fn failure(status: StatusCode, action: &str, error: anyhow::Error) -> (StatusCode, Json<Value>) {
    let message = format!("{error:#}");
    tracing::error!("{action} failed: {message}");
    let shown = if status.is_server_error() {
        format!("{action} failed")
    } else {
        message
    };
    api_error(status, shown, Value::Null)
}

pub async fn list(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<Vec<SavedNetworkCard>>> {
    require_admin(&claims)?;
    saved_network_cards::list(&state.db_pool)
        .await
        .map(Json)
        .map_err(|error| {
            failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Listing saved network cards",
                error,
            )
        })
}

/// Save the cards of an image snapshot. The work finishes, and removes its
/// temporary clone, even if the caller stops waiting.
pub async fn save(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<SaveCardsRequest>,
) -> ApiResult<Json<Value>> {
    require_admin(&claims)?;
    let saved =
        tokio::spawn(async move { saved_network_cards::save_from_snapshot(&state, request).await })
            .await
            .map_err(|error| {
                failure(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Saving network cards",
                    error.into(),
                )
            })?;
    saved
        .map(|cards| Json(json!({ "cards": cards })))
        .map_err(|error| failure(StatusCode::CONFLICT, "Saving network cards", error))
}

pub async fn remove(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    require_admin(&claims)?;
    match saved_network_cards::remove(&state.db_pool, id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(api_error(
            StatusCode::NOT_FOUND,
            "The saved network card no longer exists",
            Value::Null,
        )),
        Err(error) => Err(failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Removing the saved network card",
            error,
        )),
    }
}
