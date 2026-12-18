use crate::api::error::{api_error, ApiResult};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::Value;

use crate::{
    core::dhcp_reconciliation::{
        inspect_dhcp, repair_client_dhcp, DhcpReconciliationEntry, DhcpReconciliationSummary,
    },
    state::AppState,
};

/// Inspect enabled clients against the current DHCP configuration.
///
/// GET /api/system/reconciliation/dhcp
pub async fn inspect_dhcp_reconciliation(
    State(state): State<AppState>,
) -> ApiResult<Json<DhcpReconciliationSummary>> {
    inspect_dhcp(&state).await.map(Json).map_err(|error| {
        tracing::error!(error = %error, "DHCP reconciliation inspection failed");

        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            error.to_string(),
            Value::Null,
        )
    })
}

/// Repair one client's DHCP configuration from persisted client data.
///
/// POST /api/system/reconciliation/dhcp/{id}
pub async fn repair_dhcp_reconciliation(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<DhcpReconciliationEntry>> {
    repair_client_dhcp(&state, &id)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::error!(
                client_id = %id,
                error = %error,
                "DHCP reconciliation repair failed"
            );

            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
                Value::Null,
            )
        })
}
