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

    // Checked before any storage is destroyed: these rows block the final
    // database delete, which would otherwise fail after the disks are gone.
    if let Some(blocker) = client::deletion_blocker(&state.db_pool, &id)
        .await
        .map_err(|error| {
            tracing::error!(client_id = %id, %error, "failed to check client deletion blockers");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
    {
        tracing::warn!(client_id = %id, blocker, "client deletion refused");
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
        // The recorded disk is about to be destroyed; never take one that
        // another client also uses.
        if client::ClientRepository::new(state.db_pool.clone())
            .has_other_storage_owner(&client)
            .await
            .map_err(|error| {
                tracing::error!(client_id = %id, %error, "failed to check client storage ownership");
                StatusCode::INTERNAL_SERVER_ERROR
            })?
        {
            tracing::warn!(client_id = %id, "client deletion refused: storage is shared with another client");
            return Err(StatusCode::CONFLICT);
        }
        // Closes the NVMe port for this client too; refused while it runs.
        if !state
            .application
            .nvmeof_boot
            .release_offline(&client.id)
            .await
            .map_err(|error| {
                tracing::error!(client_id = %id, error = %format_args!("{error:#}"), "failed to release the NVMe export; retaining client record");
                StatusCode::INTERNAL_SERVER_ERROR
            })?
        {
            tracing::warn!(client_id = %id, "client deletion refused: connected to its NVMe disk");
            return Err(StatusCode::CONFLICT);
        }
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

    // Only now can the target be empty: both steps above detach LUNs from it.
    if let Some(target_iqn) = client.target_iqn.as_deref() {
        state
            .application
            .storage
            .remove_empty_client_target(target_iqn)
            .map_err(|error| {
                tracing::error!(client_id = %id, error = %format_args!("{error:#}"), "failed to remove client iSCSI target; retaining client record");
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
            tracing::error!(client_id = %id, error = %format_args!("{error:#}"), "database deletion failed");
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
        let pool = crate::test_support::migrated_memory_pool().await;
        AppState::for_tests(pool)
    }

    #[tokio::test]
    async fn deleting_an_unknown_client_is_not_found() {
        let state = migrated_state().await;

        let result = delete_client(State(state), Path("missing".into())).await;

        assert_eq!(result, Err(StatusCode::NOT_FOUND));
    }

    #[tokio::test]
    async fn a_client_owned_by_an_unfinished_workflow_is_refused_before_cleanup() {
        let state = migrated_state().await;
        // No storage columns are set, so this test never reaches the real
        // storage backends even if the guard regresses.
        sqlx::raw_sql(
            "INSERT INTO images (id, name, os_type, size_gb, path, created_at, updated_at)
             VALUES ('image', 'master', 'windows', 20, '/tmp/master', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
             INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at)
             VALUES ('pc', 'PC001', '02:00:00:00:00:01', '192.0.2.10', 'tank/image/windows', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
             INSERT INTO super_sessions (id, client_id, prior_image_id, working_clone, state, created_at, updated_at)
             VALUES ('session', 'pc', 'image', 'tank/super', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
        )
        .execute(&state.db_pool)
        .await
        .unwrap();

        let result = delete_client(State(state.clone()), Path("pc".into())).await;

        assert_eq!(result, Err(StatusCode::CONFLICT));
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clients")
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(remaining, 1);
    }

    #[tokio::test]
    async fn a_client_whose_disk_another_client_uses_is_refused_before_cleanup() {
        let state = migrated_state().await;
        sqlx::raw_sql(
            "INSERT INTO clients (id, name, mac, ip, master, snapshot, writeback, enabled, created_at, updated_at)
             VALUES ('a', 'PC001', '02:00:00:00:00:01', '192.0.2.10', 'tank/image/windows', 'tank/image/windows@r', 'tank/clients/shared', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                    ('b', 'PC002', '02:00:00:00:00:02', '192.0.2.11', 'tank/image/windows', 'tank/image/windows@r', 'tank/clients/shared', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
        )
        .execute(&state.db_pool)
        .await
        .unwrap();

        let result = delete_client(State(state.clone()), Path("a".into())).await;

        assert_eq!(result, Err(StatusCode::CONFLICT));
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clients")
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(remaining, 2);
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
