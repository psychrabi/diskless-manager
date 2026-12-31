use crate::persistence::repositories::{client, image};
use axum::{
    body::Bytes,
    extract::{Multipart, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::future::Future;
use uuid::Uuid;

use crate::{
    api::error::{api_error, ApiResult},
    application::{client_groups, super_client_service::SuperSessionConflict},
    domain::ClientId,
    infrastructure::pxe::windows_editions::{windows_editions, WindowsEdition},
    persistence::repositories::{
        installation::InstallationRepository,
        installer_media::{
            BootVerification, InstallerMedia, InstallerMediaType, SuperImageReserved,
            SuperMasterShared, SuperSessionState,
        },
    },
    state::AppState,
    types::Claims,
};

/// Error body in the shared API contract with empty details.
fn reply(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<Value>) {
    api_error(status, message, json!({}))
}

fn admin(claims: &Claims) -> ApiResult<()> {
    if claims.is_admin() {
        Ok(())
    } else {
        Err(reply(
            StatusCode::FORBIDDEN,
            "Administrator access required",
        ))
    }
}

/// A failed Windows safety check is an operational failure, not bad input.
/// Classify it before the generic validation heuristics so the UI does not
/// blame the media or submitted values.
fn windows_safety_failure(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string() == "Windows candidate safety verification failed")
}

fn safe_error(error: &anyhow::Error) -> (StatusCode, Json<Value>) {
    let conflict = error
        .downcast_ref::<SuperSessionConflict>()
        .map(ToString::to_string)
        .or_else(|| {
            error
                .downcast_ref::<SuperImageReserved>()
                .map(ToString::to_string)
        });
    let conflict = conflict.or_else(|| {
        error
            .downcast_ref::<SuperMasterShared>()
            .map(ToString::to_string)
    });
    if let Some(conflict) = conflict {
        return reply(StatusCode::CONFLICT, conflict);
    }
    let detail = format!("{error:#}").to_ascii_lowercase();
    let safety_failure = windows_safety_failure(error);
    let status = if safety_failure {
        StatusCode::CONFLICT
    } else if detail.contains("not cataloged") || detail.contains("does not exist") {
        StatusCode::NOT_FOUND
    } else if detail.contains("exceed")
        || detail.contains("must be")
        || detail.contains("invalid")
        || detail.contains("iso")
        || detail.contains("checksum")
        || detail.contains("firmware")
        || detail.contains("revision")
        || detail.contains("media type")
    {
        StatusCode::UNPROCESSABLE_ENTITY
    } else if detail.contains("active")
        || detail.contains("pending")
        || detail.contains("offline")
        || detail.contains("session")
        || detail.contains("default")
        || detail.contains("referenced")
    {
        StatusCode::CONFLICT
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    if status.is_client_error() {
        tracing::warn!(error = %format!("{error:#}"), "Super API operation failed");
    } else {
        tracing::error!(error = %format!("{error:#}"), "Super API operation failed");
    }
    let message = match status {
        StatusCode::NOT_FOUND => "Requested media or client was not found",
        StatusCode::UNPROCESSABLE_ENTITY => "The media or requested values are invalid",
        StatusCode::CONFLICT if safety_failure => {
            "Windows safety verification failed, so nothing was saved. Boot the client, shut Windows down fully (no hibernation) and save again, or discard the session. See server logs for details."
        }
        StatusCode::CONFLICT => "The operation conflicts with current client or media state",
        _ => "The operation could not be completed",
    };
    reply(status, message)
}

enum UploadCoordinationError {
    Pump,
    Service(anyhow::Error),
}

async fn coordinate_upload<S, P, T>(service: S, pump: P) -> Result<T, UploadCoordinationError>
where
    S: Future<Output = anyhow::Result<T>>,
    P: Future<Output = anyhow::Result<()>>,
{
    tokio::pin!(service);
    tokio::pin!(pump);
    tokio::select! {
        biased;
        result = &mut pump => match result {
            Ok(()) => service.await.map_err(UploadCoordinationError::Service),
            Err(_) => Err(UploadCoordinationError::Pump),
        },
        result = &mut service => result.map_err(UploadCoordinationError::Service),
    }
}

#[derive(Serialize)]
pub struct MediaDto {
    id: String,
    display_name: String,
    media_type: &'static str,
    byte_size: u64,
    checksum: String,
    validation_state: &'static str,
    is_default: bool,
    created_at: chrono::DateTime<Utc>,
    updated_at: chrono::DateTime<Utc>,
    bios_verified: bool,
    uefi_verified: bool,
}
impl MediaDto {
    fn new(m: InstallerMedia, bios_verified: bool, uefi_verified: bool) -> Self {
        Self {
        id: m.id, display_name: m.display_name,
        media_type: match m.media_type {
            InstallerMediaType::WindowsIso => "windows_iso",
            InstallerMediaType::WinPe => "winpe",
            InstallerMediaType::LinuxIso => "linux_iso",
            InstallerMediaType::OtherIso => "other_iso",
        },
        byte_size: m.byte_size, checksum: m.checksum,
        validation_state: match m.validation_state { crate::persistence::repositories::installer_media::StructuralValidationState::Valid => "valid", crate::persistence::repositories::installer_media::StructuralValidationState::Pending => "pending", crate::persistence::repositories::installer_media::StructuralValidationState::Invalid => "invalid" },
        is_default: m.is_default, created_at: m.created_at, updated_at: m.updated_at,
        bios_verified, uefi_verified,
    }
    }
}

pub async fn list_media(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<Vec<MediaDto>>> {
    admin(&claims)?;
    let media = state
        .installer_media_service()
        .await
        .list()
        .await
        .map_err(|e| safe_error(&e))?;
    let mut output = Vec::with_capacity(media.len());
    for item in media {
        let bios = state
            .application
            .installer_media
            .has_boot_verification(&item.id, &crate::domain::PxeMode::Bios)
            .await
            .map_err(|e| safe_error(&e))?;
        let uefi = state
            .application
            .installer_media
            .has_boot_verification(&item.id, &crate::domain::PxeMode::Uefi)
            .await
            .map_err(|e| safe_error(&e))?;
        output.push(MediaDto::new(item, bios, uefi));
    }
    Ok(Json(output))
}

pub async fn upload_media(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    mut multipart: Multipart,
) -> ApiResult<(StatusCode, Json<MediaDto>)> {
    admin(&claims)?;
    async fn next_text(multipart: &mut Multipart, name: &'static str) -> ApiResult<String> {
        let field = multipart
            .next_field()
            .await
            .map_err(|_| reply(StatusCode::BAD_REQUEST, "Invalid multipart upload"))?
            .ok_or_else(|| reply(StatusCode::BAD_REQUEST, format!("{name} is required")))?;
        if field.name() != Some(name) {
            return Err(reply(
                StatusCode::BAD_REQUEST,
                format!("Expected {name} before ISO file"),
            ));
        }
        field
            .text()
            .await
            .map_err(|_| reply(StatusCode::BAD_REQUEST, format!("Invalid {name}")))
    }
    let name = next_text(&mut multipart, "display_name").await?;
    let media_type = next_text(&mut multipart, "media_type").await?;
    let kind = match media_type.as_str() {
        "windows_iso" => InstallerMediaType::WindowsIso,
        "winpe" => InstallerMediaType::WinPe,
        "linux_iso" => InstallerMediaType::LinuxIso,
        "other_iso" => InstallerMediaType::OtherIso,
        _ => return Err(reply(StatusCode::BAD_REQUEST, "Unsupported media type")),
    };
    let mut field = multipart
        .next_field()
        .await
        .map_err(|_| reply(StatusCode::BAD_REQUEST, "Invalid multipart upload"))?
        .ok_or_else(|| reply(StatusCode::BAD_REQUEST, "ISO file is required"))?;
    if field.name() != Some("file") {
        return Err(reply(StatusCode::BAD_REQUEST, "ISO file is required"));
    }
    let (mut writer, reader) = tokio::io::duplex(128 * 1024);
    let pump = async move {
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("multipart stream failed"))?
        {
            tokio::io::AsyncWriteExt::write_all(&mut writer, &chunk).await?;
        }
        tokio::io::AsyncWriteExt::shutdown(&mut writer).await?;
        anyhow::Ok(())
    };
    let service = state.installer_media_service().await;
    let upload = service.upload(&name, kind, reader);
    match coordinate_upload(upload, pump).await {
        Ok(media) => Ok((
            StatusCode::CREATED,
            Json(MediaDto::new(media, false, false)),
        )),
        Err(UploadCoordinationError::Pump) => Err(reply(
            StatusCode::BAD_REQUEST,
            "Invalid multipart upload stream",
        )),
        Err(UploadCoordinationError::Service(error)) => Err(safe_error(&error)),
    }
}

/// The Windows editions an administrator can install from this ISO.
pub async fn list_windows_editions(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<WindowsEdition>>> {
    admin(&claims)?;
    let media = state
        .application
        .installer_media
        .get(&id)
        .await
        .map_err(|e| safe_error(&e))?
        .ok_or_else(|| reply(StatusCode::NOT_FOUND, "Installer media not found"))?;
    if media.media_type != InstallerMediaType::WindowsIso {
        return Err(reply(
            StatusCode::BAD_REQUEST,
            "Only Windows installer media has Windows editions",
        ));
    }
    tokio::task::spawn_blocking(move || windows_editions(&media.managed_path))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|editions| editions)
        .map(Json)
        .map_err(|error| {
            tracing::warn!(media_id = id, error = %format_args!("{error:#}"), "could not list Windows editions");
            reply(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Could not read the Windows editions on this ISO",
            )
        })
}

pub async fn set_media_default(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    admin(&claims)?;
    let _mutation = state.client_mutations.lock().await;
    match state.installer_media_service().await.set_default(&id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(reply(StatusCode::NOT_FOUND, "Installer media not found")),
        Err(e) => Err(safe_error(&e)),
    }
}

pub async fn delete_media(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    admin(&claims)?;
    let _mutation = state.client_mutations.lock().await;
    if state
        .application
        .installer_media
        .get(&id)
        .await
        .map_err(|e| safe_error(&e))?
        .is_none()
    {
        return Err(reply(StatusCode::NOT_FOUND, "Installer media not found"));
    }
    match state.installer_media_service().await.delete(&id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(reply(StatusCode::CONFLICT, "Media is selected or in use")),
        Err(e) => Err(safe_error(&e)),
    }
}

#[derive(Clone, Deserialize)]
pub struct VerificationRequest {
    checksum: String,
    firmware_mode: String,
    test_client_id: String,
    assigned_image_revision: String,
    observed_luns: Vec<u8>,
    boot_result: String,
}

fn verification_matches(
    req: &VerificationRequest,
    current_checksum: &str,
    current_revision: &str,
    firmware: &crate::domain::PxeMode,
) -> bool {
    let mut observed_luns = req.observed_luns.clone();
    observed_luns.sort_unstable();
    observed_luns.dedup();
    let observed_luns_valid = observed_luns.len() == req.observed_luns.len()
        && observed_luns.iter().all(|lun| *lun <= 1)
        && (req.boot_result == "failed" || observed_luns == [0, 1]);

    req.checksum == current_checksum
        && req.assigned_image_revision == current_revision
        && req.firmware_mode == firmware.as_str()
        && observed_luns_valid
        && matches!(req.boot_result.as_str(), "passed" | "failed")
}

fn verification_session_matches(
    session: &crate::persistence::SuperSession,
    client_id: &str,
    media_id: &str,
    image_id: &str,
    assigned_snapshot: Option<&str>,
) -> bool {
    session.client_id == client_id
        && session.state == crate::persistence::SuperSessionState::Active
        && session.verification_only
        && session.installer_media_id.as_deref() == Some(media_id)
        && session.prior_image_id == image_id
        && session.prior_snapshot.as_deref() == assigned_snapshot
}

pub async fn record_verification(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    Json(req): Json<VerificationRequest>,
) -> ApiResult<StatusCode> {
    admin(&claims)?;
    let _mutation = state.client_mutations.lock().await;
    let media = state
        .installer_media_service()
        .await
        .verify_integrity(&id)
        .await
        .map_err(|e| safe_error(&e))?;
    let client_id = ClientId::from_string(req.test_client_id.clone())
        .map_err(|_| reply(StatusCode::BAD_REQUEST, "Invalid test client"))?;
    let client = state
        .application
        .client_repository
        .find_by_id(&client_id)
        .await
        .map_err(|_| reply(StatusCode::NOT_FOUND, "Test client not found"))?
        .ok_or_else(|| reply(StatusCode::NOT_FOUND, "Test client not found"))?;
    let session = state
        .application
        .super_sessions
        .get_for_client(client.id.as_ref())
        .await
        .map_err(|_| safe_error(&anyhow::anyhow!("failed to read Super-session")))?
        .ok_or_else(|| {
            reply(
                StatusCode::CONFLICT,
                "The test client has no active verification session",
            )
        })?;
    let image = state
        .application
        .images
        .get(&client.master)
        .await
        .map_err(|e| safe_error(&e))?;
    if !verification_session_matches(
        &session,
        client.id.as_ref(),
        &id,
        &image.id,
        client.snapshot.as_deref(),
    ) || !verification_matches(
        &req,
        &media.checksum,
        client.snapshot.as_deref().unwrap_or(&client.master),
        &client.pxe_mode,
    ) {
        return Err(reply(StatusCode::UNPROCESSABLE_ENTITY, "Verification does not match current media, client assignment, firmware, or observed LUNs"));
    }
    state
        .super_client_service()
        .await
        .verify_boot_verification_target(&client, &session, &media)
        .await
        .map_err(|error| safe_error(&error))?;
    state
        .application
        .installer_media
        .record_boot_verification(&BootVerification {
            id: Uuid::new_v4().to_string(),
            installer_media_id: id,
            checksum: media.checksum,
            firmware_mode: client.pxe_mode,
            test_client_id: client.id.to_string(),
            assigned_image_revision: req.assigned_image_revision,
            observed_luns: req.observed_luns,
            boot_result: req.boot_result,
            verified_at: Utc::now(),
        })
        .await
        .map_err(|e| safe_error(&e))?;
    Ok(StatusCode::CREATED)
}

pub async fn super_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Extension(claims): Extension<Claims>,
) -> ApiResult<Json<Value>> {
    admin(&claims)?;
    let row: Option<(String, Option<String>)> = client::stored_mode_and_master(&state.db_pool, &id)
        .await
        .map_err(|_| {
            reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unable to read client status",
            )
        })?;
    let Some((mode, master)) = row else {
        return Err(reply(StatusCode::NOT_FOUND, "Client not found"));
    };
    let session = state
        .application
        .super_sessions
        .get_for_client(&id)
        .await
        .map_err(|_| {
            reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unable to read session status",
            )
        })?;
    let installations = InstallationRepository::new(state.db_pool.clone());
    let installation_pending = installations
        .active(&id)
        .await
        .map_err(|error| safe_error(&error))?
        .is_some();
    let value = if let Some(s) = session {
        let mut value = json!({"id":s.id,"client_id":s.client_id,"prior_image_id":s.prior_image_id,"prior_snapshot":s.prior_snapshot,"installer_media_id":s.installer_media_id,"verification_only":s.verification_only,"direct_master":s.master_checkpoint().is_some(),"isolated":s.isolated_base().is_some(),"state":format!("{:?}",s.state).to_lowercase(),"resume_state":s.resume_state.map(|state| state.as_str()),"created_at":s.created_at,"updated_at":s.updated_at});
        if let (false, Some(master)) = (s.verification_only, master.as_deref()) {
            value["rollout"] = json!(client_groups::snapshot_rollout(&state.db_pool, &id, master)
                .await
                .map_err(|error| safe_error(&error.into()))?);
        }
        if s.state == SuperSessionState::Active && !s.verification_only {
            value["boot_verified_at"] = json!(installations
                .super_verified_at(&s.id)
                .await
                .map_err(|error| safe_error(&error))?);
            let check = state
                .application
                .super_sessions
                .boot_nic_check(&s.id)
                .await
                .map_err(|error| safe_error(&error))?;
            if let Some((driver, reported_at)) = check {
                value["boot_nic_check"] = json!({
                    "service": driver.service,
                    "network_boot_enabled": driver.network_boot_enabled(),
                    "reported_at": reported_at,
                });
            } else if image::stored_os_type(&state.db_pool, &s.prior_image_id)
                .await
                .map_err(|error| safe_error(&error.into()))?
                .is_some_and(|os| os.eq_ignore_ascii_case("windows"))
            {
                value["boot_nic_check"] = Value::Null;
            }
        }
        value
    } else {
        Value::Null
    };
    Ok(Json(
        json!({"client_id":id,"mode":mode,"legacy":mode == "super" && value.is_null(),"installation_pending":installation_pending,"session":value}),
    ))
}

