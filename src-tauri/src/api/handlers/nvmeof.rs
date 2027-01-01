use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    api::error::{api_error, ApiResult},
    application::nvmeof_boot_service::NvmeOfClientNotFound,
    domain::ClientId,
    state::AppState,
};

#[derive(Debug, Deserialize)]
pub struct PrepareNvmeOfBootRequest {
    pub server_ip: String,
}

type NvmeOfApiError = (StatusCode, Json<Value>);

fn bad_request(message: impl Into<String>) -> NvmeOfApiError {
    api_error(StatusCode::BAD_REQUEST, message, Value::Null)
}

/// Map a service failure: a missing client is 404, a database failure is a
/// logged 500 without its details, and anything else (disabled client,
/// active Super session, missing block device, configfs refusal) is 409.
fn service_error(error: anyhow::Error) -> NvmeOfApiError {
    if error
        .chain()
        .any(|cause| cause.is::<NvmeOfClientNotFound>())
    {
        return api_error(StatusCode::NOT_FOUND, error.to_string(), Value::Null);
    }
    if error.chain().any(|cause| cause.is::<sqlx::Error>()) {
        tracing::error!(error = %format!("{error:#}"), "NVMe-oF database operation failed");
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "NVMe-oF database operation failed",
            Value::Null,
        );
    }
    tracing::warn!(error = %format!("{error:#}"), "NVMe-oF operation failed");
    api_error(StatusCode::CONFLICT, format!("{error:#}"), Value::Null)
}

fn client_id(value: String) -> Result<ClientId, NvmeOfApiError> {
    ClientId::from_string(value).map_err(|error| bad_request(error.to_string()))
}

async fn require_nvme_enabled(state: &AppState) -> Result<(), NvmeOfApiError> {
    if state
        .settings
        .read()
        .await
        .client_features
        .enable_experimental_nvme_target
    {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::CONFLICT,
            "Experimental NVMe target is disabled in System Settings",
            Value::Null,
        ))
    }
}

/// Drop an offline client's export before its name or address changes: the
/// export is named after the client and open to its address. The next boot
/// exports the disk again. A connected client would lose its disk, so the
/// change is refused. The caller holds the client's mutation lock.
pub(crate) async fn release_for_identity_change(
    state: &AppState,
    id: &str,
    current: (&str, &str),
    name: Option<&str>,
    ip: Option<&str>,
) -> ApiResult<()> {
    if name.map_or(true, |name| name == current.0) && ip.map_or(true, |ip| ip == current.1) {
        return Ok(());
    }
    let id = client_id(id.to_owned())?;
    if state
        .application
        .nvmeof_boot
        .release_offline(&id)
        .await
        .map_err(service_error)?
    {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::CONFLICT,
            "The client is connected to its NVMe disk; shut it down and retry in two minutes",
            Value::Null,
        ))
    }
}

/// POST /api/clients/{id}/nvmeof/prepare
///
/// Creates an experimental NVMe/TCP export of the client's existing ZVOL that
/// accepts only this client's host ID and address, and returns the NQN, boot URI and iPXE boot fragment.
pub async fn prepare_nvmeof_boot(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<PrepareNvmeOfBootRequest>,
) -> ApiResult<Json<crate::application::NvmeOfBootPreparation>> {
    require_nvme_enabled(&state).await?;
    let _client_guard = state.client_mutations.lock_client(&id).await;
    let id = client_id(id)?;
    let server_ip = request.server_ip.trim();
    if server_ip.is_empty() {
        return Err(bad_request("server_ip cannot be empty"));
    }

    state
        .application
        .nvmeof_boot
        .prepare(&id, server_ip)
        .await
        .map(Json)
        .map_err(service_error)
}

/// GET /api/clients/{id}/nvmeof
pub async fn inspect_nvmeof_boot(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<crate::application::nvmeof_boot_service::NvmeOfClientStatus>> {
    require_nvme_enabled(&state).await?;
    let id = client_id(id)?;
    state
        .application
        .nvmeof_boot
        .inspect(&id)
        .await
        .map(Json)
        .map_err(service_error)
}

/// DELETE /api/clients/{id}/nvmeof
///
/// Removes only the experimental NVMe/TCP export. The ZVOL and normal iSCSI
/// target remain untouched.
pub async fn remove_nvmeof_boot(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    // Share the per-client lock with prepare so an export is never removed
    // while another request is still building it.
    let _client_guard = state.client_mutations.lock_client(&id).await;
    let id = client_id(id)?;
    state
        .application
        .nvmeof_boot
        .remove(&id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(service_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn state(nvme_enabled: bool) -> AppState {
        let state = AppState::for_tests(crate::test_support::migrated_memory_pool().await);
        state
            .settings
            .write()
            .await
            .client_features
            .enable_experimental_nvme_target = nvme_enabled;
        state
    }

    fn status<T>(result: ApiResult<T>) -> StatusCode {
        result.err().expect("request must fail").0
    }

    #[tokio::test]
    async fn requests_report_invalid_input_disabled_feature_and_missing_clients_distinctly() {
        let disabled = state(false).await;
        assert_eq!(
            status(inspect_nvmeof_boot(State(disabled), Path("pc".into())).await),
            StatusCode::CONFLICT
        );

        let enabled = state(true).await;
        let prepare = |server_ip: &str| PrepareNvmeOfBootRequest {
            server_ip: server_ip.into(),
        };
        assert_eq!(
            status(
                prepare_nvmeof_boot(
                    State(enabled.clone()),
                    Path("pc".into()),
                    Json(prepare(" "))
                )
                .await
            ),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(
                prepare_nvmeof_boot(
                    State(enabled.clone()),
                    Path("missing".into()),
                    Json(prepare("192.0.2.1"))
                )
                .await
            ),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(inspect_nvmeof_boot(State(enabled.clone()), Path("missing".into())).await),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(remove_nvmeof_boot(State(enabled), Path("missing".into())).await),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn removal_waits_for_an_in_flight_mutation_of_the_same_client() {
        let state = state(true).await;
        let guard = state.client_mutations.lock_client("pc").await;

        let removal = tokio::spawn(remove_nvmeof_boot(State(state.clone()), Path("pc".into())));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !removal.is_finished(),
            "removal must wait for the client lock"
        );

        drop(guard);
        assert_eq!(status(removal.await.unwrap()), StatusCode::NOT_FOUND);
    }
}
