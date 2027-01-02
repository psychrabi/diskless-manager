use crate::api::error::{require_admin, ApiResult};
use axum::{
    extract::{Extension, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use uuid::Uuid;

use crate::{
    api::error::api_error,
    application::linux_image_operations::{
        LinuxImageOperation, OperationKind, ProgressReporter, RunningOperation,
    },
    infrastructure::linux_image_progress::LinuxImageStep,
    persistence::repositories::installer_media::{InstallerMediaType, StructuralValidationState},
    state::AppState,
    types::Claims,
};

const WORKFLOW_RESOURCE: &str = "linux-image-builder";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinuxImagePreflightRequest {
    pub media_id: String,
    pub size_gb: u64,
    /// Chosen by the caller to find this check in the operation list.
    #[serde(default)]
    pub progress_id: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinuxImageBuildRequest {
    pub media_id: String,
    pub name: String,
    pub size_gb: u64,
    pub username: String,
    pub password: String,
    pub sudo_user: bool,
    pub confirm_create: bool,
    /// Chosen by the caller to find this build in the operation list.
    #[serde(default)]
    pub progress_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct LinuxImagePreflightResponse {
    pub distro: String,
    pub minimum_size_gb: u64,
    pub target_size_gb: u64,
}

/// List running and recently finished ISO checks and builds, newest first.
pub async fn list_operations(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<Vec<LinuxImageOperation>>> {
    require_admin(&claims)?;
    Ok(Json(state.application.linux_image_operations.list()))
}

fn begin_operation(
    state: &AppState,
    progress_id: Option<Uuid>,
    kind: OperationKind,
    image_name: Option<String>,
) -> ApiResult<RunningOperation> {
    state
        .application
        .linux_image_operations
        .begin(progress_id.unwrap_or_else(Uuid::new_v4), kind, image_name)
        .ok_or_else(|| {
            api_error(
                StatusCode::CONFLICT,
                "This Linux image operation was already started",
                Value::Null,
            )
        })
}

/// Record the same message the caller gets in its response.
fn finish_operation<T>(operation: RunningOperation, result: &ApiResult<T>) {
    operation.finish(result.as_ref().err().map(|(_, body)| {
        body["message"]
            .as_str()
            .unwrap_or("The operation failed")
            .to_owned()
    }));
}

async fn linux_iso_path(
    state: &AppState,
    media_id: &str,
    progress: &ProgressReporter,
) -> ApiResult<PathBuf> {
    progress.report(LinuxImageStep::VerifyingIso, None);
    let Some(catalog_entry) = state
        .application
        .installer_media
        .get(media_id)
        .await
        .map_err(|error| {
            tracing::error!(media_id, %error, "failed to load Linux installer media");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load installer media",
                Value::Null,
            )
        })?
    else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Select a valid Linux ISO from Installer Media",
            Value::Null,
        ));
    };
    if catalog_entry.media_type != InstallerMediaType::LinuxIso
        || catalog_entry.validation_state != StructuralValidationState::Valid
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Select a valid Linux ISO from Installer Media",
            Value::Null,
        ));
    }
    let media_service = state.installer_media_service().await;
    let media = media_service
        .verify_integrity_with_progress(media_id, {
            let progress = progress.clone();
            move |percent| progress.report(LinuxImageStep::VerifyingIso, Some(percent))
        })
        .await
        .map_err(|error| {
            tracing::warn!(media_id, %error, "Linux image builder rejected installer media");
            api_error(
                StatusCode::BAD_REQUEST,
                "Select a valid Linux ISO from Installer Media",
                Value::Null,
            )
        })?;
    Ok(media.managed_path)
}

pub async fn preflight(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<LinuxImagePreflightRequest>,
) -> ApiResult<Json<LinuxImagePreflightResponse>> {
    require_admin(&claims)?;
    if request.size_gb < 20 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Linux boot images must be at least 20 GiB",
            json!({ "minimum_size_gb": 20 }),
        ));
    }
    let operation = begin_operation(&state, request.progress_id, OperationKind::Check, None)?;
    let result = run_preflight(&state, &request, &operation.reporter()).await;
    finish_operation(operation, &result);
    result.map(Json)
}

async fn run_preflight(
    state: &AppState,
    request: &LinuxImagePreflightRequest,
    progress: &ProgressReporter,
) -> ApiResult<LinuxImagePreflightResponse> {
    let iso = linux_iso_path(state, &request.media_id, progress).await?;
    progress.report(LinuxImageStep::InspectingIso, None);
    let result = state
        .application
        .linux_image_builder
        .preflight(&iso, request.size_gb)
        .await
        .map_err(|error| {
            tracing::error!(%error, "Linux image preflight failed");
            api_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                error.to_string(),
                Value::Null,
            )
        })?;
    Ok(LinuxImagePreflightResponse {
        distro: result.distro,
        minimum_size_gb: result.minimum_size_gb,
        target_size_gb: request.size_gb,
    })
}

pub async fn build(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<LinuxImageBuildRequest>,
) -> ApiResult<Json<crate::core::image::Image>> {
    require_admin(&claims)?;
    if !request.confirm_create {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Confirm creation of the new Linux ZFS image before building",
            Value::Null,
        ));
    }
    if request.size_gb < 20 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Linux boot images must be at least 20 GiB",
            json!({ "minimum_size_gb": 20 }),
        ));
    }
    crate::application::linux_image_builder_service::validate_linux_image_account(
        &request.username,
        &request.password,
    )
    .map_err(|error| api_error(StatusCode::BAD_REQUEST, error.to_string(), Value::Null))?;

    let operation = begin_operation(
        &state,
        request.progress_id,
        OperationKind::Build,
        Some(request.name.clone()),
    )?;
    let result = tokio::spawn(async move {
        let _guard = state
            .client_mutations
            .lock_resource(WORKFLOW_RESOURCE)
            .await;
        let result = run_build(&state, request, &operation.reporter()).await;
        finish_operation(operation, &result);
        result
    })
    .await
    .map_err(|error| {
        tracing::error!(%error, "Linux image build task failed");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Linux image build task failed",
            Value::Null,
        )
    })??;
    Ok(Json(result))
}

async fn run_build(
    state: &AppState,
    request: LinuxImageBuildRequest,
    progress: &ProgressReporter,
) -> ApiResult<crate::core::image::Image> {
    let iso = linux_iso_path(state, &request.media_id, progress).await?;
    state
        .application
        .linux_image_builder
        .build(
            &iso,
            request.name,
            request.size_gb,
            crate::application::linux_image_builder_service::LinuxImageAccount {
                username: request.username,
                password: request.password,
                sudo_user: request.sudo_user,
            },
            progress,
        )
        .await
        .map_err(|error| {
            tracing::error!(error = %format_args!("{error:#}"), "Linux image build failed");
            let reason = crate::application::linux_image_builder_service::failure_reason(&error);
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{error}. Cause: {reason}"),
                Value::Null,
            )
        })
}
