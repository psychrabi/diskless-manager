use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::Value;

use crate::{
    api::error::{api_error, ApiResult},
    state::AppState,
};

/// Rotate a client's iSCSI CHAP secret without rebuilding storage.
///
/// The response returns the new secret once: this is the admin-only
/// credential rotation exception to secret redaction.
pub async fn rotate_client_chap(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if !state
        .settings
        .read()
        .await
        .client_features
        .enable_chap_authentication
    {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "CHAP authentication is disabled in System Settings",
            Value::Null,
        ));
    }
    let _client_guard = state.client_mutations.lock_client(&id).await;
    let reserved =
        crate::application::client_storage_reservations::has_storage_reservation(&state.db_pool, &id)
            .await
            .map_err(|error| {
                tracing::error!(client_id = %id, error = %format_args!("{error:#}"), "failed to check client storage reservation");
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to check client storage reservation",
                    Value::Null,
                )
            })?;
    if reserved {
        return Err(api_error(
            StatusCode::CONFLICT,
            "Client storage is reserved by an installer session or hardware profile",
            Value::Null,
        ));
    }

    let (client, credentials) = state
        .application
        .clients
        .rotate_chap(&id)
        .await
        .map_err(|error| {
            tracing::error!(client_id = %id, error = %format_args!("{error:#}"), "failed to rotate CHAP credentials");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to rotate CHAP credentials",
                Value::Null,
            )
        })?
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                format!("Client not found: {id}"),
                Value::Null,
            )
        })?;

    if let Some(target_iqn) = client
        .target_iqn
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        state
            .application
            .storage
            .set_target_chap(target_iqn, Some(&credentials))
            .map_err(|error| {
                // The new credentials are already stored; the target keeps
                // the old ones until this is retried or the client boots.
                tracing::error!(client_id = %id, %target_iqn, error = %format_args!("{error:#}"), "failed to apply rotated CHAP secret to the target");
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to apply CHAP secret",
                    Value::Null,
                )
            })?;
    }

    tracing::info!(
        client_id = %id,
        user = %credentials.username,
        "rotated iSCSI CHAP secret"
    );

    Ok(Json(serde_json::json!({
        "message": format!("CHAP secret rotated for '{}'", client.name),
        "username": credentials.username,
        "password": credentials.password,
        "chap_enabled": true,
    })))
}

#[cfg(test)]
mod tests {
    use super::rotate_client_chap;
    use crate::state::AppState;
    use axum::{
        extract::{Path, State},
        http::StatusCode,
    };

    async fn state(chap_enabled: bool) -> AppState {
        let state = AppState::for_tests(crate::test_support::migrated_memory_pool().await);
        state
            .settings
            .write()
            .await
            .client_features
            .enable_chap_authentication = chap_enabled;
        state
    }

    #[tokio::test]
    async fn rotation_is_refused_while_chap_is_disabled() {
        let (status, body) = rotate_client_chap(State(state(false).await), Path("pc001".into()))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body.0["code"], "forbidden");
    }

    #[tokio::test]
    async fn rotating_an_unknown_client_is_not_found() {
        let (status, body) = rotate_client_chap(State(state(true).await), Path("missing".into()))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.0["code"], "not_found");
        assert!(body.0["message"].as_str().unwrap().contains("missing"));
    }
}
