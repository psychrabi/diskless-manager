use crate::persistence::repositories::image;
use crate::persistence::repositories::scheduled_operation;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use std::process::Command;
use std::sync::Arc;
use tracing::{debug, error, info};

use crate::audit_logger::{
    AuditEventFilter, AuditLogFilter, AuditLogger, ControlOperation, OperationResult,
};
use crate::{state::AppState, types::Claims};
use chrono::Utc;
use sqlx::sqlite::SqlitePool;

#[cfg(test)]
mod linux_control_tests {
    use super::*;

    #[test]
    fn password_is_limited_to_immediate_power_actions() {
        assert!(validate_power_password(Some("test-password"), "linux", None).is_ok());
        assert!(validate_power_password(Some("test-password"), "linux", Some(5)).is_err());
        assert!(validate_power_password(Some("test-password"), "windows", None).is_ok());
        assert!(validate_power_password(Some("contains\na newline"), "linux", None).is_err());
        assert!(validate_power_password(None, "linux", Some(5)).is_ok());
    }

    #[tokio::test]
    async fn image_credentials_are_admin_only_and_never_cross_accounts() {
        let pool = crate::test_support::memory_pool().await;
        sqlx::raw_sql(
            "CREATE TABLE images (id TEXT PRIMARY KEY, name TEXT, os_type TEXT, status TEXT);
             INSERT INTO images VALUES ('image', 'pool/windows', 'windows', 'ready');
             CREATE TABLE image_ssh_credentials (image_id TEXT, username TEXT, password TEXT);
             INSERT INTO image_ssh_credentials VALUES ('image', 'image-user', 'test-password');",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut claims = Claims {
            sub: "test".into(),
            username: "test".into(),
            role: "admin".into(),
            exp: 0,
            iat: 0,
            session_version: 0,
        };
        let client = ControlClient {
            id: "client".into(),
            name: "Test client".into(),
            ip: "192.0.2.1".into(),
            master: "pool/windows@installed".into(),
        };
        let saved =
            resolve_power_credentials(&pool, &claims, &client, "windows", None, Some(""), None)
                .await
                .unwrap();
        assert!(saved.windows_ssh);
        assert_eq!(saved.username, "image-user");
        assert_eq!(saved.password.as_deref(), Some("test-password"));
        let overridden = resolve_power_credentials(
            &pool,
            &claims,
            &client,
            "windows",
            None,
            Some(""),
            Some("override".into()),
        )
        .await
        .unwrap();
        assert_eq!(overridden.password.as_deref(), Some("override"));
        let other = resolve_power_credentials(
            &pool,
            &claims,
            &client,
            "windows",
            None,
            Some("other-user"),
            None,
        )
        .await
        .unwrap();
        assert!(other.password.is_none());
        let scheduled =
            resolve_power_credentials(&pool, &claims, &client, "windows", Some(5), None, None)
                .await
                .unwrap();
        assert!(!scheduled.windows_ssh && scheduled.password.is_none());
        claims.role = "user".into();
        let regular = resolve_power_credentials(
            &pool,
            &claims,
            &client,
            "windows",
            None,
            Some("image-user"),
            None,
        )
        .await
        .unwrap();
        assert!(regular.password.is_none());
    }

    #[tokio::test]
    async fn metadata_wins_and_legacy_distros_resolve_without_windows_fallback() {
        let pool = crate::test_support::memory_pool().await;
        sqlx::query("CREATE TABLE images (id TEXT, name TEXT, os_type TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO images VALUES ('custom', 'diskless/image-disk/windows-looking', 'linux')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            resolve_master_os(&pool, "diskless/image-disk/windows-looking")
                .await
                .unwrap(),
            "linux"
        );
        for name in [
            "fedora-fixed",
            "cachyos",
            "ubuntu-24-04",
            "kubuntu",
            "debian",
            "arch",
            "steamos",
        ] {
            assert_eq!(resolve_master_os(&pool, name).await.unwrap(), "linux");
        }
        assert_eq!(
            resolve_master_os(&pool, "windows11").await.unwrap(),
            "windows"
        );
        assert!(resolve_master_os(&pool, "unknown-image").await.is_err());
    }

    #[test]
    fn linux_power_uses_safe_noninteractive_ssh_and_sudo() {
        for action in ["shutdown", "reboot"] {
            for force in [false, true] {
                let cmd = build_power_command(action, "192.168.1.101", "linux", force, "diskless");
                assert_eq!(cmd.get_program(), "ssh");
                let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
                assert!(args.contains(&"BatchMode=yes"));
                assert!(args.contains(&"StrictHostKeyChecking=yes"));
                assert!(args.contains(&"diskless"));
                let remote = args.last().unwrap();
                assert!(remote.starts_with("sudo -n systemctl --no-block"));
                assert_eq!(remote.contains("--force"), force);
                assert!(remote.ends_with(if action == "shutdown" {
                    "poweroff"
                } else {
                    "reboot"
                }));
            }
        }
        assert_eq!(
            build_power_command("reboot", "192.168.1.102", "windows", false, "diskless")
                .get_program(),
            "net"
        );
    }

