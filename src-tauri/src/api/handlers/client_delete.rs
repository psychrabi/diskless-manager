use crate::persistence::repositories::client;
use axum::{
    extract::{Path, State},
    http::StatusCode,
};

use crate::state::AppState;

/// Remove owned storage before deleting metadata; retain the client on cleanup failure.
pub async fn delete_client(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<(), StatusCode> {
    let _client_guard = state.client_mutations.lock_client(&id).await;

    if crate::application::client_storage_reservations::has_storage_reservation(&state.db_pool, &id)
        .await
        .map_err(|error| {
            tracing::error!(client_id = %id, %error, "failed to check client storage reservation");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
    {
        return Err(StatusCode::CONFLICT);
    }

    let recovering: i64 = client::pending_reset_count(&state.db_pool, &id)
        .await
        .map_err(|error| {
            tracing::error!(client_id = %id, %error, "failed to check pending client recovery");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    if recovering != 0 {
        return Err(StatusCode::CONFLICT);
    }

    tracing::info!(client_id = %id, "deleting client");

    let client = state
        .application
        .clients
        .get_by_string(&id)
        .await
        .map_err(|error| {
            tracing::error!(client_id = %id, %error, "failed to load client for deletion");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;

    let settings = state.settings.read().await.clone();

    // Enrolled pool clients have no storage yet; provisioned clients must be cleaned successfully.
    let has_storage = client.target_iqn.is_some()
        || client.block_store.is_some()
        || client.writeback.is_some()
        || client.block_device.is_some()
        || client.snapshot.is_some();
    if has_storage {
        let storage = crate::application::client_storage_mapping::storage_from_client(&state.config, &settings, &client)
            .await
            .map_err(|error| {
                tracing::error!(client_id = %id, %error, "could not reconstruct client storage during deletion");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
        state.application.storage.destroy_client_storage(&storage).map_err(|error| {
            tracing::error!(client_id = %id, %error, "failed to remove client storage; retaining client record");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    }

    let client_id = client.id.to_string();
    if has_storage || client.use_game_disk || !client.game_disks.is_empty() {
        state
            .application
            .storage
            .destroy_client_game_clones(&client_id, client.target_iqn.as_deref())
            .map_err(|error| {
                tracing::error!(client_id = %id, %error, "failed to remove client game clones; retaining client record");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
    }

    crate::infrastructure::dhcp::remove_client_ipxe_menu(&state.settings.read().await.clone(), client.mac.as_str())
        .await
        .map_err(|error| {
            tracing::error!(client_id = %id, %error, "failed to remove boot menu; retaining client record");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    state
        .application
        .clients
        .delete(&client.id)
        .await
        .map_err(|error| {
            tracing::error!(client_id = %id, %error, "database deletion failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    if let Err(error) = state.refresh_client_ips().await {
        tracing::warn!(%error, "failed to refresh client IP cache after deletion");
    }

    super::clients::refresh_dhcp(&state, &settings, "deleting client").await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn migrated_state() -> AppState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        AppState::for_tests(pool)
    }

    #[tokio::test]
    async fn deleting_an_unknown_client_is_not_found() {
        let state = migrated_state().await;

        let result = delete_client(State(state), Path("missing".into())).await;

        assert_eq!(result, Err(StatusCode::NOT_FOUND));
    }

    #[tokio::test]
    async fn a_failed_client_lookup_is_a_server_error_not_a_missing_client() {
        let state = migrated_state().await;
        sqlx::query("DROP TABLE clients")
            .execute(&state.db_pool)
            .await
            .unwrap();

        let result = delete_client(State(state), Path("any".into())).await;

        assert_eq!(result, Err(StatusCode::INTERNAL_SERVER_ERROR));
    }
}
