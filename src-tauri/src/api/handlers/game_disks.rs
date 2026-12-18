//! Versioned game disks.
//!
//! One client at a time is the update machine of a game disk: it gets a
//! writable working copy that survives reboots. Saving publishes that copy as
//! a new version, which every other client picks up at its next boot.

use axum::{
    extract::{Extension, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{api::error::api_error, state::AppState, types::Claims};

type ApiError = (StatusCode, Json<Value>);
type ApiResult = Result<Json<Value>, ApiError>;

const MAX_LABEL_CHARS: usize = 64;

fn require_admin(claims: &Claims) -> Result<(), ApiError> {
    if claims.is_admin() {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::FORBIDDEN,
            "Administrator access required",
            json!({}),
        ))
    }
}

fn conflict(message: impl Into<String>) -> ApiError {
    api_error(StatusCode::CONFLICT, message, json!({}))
}

fn storage_failure(action: &'static str) -> impl Fn(anyhow::Error) -> ApiError {
    move |error| {
        tracing::error!(error = %format!("{error:#}"), action, "game disk operation failed");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not {action}: {error:#}"),
            json!({}),
        )
    }
}

/// Runs blocking storage work off the async workers.
async fn blocking<T: Send + 'static>(
    action: &'static str,
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
        .map_err(storage_failure(action))
}

async fn ensure_game_master(state: &AppState, dataset: &str) -> Result<(), ApiError> {
    let storage = state.application.storage.clone();
    let masters = blocking("list game disks", move || storage.discover_game_masters()).await?;
    if masters.iter().any(|master| master.dataset == dataset) {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::NOT_FOUND,
            "Game disk not found",
            json!({}),
        ))
    }
}

async fn load_client(state: &AppState, id: &str) -> Result<crate::domain::Client, ApiError> {
    state
        .application
        .clients
        .get_by_string(id)
        .await
        .map_err(|error| {
            tracing::error!(client_id = %id, %error, "failed to load client for game disk update");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load client",
                json!({}),
            )
        })?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "Client not found", json!({})))
}