    #[test]
    fn ssh_user_validation_rejects_options_and_shell_input() {
        assert_eq!(power_ssh_user(None).unwrap(), "diskless");
        assert_eq!(power_ssh_user(Some("admin-user")).unwrap(), "admin-user");
        for name in ["", "-oProxyCommand=x", "user;id", "user@host", "a\nb"] {
            assert!(power_ssh_user(Some(name)).is_err());
        }
    }
}

pub(super) async fn resolve_master_os(pool: &SqlitePool, master: &str) -> Result<String, String> {
    let name = master.split('@').next().unwrap_or(master);
    let metadata: Option<String> = image::stored_os_type(pool, name)
        .await
        .map_err(|e| format!("Failed to read image OS: {e}"))?;
    if let Some(os) = metadata {
        return os
            .parse::<crate::core::image::OsType>()
            .map(|os| os.to_string())
            .map_err(|e| e.to_string());
    }
    let name = name.rsplit('/').next().unwrap_or(name).to_lowercase();
    if name.contains("windows") {
        Ok("windows".into())
    } else if [
        "linux", "fedora", "cachyos", "ubuntu", "debian", "arch", "steamos", "mint", "opensuse",
    ]
    .iter()
    .any(|os| name.contains(os))
    {
        Ok("linux".into())
    } else {
        Err("Image OS is unknown. Set the image OS type to Linux or Windows before using remote controls.".into())
    }
}

pub(super) fn power_ssh_user(username: Option<&str>) -> Result<String, String> {
    let user = username.unwrap_or("diskless");
    if user.is_empty()
        || user.len() > 64
        || user.starts_with('-')
        || !user
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return Err("Invalid SSH username".into());
    }
    Ok(user.into())
}

/// Request to shut down or reboot a client
#[derive(Deserialize)]
pub struct PowerRequest {
    pub force: Option<bool>,
    pub delay_minutes: Option<u32>,
    pub ssh_username: Option<String>,
    pub ssh_password: Option<String>,
}

/// Request for remote desktop connection
#[derive(Deserialize)]
pub struct RemoteDesktopRequest {
    pub username: Option<String>,
    pub password: Option<String>,
    pub port: Option<u16>,
}

/// Request to cancel a scheduled operation
#[derive(Debug, Deserialize)]
pub struct CancelOperationRequest {
    pub reason: Option<String>,
}

/// Query parameters for audit logs
#[derive(Debug, Deserialize)]
pub struct AuditLogQuery {
    pub client_id: Option<String>,
    pub operation_type: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Query parameters for administrative audit events
#[derive(Debug, Deserialize)]
pub struct AuditEventQuery {
    pub actor: Option<String>,
    pub module: Option<String>,
    pub action: Option<String>,
    pub status: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Query parameters for scheduled operations
#[derive(Debug, Deserialize)]
pub struct ScheduledOperationsQuery {
    pub client_id: Option<String>,
    pub status: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Response for scheduled operations
#[derive(Debug, Serialize)]
pub struct ScheduledOperationsResponse {
    pub operations: Vec<ScheduledOperation>,
    pub total: usize,
}

/// Scheduled operation entry
#[derive(Debug, Serialize)]
pub struct ScheduledOperation {
    pub id: String,
    pub client_id: String,
    pub operation_type: String,
    pub operation_mode: String,
    pub scheduled_time: String,
    pub created_at: String,
    pub result: Option<String>,
}

/// Response for control operations
#[derive(Debug, Serialize)]
pub struct ControlOperationResponse {
    pub success: bool,
    pub message: String,
    pub operation_id: Option<String>,
    pub timestamp: String,
}

/// A power operation (shutdown/reboot) delayed until a scheduled time.
#[derive(Clone)]
struct ScheduledPowerOp {
    operation_id: String,
    client_id: String,
    client_name: String,
    client_ip: String,
    operation_type: String,
    master_os: String,
    force: bool,
    ssh_username: String,
    /// Account that scheduled the action, recorded when it runs.
    administrator: String,
}

fn linux_power_action(operation: &str, force: bool) -> String {
    format!(
        "systemctl --no-block {}{}",
        if force { "--force " } else { "" },
        if operation == "shutdown" {
            "poweroff"
        } else {
            "reboot"
        }
    )
}

pub(super) fn validate_power_password(
    password: Option<&str>,
    master_os: &str,
    delay_minutes: Option<u32>,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    let Some(password) = password else {
        return Ok(());
    };
    let error = if !matches!(master_os, "linux" | "windows")
        || delay_minutes.unwrap_or_default() > 0
    {
        "An SSH password is accepted only for immediate power actions"
    } else if password.is_empty() || password.len() > 1024 || password.contains(['\r', '\n', '\0'])
    {
        "Invalid SSH password"
    } else {
        return Ok(());
    };
    Err(ErrorResponse::reply(StatusCode::BAD_REQUEST, error))
}

struct PowerCredentials {
    username: String,
    password: Option<String>,
    windows_ssh: bool,
}

async fn resolve_power_credentials(
    pool: &SqlitePool,
    claims: &Claims,
    client: &ControlClient,
    os: &str,
    delay_minutes: Option<u32>,
    requested_user: Option<&str>,
    requested_password: Option<String>,
) -> Result<PowerCredentials, (StatusCode, Json<ErrorResponse>)> {
    let saved: Option<(String, Option<String>)> =
        if claims.is_admin() && (os == "linux" || delay_minutes.unwrap_or_default() == 0) {
            let master = client.master.split('@').next().unwrap_or(&client.master);
            image::power_ssh_credentials(
                pool,
                master,
                os,
                delay_minutes.unwrap_or_default() == 0 && requested_password.is_none(),
            )
            .await
            .map_err(|_| {
                ErrorResponse::reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not read image SSH settings",
                )
            })?
        } else {
            None
        };

