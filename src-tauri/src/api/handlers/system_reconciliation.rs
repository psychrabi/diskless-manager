use crate::api::error::{api_error, ApiResult};
use axum::{extract::State, http::StatusCode, Json};
use serde_json::Value;

use crate::{
    core::system_reconciliation::{inspect_system_reconciliation, SystemReconciliationSummary},
    state::AppState,
};

/// Inspect storage and DHCP state without changing infrastructure.
///
/// GET /api/system/reconciliation
pub async fn inspect_system_reconciliation_handler(
    State(state): State<AppState>,
) -> ApiResult<Json<SystemReconciliationSummary>> {
    inspect_system_reconciliation(&state)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::error!(error = %error, "system reconciliation inspection failed");

            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
                Value::Null,
            )
        })
}