#[derive(Deserialize)]
pub struct EnterRequest {
    #[serde(default)]
    verification_only: bool,
    #[serde(default)]
    confirmed: bool,
}
pub async fn enter_super(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    Json(req): Json<EnterRequest>,
) -> ApiResult<Json<Value>> {
    admin(&claims)?;
    state.super_client_service().await.enter(&id, req.verification_only, req.confirmed).await.map(|s| Json(json!({"id":s.id,"client_id":s.client_id,"state":format!("{:?}",s.state).to_lowercase(),"verification_only":s.verification_only}))).map_err(|e| safe_error(&e))
}
#[derive(Default, Deserialize)]
struct SaveSuperRequest {
    /// Name of the release snapshot created from the updated master image.
    /// A retry of a pending save sends none.
    #[serde(default, alias = "undo_snapshot_name")]
    snapshot_name: Option<String>,
    /// Also move the client's group to the new snapshot.
    #[serde(default)]
    update_group: bool,
}

pub async fn save_super(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    admin(&claims)?;
    // Existing callers send an empty body with the JSON content type.
    let request: SaveSuperRequest = if body.is_empty() {
        SaveSuperRequest::default()
    } else {
        serde_json::from_slice(&body).map_err(|_| {
            reply(
                StatusCode::BAD_REQUEST,
                "Expected a snapshot_name in the request body",
            )
        })?
    };
    state
        .super_client_service()
        .await
        .save(&id, request.snapshot_name)
        .await
        .map_err(|e| safe_error(&e))?;
    if !request.update_group {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    // The save is already complete, so a group that cannot follow is a warning.
    let outcome = match client_groups::use_client_snapshot_for_group(&state.db_pool, &id).await {
        Ok(Some(group)) => json!({"message": format!(
            "Super changes saved. Group {group} takes the new snapshot at its members' next boot."
        )}),
        Ok(None) => json!({"warning":
            "Super changes saved, but the client's group no longer has a snapshot to update."
        }),
        Err(error) => {
            tracing::error!(%error, client_id = %id, "saved, but could not update the group snapshot");
            json!({"warning":
                "Super changes saved, but the group could not be updated. Select the new snapshot in Groups."
            })
        }
    };
    Ok(Json(outcome).into_response())
}
pub async fn discard_super(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    admin(&claims)?;
    state
        .super_client_service()
        .await
        .discard(&id)
        .await
        .map(|_| StatusCode::NO_CONTENT)
        .map_err(|e| safe_error(&e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verification() -> VerificationRequest {
        VerificationRequest {
            checksum: "current-sha".into(),
            firmware_mode: "uefi".into(),
            test_client_id: "client".into(),
            assigned_image_revision: "pool/image@revision-7".into(),
            observed_luns: vec![0, 1],
            boot_result: "passed".into(),
        }
    }

    #[tokio::test]
    async fn early_service_failure_cancels_a_blocked_multipart_pump() {
        let result: Result<(), UploadCoordinationError> = coordinate_upload(
            async { anyhow::bail!("upload limit reached") },
            std::future::pending::<anyhow::Result<()>>(),
        )
        .await;
        assert!(matches!(result, Err(UploadCoordinationError::Service(_))));
    }

    #[tokio::test]
    async fn multipart_pump_failure_cancels_the_unpublished_upload() {
        struct Dropped(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let upload_was_dropped = dropped.clone();
        let upload = async move {
            let _drop_guard = Dropped(upload_was_dropped);
            std::future::pending::<anyhow::Result<()>>().await
        };
        let result = coordinate_upload(upload, async {
            tokio::task::yield_now().await;
            anyhow::bail!("request body failed")
        })
        .await;
        assert!(matches!(result, Err(UploadCoordinationError::Pump)));
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn errors_keep_the_shared_contract_with_empty_details() {
        let viewer = Claims {
            sub: "viewer".into(),
            username: "viewer".into(),
            role: "viewer".into(),
            exp: i64::MAX,
            iat: 0,
            session_version: 0,
        };
        let (status, Json(payload)) = admin(&viewer).unwrap_err();

        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(payload["code"], "forbidden");
        assert_eq!(payload["message"], "Administrator access required");
        assert!(payload["operation_id"].as_str().is_some());
        assert_eq!(payload["details"], json!({}));
    }

    #[test]
    fn genuine_media_validation_still_uses_unprocessable_entity() {
        let error = anyhow::anyhow!("media checksum mismatch");
        let (status, response) = safe_error(&error);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(response.0["message"].as_str().unwrap().contains("invalid"));
    }

    #[test]
    fn windows_safety_failure_is_not_reported_as_invalid_media() {
        let error = anyhow::anyhow!("SYSTEM hive header checksum is invalid")
            .context("Windows candidate safety verification failed");
        let (status, response) = safe_error(&error);
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(response.0["message"]
            .as_str()
            .unwrap()
            .contains("Windows safety verification failed"));
    }

    #[test]
    fn verification_claims_must_match_current_assignment_and_firmware() {
        let valid = verification();
        assert!(verification_matches(
            &valid,
            "current-sha",
            "pool/image@revision-7",
            &crate::domain::PxeMode::Uefi,
        ));
        let mut bad = verification();
        bad.assigned_image_revision = "pool/image@stale".into();
        assert!(!verification_matches(
            &bad,
            "current-sha",
            "pool/image@revision-7",
            &crate::domain::PxeMode::Uefi,
        ));
        let mut bad = verification();
        bad.checksum = "old-sha".into();
        assert!(!verification_matches(
            &bad,
            "current-sha",
            "pool/image@revision-7",
            &crate::domain::PxeMode::Uefi,
        ));
        let mut bad = verification();
        bad.firmware_mode = "bios".into();
        assert!(!verification_matches(
            &bad,
            "current-sha",
            "pool/image@revision-7",
            &crate::domain::PxeMode::Uefi,
        ));
        let mut failed = valid.clone();
        failed.boot_result = "failed".into();
        failed.observed_luns = vec![0];
        assert!(verification_matches(
            &failed,
            "current-sha",
            "pool/image@revision-7",
            &crate::domain::PxeMode::Uefi,
        ));
        let mut fabricated_pass = failed.clone();
        fabricated_pass.boot_result = "passed".into();
        assert!(!verification_matches(
            &fabricated_pass,
            "current-sha",
            "pool/image@revision-7",
            &crate::domain::PxeMode::Uefi,
        ));
        failed.observed_luns = vec![0, 0];
        assert!(!verification_matches(
            &failed,
            "current-sha",
            "pool/image@revision-7",
            &crate::domain::PxeMode::Uefi,
        ));
    }

    #[test]
    fn verification_requires_a_matching_active_disposable_session() {
        let now = Utc::now();
        let session = crate::persistence::SuperSession {
            id: "session-1".into(),
            client_id: "client-1".into(),
            prior_image_id: "image-1".into(),
            prior_snapshot: Some("pool/image@revision-7".into()),
            working_origin_snapshot: Some("pool/image@revision-7".into()),
            working_clone: "pool/super-session-1".into(),
            installer_media_id: Some("media-1".into()),
            verification_only: true,
            state: crate::persistence::SuperSessionState::Active,
            resume_state: None,
            created_at: now,
            updated_at: now,
        };
        assert!(verification_session_matches(
            &session,
            "client-1",
            "media-1",
            "image-1",
            Some("pool/image@revision-7")
        ));
        assert!(!verification_session_matches(
            &session,
            "client-1",
            "media-2",
            "image-1",
            Some("pool/image@revision-7")
        ));
        let mut normal_session = session.clone();
        normal_session.verification_only = false;
        assert!(!verification_session_matches(
            &normal_session,
            "client-1",
            "media-1",
            "image-1",
            Some("pool/image@revision-7")
        ));
    }
}