    let windows_ssh = os == "windows"
        && delay_minutes.unwrap_or_default() == 0
        && (saved.is_some()
            || requested_user.is_some_and(|user| !user.is_empty())
            || requested_password.is_some());
    let requested_user = match requested_user {
        Some("") if saved.is_some() || !windows_ssh && os == "windows" => None,
        other => other,
    };
    if windows_ssh && saved.is_none() && requested_user.is_none() {
        return Err(ErrorResponse::reply(
            StatusCode::BAD_REQUEST,
            "Enter an SSH username for Windows power actions",
        ));
    }
    let username =
        power_ssh_user(requested_user.or_else(|| saved.as_ref().map(|(user, _)| user.as_str())))
            .map_err(|message| ErrorResponse::reply(StatusCode::BAD_REQUEST, message))?;
    let password = requested_password.or_else(|| {
        saved.and_then(|(user, password)| (user == username).then_some(password).flatten())
    });
    Ok(PowerCredentials {
        username,
        password,
        windows_ssh,
    })
}

/// Ask Diskless Client on the client for a power action, which needs no
/// credentials. Returns false when the caller must use SSH instead.
async fn power_through_diskless_client(
    pool: &SqlitePool,
    client_id: &str,
    operation: &str,
    force: bool,
) -> bool {
    crate::application::diskless_client::request_power(pool, client_id, operation, force)
        .await
        .unwrap_or_else(|error| {
            error!(client_id, "Diskless Client power request failed: {error:#}");
            false
        })
}

async fn run_immediate_power(
    operation: &str,
    ip: &str,
    master_os: &str,
    force: bool,
    credentials: PowerCredentials,
) -> anyhow::Result<(bool, String)> {
    if credentials.windows_ssh || credentials.password.is_some() {
        use crate::ssh_executor::{SshConfig, SshExecutor};

        let input = if master_os == "linux" {
            credentials
                .password
                .as_ref()
                .map(|password| format!("{password}\n"))
        } else {
            None
        };
        let command = if master_os == "linux" {
            format!("sudo -S -p '' {}", linux_power_action(operation, force))
        } else {
            let action = if operation == "shutdown" { "/s" } else { "/r" };
            let force = if force { " /f" } else { "" };
            format!("shutdown.exe {action} /t 0{force}")
        };
        let ssh = SshExecutor::with_config(SshConfig {
            username: credentials.username,
            password: credentials.password,
            ..SshConfig::default()
        });
        let result = match input {
            Some(input) => {
                ssh.execute_command_with_input(ip, &command, input.as_bytes())
                    .await
            }
            None => ssh.execute_command(ip, &command).await,
        };
        return Ok(match result {
            Ok(result) => (result.exit_code == 0, "Remote power command failed".into()),
            Err(error) => (false, error.to_string()),
        });
    }

    let output = crate::api::util::run_command(&mut build_power_command(
        operation,
        ip,
        master_os,
        force,
        &credentials.username,
    ))
    .await?;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

/// Build the OS-specific command used to shutdown or reboot a client.
pub(super) fn build_power_command(
    operation_type: &str,
    ip: &str,
    master_os: &str,
    force: bool,
    ssh_username: &str,
) -> Command {
    let is_shutdown = operation_type == "shutdown";
    if master_os.contains("linux") {
        let action = format!("sudo -n {}", linux_power_action(operation_type, force));
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ConnectTimeout=5",
            "-o",
            "ServerAliveInterval=5",
            "-o",
            "ServerAliveCountMax=1",
            "-l",
            ssh_username,
            "--",
            ip,
        ])
        .arg(action);
        cmd
    } else if is_shutdown {
        let mut cmd = Command::new("net");
        cmd.args(["rpc", "shutdown", "-I", ip, "-U", "diskless%1", "-t", "0"]);
        if force {
            cmd.arg("-f");
        }
        cmd
    } else {
        let mut cmd = Command::new("net");
        cmd.args([
            "rpc",
            "shutdown",
            "-r",
            "-I",
            ip,
            "-U",
            "diskless%1",
            "-t",
            "0",
        ]);
        if force {
            cmd.arg("-f");
        }
        cmd
    }
}

/// Run a previously scheduled power operation once its delay has elapsed.
async fn run_scheduled_power_op(pool: SqlitePool, op: ScheduledPowerOp, delay_secs: u64) {
    tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;

    // Claim the operation atomically so a concurrent cancellation either
    // wins before this point or is refused; never run an unclaimed action.
    match scheduled_operation::claim_pending(&pool, &op.operation_id).await {
        Ok(true) => {}
        Ok(false) => {
            debug!(
                "Scheduled operation {} skipped (no longer pending)",
                op.operation_id
            );
            return;
        }
        Err(error) => {
            error!(
                operation_id = %op.operation_id,
                %error,
                "could not claim scheduled operation; not running it"
            );
            return;
        }
    }

    let os_label = if op.master_os.contains("linux") {
        "Linux"
    } else {
        "Windows"
    };
    let verb = if op.operation_type == "shutdown" {
        "Shutdown"
    } else {
        "Reboot"
    };

    let handed_over =
        power_through_diskless_client(&pool, &op.client_id, &op.operation_type, op.force).await;
    let result = if handed_over {
        None
    } else {
        Some(
            crate::api::util::run_command(&mut build_power_command(
                &op.operation_type,
                &op.client_ip,
                &op.master_os,
                op.force,
                &op.ssh_username,
            ))
            .await,
        )
    };
    let (success, message) = match result {
        None => (
            true,
            format!("{} started on {} ({})", verb, op.client_name, op.client_ip),
        ),
        Some(Ok(output)) if output.status.success() => (
            true,
            format!(
                "{} command sent to {} ({})",
                verb, op.client_name, op.client_ip
            ),
        ),
        Some(Ok(output)) => {
            let msg = format!(
                "Failed to {} {} client ({}): {}",
                op.operation_type,
                os_label,
                op.client_ip,
                String::from_utf8_lossy(&output.stderr)
            );
            error!("{}", msg);
            (false, msg)
        }
        Some(Err(e)) => {
            let msg = format!("Failed to execute SSH: {}", e);
            error!("{}", msg);
            (false, msg)
        }
    };

    let result_column = if success {
        "success".to_string()
    } else {
        format!("failed: {}", message)
    };
    if let Err(e) =
        scheduled_operation::update_result(&pool, &op.operation_id, &result_column).await
    {
        error!(
            "Failed to update scheduled operation {}: {}",
            op.operation_id, e
        );
    }

    let audit_logger = AuditLogger::new(Arc::new(pool.clone()));
    let audit_operation = ControlOperation {
        client_id: op.client_id.clone(),
        client_name: op.client_name.clone(),
        client_ip: op.client_ip.clone(),
        os_type: op.master_os.clone(),
        operation_type: op.operation_type.clone(),
        operation_mode: if op.force { "force" } else { "graceful" }.to_string(),
        delay_minutes: Some((delay_secs / 60) as u32),
        timestamp: Utc::now(),
        administrator: op.administrator.clone(),
        result: if success {
            OperationResult::Success
        } else {
            OperationResult::Failed(message)
        },
    };
    if let Err(e) = audit_logger.log_operation(&audit_operation).await {
        error!("Failed to log scheduled operation: {}", e);
    }
    info!(
        "Scheduled {} operation {} finished: {}",
        op.operation_type, op.operation_id, result_column
    );
}

/// Response for remote desktop operations
#[derive(Debug, Serialize)]
pub struct RemoteDesktopResponse {
    pub success: bool,
    pub protocol_used: String,
    pub message: String,
    pub timestamp: String,
}

/// Response for audit logs
#[derive(Debug, Serialize)]
pub struct AuditLogsResponse {
    pub logs: Vec<crate::audit_logger::AuditLogEntry>,
    pub total: usize,
}

/// Response for administrative audit events
#[derive(Debug, Serialize)]
pub struct AuditEventsResponse {
    pub events: Vec<crate::audit_logger::AuditEvent>,
    pub total: usize,
}

/// Error response
#[derive(Debug)]
pub struct ErrorResponse {
    pub status: u16,
    pub error: String,
    pub details: Option<String>,
}

impl Serialize for ErrorResponse {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        crate::api::error::serialize_api_error(
            self.status,
            &self.error,
            self.details.as_ref().map_or_else(
                || serde_json::json!({}),
                |details| serde_json::json!({ "reason": details }),
            ),
            serializer,
        )
    }
}

