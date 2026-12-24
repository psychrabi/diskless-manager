use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    Json,
};
use serde::Serialize;
use serde_json::Value;

use crate::{
    api::error::{api_error, require_admin, ApiResult},
    application::client_hardware::{self, Hardware},
    state::AppState,
    types::Claims,
};

/// Both fields are null until the client has reported during a network boot.
#[derive(Debug, Serialize)]
pub struct ClientHardwareView {
    pub hardware: Option<Hardware>,
    pub reported_at: Option<String>,
}

/// GET /api/clients/{id}/hardware. Administrators only: it has serial numbers.
pub async fn get_client_hardware(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> ApiResult<Json<ClientHardwareView>> {
    require_admin(&claims)?;
    let internal = |error: anyhow::Error| {
        tracing::error!(client_id = %id, error = %format_args!("{error:#}"), "client hardware request failed");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not read the client's hardware",
            Value::Null,
        )
    };
    let known: Option<i64> = sqlx::query_scalar("SELECT 1 FROM clients WHERE id = ?")
        .bind(&id)
        .fetch_optional(&state.db_pool)
        .await
        .map_err(|error| internal(error.into()))?;
    if known.is_none() {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "Client was not found",
            Value::Null,
        ));
    }
    let (hardware, reported_at) = client_hardware::load(&state.db_pool, &id)
        .await
        .map_err(internal)?
        .unzip();
    Ok(Json(ClientHardwareView {
        hardware,
        reported_at,
    }))
}
