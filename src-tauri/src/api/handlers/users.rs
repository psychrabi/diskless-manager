//! User management API handlers
use crate::auth::hash_password;
use crate::persistence::repositories::user;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use chrono::Utc;
use log::info;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    api::error::{api_error, ApiResult},
    state::AppState,
    types::{Claims, UserResponse},
};

#[derive(Serialize, Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
    pub role: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UpdateUserRequest {
    pub username: Option<String>,
    pub role: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct UpdateUserPasswordRequest {
    pub password: String,
}

/// Error body in the shared API contract. `details` stays null, as the error
/// middleware previously filled in for these handlers.
fn reply(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<Value>) {
    api_error(status, message, Value::Null)
}

/// Authentication middleware supplies claims checked against the current account.
fn require_admin(claims: &Claims) -> ApiResult<()> {
    if !claims.is_admin() {
        return Err(reply(
            StatusCode::FORBIDDEN,
            "Forbidden: admin role required",
        ));
    }

    Ok(())
}

fn validate_password(password: &str) -> ApiResult<()> {
    if !crate::auth::valid_password(password) {
        return Err(reply(
            StatusCode::BAD_REQUEST,
            "Password must be 8-72 bytes and contain uppercase, lowercase, and a digit",
        ));
    }
    Ok(())
}

/// List all users
pub async fn list_users(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<Vec<UserResponse>>> {
    require_admin(&claims)?;

    let users = user::list(&state.db_pool).await.map_err(|e| {
        reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to fetch users: {}", e),
        )
    })?;

    let response: Vec<UserResponse> = users
        .into_iter()
        .map(|u| UserResponse {
            id: u.id,
            username: u.username,
            role: u.role,
        })
        .collect();

    Ok(Json(response))
}

/// Get a specific user by ID
pub async fn get_user(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(user_id): Path<String>,
) -> ApiResult<Json<UserResponse>> {
    require_admin(&claims)?;

    let user = user::get(&state.db_pool, &user_id)
        .await
        .map_err(|_| reply(StatusCode::NOT_FOUND, "User not found"))?;

    Ok(Json(UserResponse {
        id: user.id,
        username: user.username,
        role: user.role,
    }))
}

/// Create a new user
pub async fn create_user(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<CreateUserRequest>,
) -> ApiResult<(StatusCode, Json<UserResponse>)> {
    require_admin(&claims)?;

    // Validate role
    if request.role != "admin" && request.role != "user" {
        return Err(reply(
            StatusCode::BAD_REQUEST,
            "Invalid role. Must be 'admin' or 'user'",
        ));
    }

    validate_password(&request.password)?;

    // Hash password
    let password_hash = hash_password(&request.password).await.map_err(|e| {
        reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to hash password: {}", e),
        )
    })?;

    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();

    user::insert(
        &state.db_pool,
        &id,
        &request.username,
        &password_hash,
        &request.role,
        &now,
    )
    .await
    .map_err(|e| {
        reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to create user: {}", e),
        )
    })?;

    info!(
        "user created: {} (role: {})",
        request.username, request.role
    );

    Ok((
        StatusCode::CREATED,
        Json(UserResponse {
            id,
            username: request.username,
            role: request.role,
        }),
    ))
}

/// Update user details (username and/or role)
pub async fn update_user(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(user_id): Path<String>,
    Json(request): Json<UpdateUserRequest>,
) -> ApiResult<Json<UserResponse>> {
    require_admin(&claims)?;

    // Fetch current user
    let user = user::get(&state.db_pool, &user_id)
        .await
        .map_err(|_| reply(StatusCode::NOT_FOUND, "User not found"))?;

    let username = request.username.unwrap_or(user.username);
    let role = request.role.unwrap_or(user.role);

    // Validate role
    if role != "admin" && role != "user" {
        return Err(reply(
            StatusCode::BAD_REQUEST,
            "Invalid role. Must be 'admin' or 'user'",
        ));
    }

    let now = Utc::now().to_rfc3339();

    let result = user::update(&state.db_pool, &user_id, &username, &role, &now)
        .await
        .map_err(|e| {
            reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to update user: {}", e),
            )
        })?;
    if result.rows_affected() == 0 {
        return Err(reply(
            StatusCode::CONFLICT,
            "Account changed or removal would leave no administrator",
        ));
    }

    info!("user updated: {} (role: {})", username, role);

    Ok(Json(UserResponse {
        id: user_id,
        username,
        role,
    }))
}

/// Update user password (admin can change any user's password)
pub async fn update_user_password(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(user_id): Path<String>,
    Json(request): Json<UpdateUserPasswordRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    require_admin(&claims)?;

    validate_password(&request.password)?;

    // Hash new password
    let password_hash = hash_password(&request.password).await.map_err(|e| {
        reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to hash password: {}", e),
        )
    })?;

    let now = Utc::now().to_rfc3339();

    let result = user::update_password(&state.db_pool, &user_id, &password_hash, &now)
        .await
        .map_err(|e| {
            reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to update password: {}", e),
            )
        })?;

    if result.rows_affected() == 0 {
        return Err(reply(StatusCode::NOT_FOUND, "User not found"));
    }

    info!("password updated for user id: {}", user_id);

    Ok(Json(serde_json::json!({
        "message": "Password updated successfully"
    })))
}

/// Delete a user
pub async fn delete_user(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(user_id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    require_admin(&claims)?;

    // Prevent deleting yourself
    if claims.sub == user_id {
        return Err(reply(
            StatusCode::BAD_REQUEST,
            "Cannot delete your own account",
        ));
    }

    // Fetch user to get username for logging
    let user = user::get(&state.db_pool, &user_id)
        .await
        .map_err(|_| reply(StatusCode::NOT_FOUND, "User not found"))?;

    let result = user::delete(&state.db_pool, &user_id).await.map_err(|e| {
        reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to delete user: {}", e),
        )
    })?;
    if result.rows_affected() == 0 {
        return Err(reply(
            StatusCode::CONFLICT,
            "Account changed or removal would leave no administrator",
        ));
    }

    info!("user deleted: {}", user.username);

    Ok(Json(serde_json::json!({
        "message": "User deleted successfully"
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn state() -> AppState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        AppState {
            config: crate::config::RuntimeConfig::default(),
            client_mutations: crate::state::ClientMutationLocks::default(),
            settings: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::core::config::Settings::default(),
            )),
            db_pool: pool.clone(),
            config_path: std::path::PathBuf::new(),
            client_ips: std::sync::Arc::new(tokio::sync::RwLock::new(Vec::new())),
            metrics_collector: std::sync::Arc::new(crate::metrics::MetricsCollector::default()),
            ssh_executor: std::sync::Arc::new(crate::ssh_executor::SshExecutor::new()),
            application: std::sync::Arc::new(crate::application::ApplicationServices::new(pool)),
        }
    }

    fn claims(role: &str) -> Claims {
        Claims {
            sub: "caller".into(),
            username: "caller".into(),
            role: role.into(),
            exp: i64::MAX,
            iat: 0,
            session_version: 0,
        }
    }

    #[tokio::test]
    async fn user_errors_use_the_shared_contract_with_their_status_code() {
        let state = state().await;

        let (status, Json(denied)) = list_users(State(state.clone()), Extension(claims("viewer")))
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(denied["code"], "forbidden");
        assert_eq!(denied["message"], "Forbidden: admin role required");
        assert!(denied["operation_id"].as_str().is_some());
        assert_eq!(denied["details"], Value::Null);

        let (status, Json(missing)) = get_user(
            State(state),
            Extension(claims("admin")),
            Path("no-such-user".into()),
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(missing["code"], "not_found");
    }
}