impl ErrorResponse {
    /// Build a handler error whose HTTP status and body status always agree.
    pub(crate) fn reply(status: StatusCode, error: impl Into<String>) -> (StatusCode, Json<Self>) {
        Self::reply_with_optional_details(status, error, None)
    }

    /// Like [`ErrorResponse::reply`], adding `details.reason` to the body.
    pub(crate) fn reply_with_details(
        status: StatusCode,
        error: impl Into<String>,
        details: impl Into<String>,
    ) -> (StatusCode, Json<Self>) {
        Self::reply_with_optional_details(status, error, Some(details.into()))
    }

    fn reply_with_optional_details(
        status: StatusCode,
        error: impl Into<String>,
        details: Option<String>,
    ) -> (StatusCode, Json<Self>) {
        (
            status,
            Json(Self {
                status: status.as_u16(),
                error: error.into(),
                details,
            }),
        )
    }
}

impl IntoResponse for ErrorResponse {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(self),
        )
            .into_response()
    }
}

/// Minimal transport-facing view used by the legacy control handlers.
/// Client loading itself is delegated to the authoritative application service.
struct ControlClient {
    id: String,
    name: String,
    ip: String,
    master: String,
}

async fn load_control_client(
    state: &AppState,
    client_id: &str,
) -> Result<ControlClient, (StatusCode, Json<ErrorResponse>)> {
    let client = state
        .application
        .clients
        .get_by_string(client_id)
        .await
        .map_err(|e| {
            error!("Failed to get client {}: {}", client_id, e);
            ErrorResponse::reply(
                StatusCode::NOT_FOUND,
                format!("Client not found: {}", client_id),
            )
        })?
        .ok_or_else(|| {
            ErrorResponse::reply(
                StatusCode::NOT_FOUND,
                format!("Client not found: {}", client_id),
            )
        })?;

    Ok(ControlClient {
        id: client.id.to_string(),
        name: client.name,
        ip: client.ip.to_string(),
        master: client.master,
    })
}

