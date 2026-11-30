use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{api::error::api_error, state::AppState, types::Claims};

type ApiError = (StatusCode, Json<Value>);

#[derive(Serialize, sqlx::FromRow)]
pub struct SshSettings {
    username: String,
    password_configured: bool,
}

#[derive(Deserialize)]
pub struct UpdateSshSettings {
    username: String,
    password: Option<String>,
    clear_password: bool,
}

async fn ensure_ready_image(state: &AppState, claims: &Claims, id: &str) -> Result<(), ApiError> {
    if !claims.is_admin() {
        return Err(error(
            StatusCode::FORBIDDEN,
            "Administrator access required",
        ));
    }
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM images WHERE id = ? AND status = 'ready' AND kind <> 'snapshot')",
    )
    .bind(id)
    .fetch_one(&state.db_pool)
    .await
    .map_err(storage_error)?;
    if !exists {
        return Err(error(StatusCode::NOT_FOUND, "Ready image not found"));
    }
    Ok(())
}

pub async fn get(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> Result<Json<Option<SshSettings>>, ApiError> {
    ensure_ready_image(&state, &claims, &id).await?;
    sqlx::query_as(
        "SELECT username, password IS NOT NULL AS password_configured FROM image_ssh_credentials WHERE image_id = ?",
    )
    .bind(id)
    .fetch_optional(&state.db_pool)
    .await
    .map(Json)
    .map_err(storage_error)
}

pub async fn put(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    Json(request): Json<UpdateSshSettings>,
) -> Result<StatusCode, ApiError> {
    ensure_ready_image(&state, &claims, &id).await?;
    let username = request.username.trim();
    if username.is_empty() && request.password.is_none() && request.clear_password {
        sqlx::query("DELETE FROM image_ssh_credentials WHERE image_id = ?")
            .bind(id)
            .execute(&state.db_pool)
            .await
            .map_err(storage_error)?;
        return Ok(StatusCode::NO_CONTENT);
    }
    super::control::power_ssh_user(Some(username))
        .map_err(|message| api_error(StatusCode::BAD_REQUEST, message, Value::Null))?;
    super::control::validate_power_password(request.password.as_deref(), "linux", None)
        .map_err(|(_, Json(error))| api_error(StatusCode::BAD_REQUEST, error.error, Value::Null))?;
    if request.clear_password && request.password.is_some() {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "Choose either replacement or removal of the password",
        ));
    }

    // A password belongs to one username. Changing the user without supplying a new password clears it.
    sqlx::query(
        "INSERT INTO image_ssh_credentials (image_id, username, password) VALUES (?, ?, ?)
         ON CONFLICT(image_id) DO UPDATE SET username = excluded.username,
         password = CASE WHEN ? OR excluded.username <> image_ssh_credentials.username THEN excluded.password
                         ELSE COALESCE(excluded.password, image_ssh_credentials.password) END",
    )
    .bind(id)
    .bind(username)
    .bind(request.password)
    .bind(request.clear_password)
    .execute(&state.db_pool)
    .await
    .map_err(storage_error)?;
    Ok(StatusCode::NO_CONTENT)
}

fn error(status: StatusCode, message: &str) -> ApiError {
    api_error(status, message, Value::Null)
}

fn storage_error(_: sqlx::Error) -> ApiError {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not access image SSH settings",
    )
}
