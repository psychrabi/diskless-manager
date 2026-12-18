use crate::api::error::{api_error, ApiResult};
use crate::api::util::spawn_client_locked;
use crate::persistence::repositories::client::{self, PendingClientRecovery};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Serialize;
use serde_json::Value;

use crate::{
    core::reconciliation::{inspect_storage, repair_client_storage, ReconciliationEntry},
    state::AppState,
};

/// Inspect all enabled clients without changing infrastructure.
///
/// GET /api/system/reconciliation/storage
pub async fn inspect_storage_reconciliation(
    State(state): State<AppState>,
) -> ApiResult<Json<crate::core::reconciliation::ReconciliationSummary>> {
    inspect_storage(&state).await.map(Json).map_err(|error| {
        tracing::error!(error = %error, "storage reconciliation inspection failed");

        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            error.to_string(),
            Value::Null,
        )
    })
}

/// Repair one client using the persisted desired storage configuration.
///
/// POST /api/system/reconciliation/storage/{id}
pub async fn repair_storage_reconciliation(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<ReconciliationEntry>> {
    let _client_guard = state.client_mutations.lock_client(&id).await;
    let pending: i64 = client::pending_reset_count(&state.db_pool, &id)
        .await
        .map_err(|error| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
                Value::Null,
            )
        })?;
    if pending != 0 {
        return Err(api_error(
            StatusCode::CONFLICT,
            "Automatic storage recovery is pending",
            Value::Null,
        ));
    }
    repair_client_storage(&state, &id)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::error!(
                client_id = %id,
                error = %error,
                "storage reconciliation repair failed"
            );

            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
                Value::Null,
            )
        })
}

#[derive(Debug, Serialize)]
pub struct PendingClientRecoveriesResponse {
    pub recoveries: Vec<PendingClientRecovery>,
}

/// List interrupted per-client storage recovery journals without exposing their contents.
pub async fn list_pending_client_recoveries(
    State(state): State<AppState>,
) -> ApiResult<Json<PendingClientRecoveriesResponse>> {
    let recoveries = load_pending_client_recoveries(&state.db_pool).await?;
    Ok(Json(PendingClientRecoveriesResponse { recoveries }))
}

async fn load_pending_client_recoveries(
    pool: &sqlx::SqlitePool,
) -> ApiResult<Vec<PendingClientRecovery>> {
    client::pending_client_recoveries(pool)
        .await
        .map_err(|error| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
                Value::Null,
            )
        })
}

/// Retry one interrupted storage recovery after confirming its client is offline.
pub async fn retry_pending_client_recovery(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let recovery_id = id.clone();
    let recovery = spawn_client_locked(
        state.client_mutations.clone(),
        id.clone(),
        None,
        async move {
            crate::application::client_lifecycle::retry_pending_recovery(&state, &recovery_id).await
        },
    );
    match recovery
        .await
        .map(|result| result.and_then(std::convert::identity))
    {
        Ok(Ok(true)) => Ok(StatusCode::NO_CONTENT),
        Ok(Ok(false)) => Err(api_error(
            StatusCode::NOT_FOUND,
            "No pending storage recovery exists for this client",
            Value::Null,
        )),
        Ok(Err(error)) => {
            tracing::error!(client_id = %id, error = %error, "manual client storage recovery failed");
            let status = if error
                .downcast_ref::<crate::application::client_lifecycle::PendingRecoverySafetyError>()
                .is_some()
            {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            Err(api_error(status, error.to_string(), Value::Null))
        }
        Err(error) => Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("manual client storage recovery task failed: {error}"),
            Value::Null,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::load_pending_client_recoveries;
    use crate::api::util::spawn_locked;
    use std::sync::Arc;
    use tokio::sync::{oneshot, Mutex};

    #[tokio::test]
    async fn cancelled_request_keeps_the_mutation_lock_until_recovery_finishes() {
        let lock = Arc::new(Mutex::new(()));
        let (started_tx, started_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let request = spawn_locked(lock.clone(), None, async move {
            let _ = started_tx.send(());
            let _ = finish_rx.await;
        });
        started_rx.await.unwrap();

        drop(request);

        assert!(lock.try_lock().is_err());
        finish_tx.send(()).unwrap();
        let _guard = tokio::time::timeout(std::time::Duration::from_secs(1), lock.lock())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn pending_list_includes_boot_failures_separately_from_storage_recovery() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, created_at, updated_at) VALUES ('client', 'client-one', '02:00:00:00:00:01', '192.0.2.1', 'pool/master', 'now', 'now')")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO client_boot_failures (client_id, failures, last_failed_at, last_error) VALUES ('client', 2, 123, 'PXE target unavailable')")
            .execute(&pool).await.unwrap();

        let recoveries = load_pending_client_recoveries(&pool).await.unwrap();

        assert_eq!(recoveries.len(), 1);
        assert_eq!(recoveries[0].kind, "boot_failure");
        assert_eq!(recoveries[0].failures, 2);
        assert_eq!(
            recoveries[0].last_error.as_deref(),
            Some("PXE target unavailable")
        );
    }

    #[tokio::test]
    async fn storage_repair_during_pending_recovery_is_a_conflict() {
        let state =
            crate::state::AppState::for_tests(crate::test_support::migrated_memory_pool().await);
        sqlx::raw_sql(
            "INSERT INTO clients (id, name, mac, ip, master, created_at, updated_at) VALUES ('pc', 'PC001', '02:00:00:00:00:01', '192.0.2.10', 'tank/img', '', '');
             INSERT INTO client_offline_resets (client_id, fingerprint, operation) VALUES ('pc', '', 'reset');",
        )
        .execute(&state.db_pool)
        .await
        .unwrap();

        let Err((status, _)) = super::repair_storage_reconciliation(
            axum::extract::State(state),
            axum::extract::Path("pc".into()),
        )
        .await
        else {
            panic!("repair must be refused while recovery is pending");
        };

        assert_eq!(status, axum::http::StatusCode::CONFLICT);
    }
}