/// Power operation requested through the client control endpoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PowerAction {
    Shutdown,
    Reboot,
}

impl PowerAction {
    /// Identifier stored in scheduled operations and audit records.
    fn as_str(self) -> &'static str {
        match self {
            Self::Shutdown => "shutdown",
            Self::Reboot => "reboot",
        }
    }

    /// Capitalized name used at the start of log and response messages.
    fn label(self) -> &'static str {
        match self {
            Self::Shutdown => "Shutdown",
            Self::Reboot => "Reboot",
        }
    }
}

/// Handle shutdown request for a client
pub async fn shutdown_client(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(client_id): Path<String>,
    Json(request): Json<PowerRequest>,
) -> Result<Json<ControlOperationResponse>, (StatusCode, Json<ErrorResponse>)> {
    run_power_request(state, claims, client_id, request, PowerAction::Shutdown).await
}

/// Handle reboot request for a client
pub async fn reboot_client(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(client_id): Path<String>,
    Json(request): Json<PowerRequest>,
) -> Result<Json<ControlOperationResponse>, (StatusCode, Json<ErrorResponse>)> {
    run_power_request(state, claims, client_id, request, PowerAction::Reboot).await
}

/// Run or schedule a power action for a client and audit immediate attempts.
async fn run_power_request(
    state: AppState,
    claims: Claims,
    client_id: String,
    request: PowerRequest,
    action: PowerAction,
) -> Result<Json<ControlOperationResponse>, (StatusCode, Json<ErrorResponse>)> {
    let force = request.force.unwrap_or(false);
    let delay_minutes = request.delay_minutes;

    info!(
        "{} request for client {} (force={}, delay={:?})",
        action.label(),
        client_id,
        force,
        delay_minutes
    );

    let client = load_control_client(&state, &client_id).await?;

    let ip = &client.ip;
    if ip.is_empty() {
        let error_msg = format!("IP address not found for '{}'", client.name);
        error!("{}", error_msg);
        return Err(ErrorResponse::reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_msg,
        ));
    }

    let master_os = resolve_master_os(&state.db_pool, &client.master)
        .await
        .map_err(|error| ErrorResponse::reply(StatusCode::BAD_REQUEST, error))?;

    validate_power_password(request.ssh_password.as_deref(), &master_os, delay_minutes)?;
    let credentials = resolve_power_credentials(
        &state.db_pool,
        &claims,
        &client,
        &master_os,
        delay_minutes,
        request.ssh_username.as_deref(),
        request.ssh_password,
    )
    .await?;

    if let Some(delay_minutes) = delay_minutes {
        if delay_minutes > 0 {
            let operation_id = uuid::Uuid::new_v4().to_string();
            let now = Utc::now();
            let scheduled_time = now + chrono::Duration::minutes(i64::from(delay_minutes));
            let op_mode = if force { "force" } else { "graceful" };

            scheduled_operation::insert(
                &state.db_pool,
                scheduled_operation::NewScheduledOperation {
                    id: &operation_id,
                    client_id: &client.id,
                    operation_type: action.as_str(),
                    mode: op_mode,
                    scheduled_time: &scheduled_time.to_rfc3339(),
                    created_at: &now.to_rfc3339(),
                },
            )
            .await
            .map_err(|e| {
                error!(
                    "Failed to schedule {} operation for {}: {}",
                    action.as_str(),
                    client.name,
                    e
                );
                ErrorResponse::reply_with_details(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to schedule {} operation", action.as_str()),
                    e.to_string(),
                )
            })?;

            let pool = state.db_pool.clone();
            let op = ScheduledPowerOp {
                operation_id: operation_id.clone(),
                client_id: client.id.clone(),
                client_name: client.name.clone(),
                client_ip: client.ip.clone(),
                operation_type: action.as_str().to_string(),
                master_os: master_os.clone(),
                force,
                ssh_username: credentials.username.clone(),
                administrator: claims.username.clone(),
            };
            let delay_secs = u64::from(delay_minutes) * 60;
            tokio::spawn(async move {
                run_scheduled_power_op(pool, op, delay_secs).await;
            });

            let message = format!(
                "{} for {} ({}) scheduled for {}",
                action.label(),
                client.name,
                client.ip,
                scheduled_time.format("%Y-%m-%d %H:%M:%S")
            );
            info!("{}", message);
            return Ok(Json(ControlOperationResponse {
                success: true,
                message,
                operation_id: Some(operation_id),
                timestamp: now.to_rfc3339(),
            }));
        }
    }

    let handed_over =
        power_through_diskless_client(&state.db_pool, &client.id, action.as_str(), force).await;
    let result = if handed_over {
        Ok((true, String::new()))
    } else {
        run_immediate_power(action.as_str(), ip, &master_os, force, credentials).await
    };
    let (success, message) = match result {
        Ok((true, _)) => {
            let msg = format!(
                "{} command sent to {} ({})",
                action.label(),
                client.name,
                ip
            );
            info!("{}", msg);
            (true, msg)
        }
        Ok((false, stderr)) => {
            let msg = format!(
                "Failed to {} {} client ({}): {}",
                action.as_str(),
                if master_os.contains("linux") {
                    "Linux"
                } else {
                    "Windows"
                },
                ip,
                stderr
            );
            error!("{}", msg);
            (false, msg)
        }
        Err(e) => {
            error!("Failed to execute SSH: {}", e);
            return Err(ErrorResponse::reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to execute SSH: {}", e),
            ));
        }
    };

    // Log the operation
    let audit_logger = AuditLogger::new(Arc::new(state.db_pool.clone()));
    let operation = ControlOperation {
        client_id: client.id.clone(),
        client_name: client.name.clone(),
        client_ip: client.ip.clone(),
        os_type: master_os.clone(),
        operation_type: action.as_str().to_string(),
        operation_mode: if force { "force" } else { "graceful" }.to_string(),
        delay_minutes,
        timestamp: Utc::now(),
        administrator: claims.username.clone(),
        result: if success {
            OperationResult::Success
        } else {
            OperationResult::Failed(message.clone())
        },
    };

    if let Err(e) = audit_logger.log_operation(&operation).await {
        error!("Failed to log {} operation: {}", action.as_str(), e);
    }

    if !success {
        return Err(ErrorResponse::reply(StatusCode::BAD_GATEWAY, message));
    }
    Ok(Json(ControlOperationResponse {
        success,
        message,
        operation_id: None,
        timestamp: chrono::Utc::now().to_rfc3339(),
    }))
}