/// Replacing or publishing a game clone under a connected client corrupts it.
fn ensure_client_offline(client: &crate::domain::Client) -> Result<(), ApiError> {
    let connected = crate::infrastructure::iscsi::target_has_active_sessions(
        client.target_iqn.as_deref().unwrap_or_default(),
    )
    .map_err(storage_failure("check the client's iSCSI sessions"))?;
    if connected {
        return Err(conflict(format!(
            "Client '{}' is still running; shut it down first",
            client.name
        )));
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct StartUpdateRequest {
    pub dataset: String,
    pub client_id: String,
}

pub async fn start_game_disk_update(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<StartUpdateRequest>,
) -> ApiResult {
    require_admin(&claims)?;
    ensure_game_master(&state, &request.dataset).await?;
    let _disk_guard = state
        .client_mutations
        .lock_resource(&format!("game-disk:{}", request.dataset))
        .await;
    let _client_guard = state.client_mutations.lock_client(&request.client_id).await;
    let client = load_client(&state, &request.client_id).await?;

    let storage = state.application.storage.clone();
    let discovered: Vec<String> =
        blocking("list game disks", move || storage.discover_game_masters())
            .await?
            .into_iter()
            .map(|master| master.dataset)
            .collect();
    let selected = crate::core::reconciliation::resolved_game_selection(
        &state.db_pool,
        &request.client_id,
        client.use_game_disk,
        &discovered,
    )
    .await
    .map_err(storage_failure("read the client's game disks"))?;
    if !selected.contains(&request.dataset) {
        return Err(conflict(format!(
            "Client '{}' does not use this game disk; attach it to the client first",
            client.name
        )));
    }
    ensure_client_offline(&client)?;

    let storage = state.application.storage.clone();
    let (dataset, client_id, target) = (
        request.dataset.clone(),
        request.client_id.clone(),
        client.target_iqn.clone(),
    );
    blocking("start the game disk update", move || {
        storage.start_game_update(&client_id, target.as_deref(), &dataset)
    })
    .await?;
    tracing::info!(dataset = %request.dataset, client = %client.name, "game disk update session opened");
    Ok(Json(json!({ "update_client_id": request.client_id })))
}

/// Finds the open session of `dataset` and returns its client, locked.
async fn locked_update_client(
    state: &AppState,
    dataset: &str,
) -> Result<(crate::domain::Client, crate::state::ClientMutationGuard), ApiError> {
    let storage = state.application.storage.clone();
    let master = dataset.to_string();
    let open = blocking("read the game disk update session", move || {
        Ok(storage
            .list_game_clones()?
            .into_iter()
            .find(|clone| clone.update_session && clone.master_dataset == master))
    })
    .await?
    .ok_or_else(|| conflict("This game disk has no open update session"))?;
    let guard = state.client_mutations.lock_client(&open.client_id).await;
    let client = load_client(state, &open.client_id).await?;
    ensure_client_offline(&client)?;
    Ok((client, guard))
}

#[derive(Deserialize)]
pub struct SaveUpdateRequest {
    pub dataset: String,
    #[serde(default)]
    pub label: String,
}

pub async fn save_game_disk_update(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<SaveUpdateRequest>,
) -> ApiResult {
    require_admin(&claims)?;
    let label = request.label.trim().to_string();
    let label = if label.is_empty() {
        "Update".to_string()
    } else {
        label
    };
    if label.chars().count() > MAX_LABEL_CHARS || label.chars().any(char::is_control) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("The version label must be at most {MAX_LABEL_CHARS} printable characters"),
            json!({}),
        ));
    }
    ensure_game_master(&state, &request.dataset).await?;
    let _disk_guard = state
        .client_mutations
        .lock_resource(&format!("game-disk:{}", request.dataset))
        .await;
    let (client, _client_guard) = locked_update_client(&state, &request.dataset).await?;

    let storage = state.application.storage.clone();
    let (dataset, target) = (request.dataset.clone(), client.target_iqn.clone());
    let timestamp = chrono::Utc::now().timestamp();
    let snapshot = blocking("save the game disk update", move || {
        storage.save_game_update(target.as_deref(), &dataset, &label, timestamp)
    })
    .await?;
    tracing::info!(dataset = %request.dataset, version = %snapshot, "game disk version published");
    Ok(Json(json!({ "snapshot": snapshot })))
}

#[derive(Deserialize)]
pub struct GameDiskRequest {
    pub dataset: String,
}

pub async fn discard_game_disk_update(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<GameDiskRequest>,
) -> ApiResult {
    require_admin(&claims)?;
    ensure_game_master(&state, &request.dataset).await?;
    let _disk_guard = state
        .client_mutations
        .lock_resource(&format!("game-disk:{}", request.dataset))
        .await;
    let (client, _client_guard) = locked_update_client(&state, &request.dataset).await?;

    let storage = state.application.storage.clone();
    let (dataset, target) = (request.dataset.clone(), client.target_iqn.clone());
    blocking("discard the game disk update", move || {
        storage.discard_game_update(target.as_deref(), &dataset)
    })
    .await?;
    tracing::info!(dataset = %request.dataset, "game disk update session discarded");
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
pub struct ActivateVersionRequest {
    pub dataset: String,
    pub snapshot: String,
}

pub async fn activate_game_disk_version(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<ActivateVersionRequest>,
) -> ApiResult {
    require_admin(&claims)?;
    ensure_game_master(&state, &request.dataset).await?;
    let _disk_guard = state
        .client_mutations
        .lock_resource(&format!("game-disk:{}", request.dataset))
        .await;
    let storage = state.application.storage.clone();
    let (dataset, snapshot) = (request.dataset.clone(), request.snapshot.clone());
    let known = blocking("list game disk versions", move || {
        Ok(storage
            .list_game_versions(&dataset)?
            .iter()
            .any(|version| version.snapshot == snapshot))
    })
    .await?;
    if !known {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "Game disk version not found",
            json!({}),
        ));
    }
    let storage = state.application.storage.clone();
    let (dataset, snapshot) = (request.dataset.clone(), request.snapshot.clone());
    blocking("activate the game disk version", move || {
        storage.activate_game_version(&dataset, &snapshot)
    })
    .await?;
    tracing::info!(dataset = %request.dataset, version = %request.snapshot, "game disk version activated");
    Ok(Json(json!({})))
}
