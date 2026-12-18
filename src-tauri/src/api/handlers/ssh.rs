use axum::{extract::State, http::StatusCode, Extension, Json};
use serde::Deserialize;

use crate::api::error::{api_error, require_admin, ApiResult};
use crate::commands::system::{
    execute_ssh_command as execute_ssh_cmd, get_windows_system_info as get_windows_info,
    test_ssh_connection as test_ssh_conn, SshTestRequest, SshTestResult, WindowsSystemInfo,
};
use crate::state::AppState;
use crate::types::Claims;

/// Report a failed SSH operation with the shared API error contract.
fn ssh_failure(message: String) -> (StatusCode, Json<serde_json::Value>) {
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        message,
        serde_json::json!({}),
    )
}

#[derive(Debug, Deserialize)]
pub struct TestConnectionRequest {
    pub host: String,
    pub username: String,
    pub port: Option<u16>,
    #[serde(default)]
    pub password: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExecuteCommandRequest {
    pub host: String,
    pub username: String,
    pub command: String,
    #[serde(default)]
    pub password: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct GetSystemInfoRequest {
    pub host: String,
    pub username: String,
    #[serde(default)]
    pub password: Option<String>,
}

/// Test SSH connection to a remote host
pub async fn test_ssh_connection(
    State(_state): State<AppState>,
    Json(request): Json<TestConnectionRequest>,
) -> ApiResult<Json<SshTestResult>> {
    let ssh_request = SshTestRequest {
        host: request.host,
        username: request.username,
        port: request.port,
        password: request.password,
    };

    match test_ssh_conn(ssh_request).await {
        Ok(result) => Ok(Json(result)),
        Err(e) => Err(ssh_failure(format!("SSH connection test failed: {}", e))),
    }
}

/// Execute SSH command on a remote host
pub async fn execute_ssh_command(
    State(_state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<ExecuteCommandRequest>,
) -> ApiResult<Json<SshTestResult>> {
    require_admin(&claims)?;
    match execute_ssh_cmd(
        request.host,
        request.username,
        request.password,
        request.command,
    )
    .await
    {
        Ok(result) => Ok(Json(result)),
        Err(e) => Err(ssh_failure(format!("SSH command execution failed: {}", e))),
    }
}

/// Get Windows system information via SSH
pub async fn get_windows_system_info(
    State(_state): State<AppState>,
    Json(request): Json<GetSystemInfoRequest>,
) -> ApiResult<Json<WindowsSystemInfo>> {
    match get_windows_info(request.host, request.username, request.password).await {
        Ok(result) => Ok(Json(result)),
        Err(e) => Err(ssh_failure(format!("Failed to get system info: {}", e))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(role: &str) -> Claims {
        Claims {
            sub: "user".into(),
            username: "user".into(),
            role: role.into(),
            exp: i64::MAX,
            iat: 0,
            session_version: 0,
        }
    }

    #[test]
    fn ssh_failures_use_the_shared_structured_contract() {
        let (status, Json(payload)) = ssh_failure("SSH unavailable".to_string());

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(payload["code"], "internal_error");
        assert_eq!(payload["message"], "SSH unavailable");
        assert!(payload["operation_id"].as_str().is_some());
        assert_eq!(payload["details"], serde_json::json!({}));
        assert!(payload.get("error").is_none());
    }

    #[tokio::test]
    async fn command_execution_rejects_non_administrators_with_forbidden_code() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let state = AppState {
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
        };
        let request = ExecuteCommandRequest {
            host: "192.0.2.10".into(),
            username: "diskless".into(),
            command: "true".into(),
            password: None,
        };

        let (status, Json(payload)) =
            execute_ssh_command(State(state), Extension(claims("viewer")), Json(request))
                .await
                .unwrap_err();

        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(payload["code"], "forbidden");
    }
}