/// Start the FreeRDP viewer on the Diskless Manager server's desktop.
pub async fn remote_desktop_client(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(client_id): Path<String>,
    Json(request): Json<RemoteDesktopRequest>,
) -> Result<Json<RemoteDesktopResponse>, (StatusCode, Json<ErrorResponse>)> {
    info!("Remote desktop request for client {}", client_id);

    let client = load_control_client(&state, &client_id).await?;

    let ip = client.ip.clone();
    if ip.is_empty() {
        let error_msg = format!("IP address not found for '{}'", client.name);
        error!("{}", error_msg);
        return Err(ErrorResponse::reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_msg,
        ));
    }

    let master_os = resolve_master_os(&state.db_pool, &client.master)
        .await
        .map_err(|error| ErrorResponse::reply(StatusCode::BAD_REQUEST, error))?;
    let username = request.username.unwrap_or_else(|| {
        if master_os == "linux" {
            "diskless".into()
        } else {
            "Administrator".into()
        }
    });
    let password = request.password.unwrap_or_default();
    let port = request.port.unwrap_or(3389);
    if username.trim().is_empty()
        || username.len() > 256
        || username.contains(['\r', '\n', '\0'])
        || password.is_empty()
        || password.len() > 1024
        || password.contains(['\r', '\n', '\0'])
        || port == 0
    {
        return Err(ErrorResponse::reply(
            StatusCode::BAD_REQUEST,
            "Enter an RDP username and password (password must not contain line breaks).",
        ));
    }
    let protocol_used = "RDP".to_string();
    let result = crate::infrastructure::remote_desktop::launch_rdp_viewer(
        &ip, port, &username, &password, &master_os,
    )
    .await;
    let success = result.is_ok();
    let message = match result {
        Ok(program) => format!(
            "FreeRDP ({program}) started on the Diskless Manager server for {} ({}). Check the server desktop for the session.",
            client.name, ip
        ),
        Err(error) => error,
    };

    // Log the operation
    let audit_logger = AuditLogger::new(Arc::new(state.db_pool.clone()));
    let operation = ControlOperation {
        client_id: client.id.clone(),
        client_name: client.name.clone(),
        client_ip: client.ip.clone(),
        os_type: master_os.clone(),
        operation_type: "remote".to_string(),
        operation_mode: "interactive".to_string(),
        delay_minutes: None,
        timestamp: Utc::now(),
        administrator: claims.username.clone(),
        result: if success {
            OperationResult::Success
        } else {
            OperationResult::Failed(message.clone())
        },
    };

    if let Err(e) = audit_logger.log_operation(&operation).await {
        error!("Failed to log remote desktop operation: {}", e);
    }

    if !success {
        return Err(ErrorResponse::reply(StatusCode::BAD_GATEWAY, message));
    }
    Ok(Json(RemoteDesktopResponse {
        success,
        protocol_used,
        message,
        timestamp: chrono::Utc::now().to_rfc3339(),
    }))
}

/// Handle cancel scheduled operation request
pub async fn cancel_operation(
    State(state): State<AppState>,
    Path(operation_id): Path<String>,
    request: Option<Json<CancelOperationRequest>>,
) -> Result<Json<ControlOperationResponse>, (StatusCode, Json<ErrorResponse>)> {
    info!("Cancel operation request for operation {}", operation_id);

    let reason = request
        .and_then(|Json(req)| req.reason)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let now = Utc::now().to_rfc3339();
    let result_value = reason
        .as_ref()
        .map(|r| format!("cancelled: {}", r))
        .unwrap_or_else(|| "cancelled".to_string());

    let outcome = scheduled_operation::cancel(&state.db_pool, &operation_id, &result_value, &now)
        .await
        .map_err(|e| {
            error!(
                "Failed to cancel scheduled operation {} in database: {}",
                operation_id, e
            );
            ErrorResponse::reply_with_details(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to cancel scheduled operation",
                e.to_string(),
            )
        })?;
    match outcome {
        scheduled_operation::Cancellation::Cancelled => {}
        scheduled_operation::Cancellation::NotFound => {
            return Err(ErrorResponse::reply(
                StatusCode::NOT_FOUND,
                format!("Scheduled operation {} not found", operation_id),
            ));
        }
        scheduled_operation::Cancellation::Finalized => {
            return Err(ErrorResponse::reply(
                StatusCode::CONFLICT,
                format!(
                    "Scheduled operation {} has already started or finished and cannot be cancelled",
                    operation_id
                ),
            ));
        }
    }

    Ok(Json(ControlOperationResponse {
        success: true,
        message: format!("Operation {} cancelled", operation_id),
        operation_id: Some(operation_id),
        timestamp: now,
    }))
}

/// Get audit logs with optional filters
pub async fn get_audit_logs(
    State(state): State<AppState>,
    Query(query): Query<AuditLogQuery>,
) -> Result<Json<AuditLogsResponse>, (StatusCode, Json<ErrorResponse>)> {
    info!("Audit logs request with filters: {:?}", query);

    let filter = AuditLogFilter {
        client_id: query.client_id,
        operation_type: query.operation_type,
        start_date: query.start_date,
        end_date: query.end_date,
        limit: query.limit,
        offset: query.offset,
    };

    let audit_logger = AuditLogger::new(Arc::new(state.db_pool.clone()));
    let logs = audit_logger.query_logs(&filter).await.map_err(|e| {
        error!("Failed to query audit logs: {}", e);
        ErrorResponse::reply_with_details(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to query audit logs",
            e.to_string(),
        )
    })?;

    let total = audit_logger.count_logs(&filter).await.map_err(|e| {
        error!("Failed to count audit logs: {}", e);
        ErrorResponse::reply_with_details(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to count audit logs",
            e.to_string(),
        )
    })?;

    Ok(Json(AuditLogsResponse {
        logs,
        total: usize::try_from(total).unwrap_or(usize::MAX),
    }))
}

/// Get administrative audit events with optional filters.
pub async fn get_audit_events(
    State(state): State<AppState>,
    Query(query): Query<AuditEventQuery>,
) -> Result<Json<AuditEventsResponse>, (StatusCode, Json<ErrorResponse>)> {
    let filter = AuditEventFilter {
        actor: query.actor,
        module: query.module,
        action: query.action,
        status: query.status,
        start_date: query.start_date,
        end_date: query.end_date,
        limit: query.limit,
        offset: query.offset,
    };

    let audit_logger = AuditLogger::new(Arc::new(state.db_pool.clone()));
    let events = audit_logger.query_events(&filter).await.map_err(|e| {
        error!("Failed to query audit events: {}", e);
        ErrorResponse::reply_with_details(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to query audit events",
            e.to_string(),
        )
    })?;

    let total = events.len();

    Ok(Json(AuditEventsResponse { events, total }))
}

/// Get scheduled operations with optional filters
pub async fn get_scheduled_operations(
    State(state): State<AppState>,
    Query(query): Query<ScheduledOperationsQuery>,
) -> Result<Json<ScheduledOperationsResponse>, (StatusCode, Json<ErrorResponse>)> {
    info!("Scheduled operations request with filters: {:?}", query);

    // Query scheduled operations from database
    let rows = scheduled_operation::list_pending(&state.db_pool)
        .await
        .map_err(|e| {
            error!("Failed to query scheduled operations: {}", e);
            ErrorResponse::reply_with_details(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to query scheduled operations",
                e.to_string(),
            )
        })?;

    // Filter results based on query parameters
    let mut operations: Vec<ScheduledOperation> = rows
        .into_iter()
        .map(
            |(
                id,
                client_id,
                operation_type,
                operation_mode,
                scheduled_time,
                created_at,
                result,
            )| {
                ScheduledOperation {
                    id,
                    client_id,
                    operation_type,
                    operation_mode,
                    scheduled_time,
                    created_at,
                    result,
                }
            },
        )
        .collect();

    // Apply client_id filter if provided
    if let Some(client_id) = &query.client_id {
        operations.retain(|op| op.client_id == *client_id);
    }

    // Apply status filter if provided
    if let Some(status) = &query.status {
        operations.retain(|op| op.result.as_ref() == Some(status));
    }

    // Apply limit and offset
    let offset = query.offset.unwrap_or(0) as usize;
    let limit = query.limit.unwrap_or(100) as usize;

    let total = operations.len();
    operations = operations.into_iter().skip(offset).take(limit).collect();

    Ok(Json(ScheduledOperationsResponse { operations, total }))
}

#[cfg(test)]
mod power_request_tests {
    use super::*;

    async fn state_with_linux_client() -> AppState {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('client-1', 'PC001', '02:00:00:00:00:01', '192.0.2.10', 'tank/image/linux', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        AppState::for_tests(pool)
    }

    fn admin() -> Claims {
        Claims {
            sub: "admin".into(),
            username: "admin".into(),
            role: "admin".into(),
            exp: i64::MAX,
            iat: 0,
            session_version: 0,
        }
    }

    fn delayed(force: bool, with_password: bool) -> PowerRequest {
        PowerRequest {
            force: Some(force),
            // Long enough that the detached job never runs during the test.
            delay_minutes: Some(600),
            ssh_username: None,
            ssh_password: with_password.then(|| uuid::Uuid::new_v4().to_string()),
        }
    }

    #[tokio::test]
    async fn delayed_shutdown_and_reboot_record_their_own_operation() {
        let state = state_with_linux_client().await;
        let shutdown = shutdown_client(
            State(state.clone()),
            Extension(admin()),
            Path("client-1".into()),
            Json(delayed(true, false)),
        )
        .await
        .unwrap()
        .0;
        let reboot = reboot_client(
            State(state.clone()),
            Extension(admin()),
            Path("client-1".into()),
            Json(delayed(false, false)),
        )
        .await
        .unwrap()
        .0;

        assert!(shutdown
            .message
            .starts_with("Shutdown for PC001 (192.0.2.10)"));
        assert!(reboot.message.starts_with("Reboot for PC001 (192.0.2.10)"));
        for (response, operation, mode) in [
            (&shutdown, "shutdown", "force"),
            (&reboot, "reboot", "graceful"),
        ] {
            let stored: (String, String, String) = sqlx::query_as(
                "SELECT client_id, operation_type, operation_mode FROM scheduled_operations WHERE id = ?",
            )
            .bind(response.operation_id.as_deref().unwrap())
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
            assert_eq!(stored, ("client-1".into(), operation.into(), mode.into()));
        }
    }

    #[tokio::test]
    async fn both_actions_reject_passwords_for_delayed_operations() {
        let state = state_with_linux_client().await;
        let shutdown = shutdown_client(
            State(state.clone()),
            Extension(admin()),
            Path("client-1".into()),
            Json(delayed(false, true)),
        )
        .await;
        let reboot = reboot_client(
            State(state.clone()),
            Extension(admin()),
            Path("client-1".into()),
            Json(delayed(false, true)),
        )
        .await;

        for result in [shutdown, reboot] {
            let (status, _) = result.err().unwrap();
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let scheduled: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scheduled_operations")
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(scheduled, 0);
    }
}
