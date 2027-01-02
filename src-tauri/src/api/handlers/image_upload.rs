use axum::{
    extract::{Multipart, State},
    http::StatusCode,
    Extension, Json,
};
use std::path::Path;
use tokio::io::AsyncWriteExt;

use crate::api::error::api_error;
use crate::application::image_service::{ImageImportError, ImageService};
use crate::core::image::{Image, ImportImageRequest, OsType};
use crate::state::AppState;
use crate::types::Claims;
use crate::validation::validate_zfs_name;

type ApiError = (StatusCode, Json<serde_json::Value>);

fn reply(status: StatusCode, message: &str) -> ApiError {
    api_error(status, message, serde_json::json!({}))
}

fn staging_error(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(%error, "Image staging failed");
    reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not stage the disk image on the server",
    )
}

fn multipart_error(error: axum::extract::multipart::MultipartError) -> ApiError {
    reply(error.status(), "Invalid or oversized disk image upload")
}

async fn text_field(multipart: &mut Multipart, name: &str) -> Result<String, ApiError> {
    let mut field = multipart
        .next_field()
        .await
        .map_err(multipart_error)?
        .filter(|field| field.name() == Some(name) && field.file_name().is_none())
        .ok_or_else(|| {
            reply(
                StatusCode::BAD_REQUEST,
                "Send image name and OS type before the file",
            )
        })?;
    let mut value = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
        if value.len() + chunk.len() > 255 {
            return Err(reply(
                StatusCode::BAD_REQUEST,
                "Image name or OS type is too long",
            ));
        }
        value.extend_from_slice(&chunk);
    }
    String::from_utf8(value).map_err(|_| reply(StatusCode::BAD_REQUEST, "Invalid image metadata"))
}

pub(super) fn import_error(error: anyhow::Error) -> ApiError {
    use crate::infrastructure::image::conversion::ImageSourceError;

    if let Some(error) = error.downcast_ref::<ImageImportError>() {
        let status = match error {
            ImageImportError::NoPool | ImageImportError::Exists => StatusCode::CONFLICT,
            ImageImportError::NoSpace => StatusCode::INSUFFICIENT_STORAGE,
            ImageImportError::InvalidMetadata => StatusCode::BAD_REQUEST,
        };
        return reply(status, &error.to_string());
    }
    if let Some(error) = error.downcast_ref::<ImageSourceError>() {
        return reply(StatusCode::UNPROCESSABLE_ENTITY, &error.to_string());
    }
    tracing::error!(error = %format_args!("{error:#}"), "Image import failed");
    reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not import the image; see the server log",
    )
}

/// Write the upload's last field, its one disk image, to `source` in `stage`.
async fn receive_image(
    multipart: &mut Multipart,
    limit: u64,
    stage: &Path,
    source: &Path,
) -> Result<(), ApiError> {
    let mut field = multipart
        .next_field()
        .await
        .map_err(multipart_error)?
        .filter(|field| field.name() == Some("file") && field.file_name().is_some())
        .ok_or_else(|| reply(StatusCode::BAD_REQUEST, "Disk image file is required"))?;
    let mut output = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(source)
        .await
        .map_err(staging_error)?;
    const SPACE_CHECK_INTERVAL: u64 = 64 * 1024 * 1024;
    let mut size = 0u64;
    let mut check_at = 0;
    let mut available_until = 0;
    while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
        let next_size = size.saturating_add(chunk.len() as u64);
        if next_size > limit {
            return Err(reply(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Disk image exceeds the configured upload limit",
            ));
        }
        if next_size > check_at || next_size > available_until {
            let folder = stage.to_owned();
            let free = tokio::task::spawn_blocking(move || ImageService::staging_capacity(&folder))
                .await
                .map_err(staging_error)?
                .map_err(staging_error)?;
            available_until = size.saturating_add(free);
            check_at = size.saturating_add(SPACE_CHECK_INTERVAL);
        }
        if next_size > available_until {
            return Err(reply(
                StatusCode::INSUFFICIENT_STORAGE,
                "Insufficient free space to stage the disk image",
            ));
        }
        output.write_all(&chunk).await.map_err(staging_error)?;
        size = next_size;
    }
    // The next field cannot be read while this one is held.
    drop(field);
    if size == 0
        || multipart
            .next_field()
            .await
            .map_err(multipart_error)?
            .is_some()
    {
        return Err(reply(
            StatusCode::BAD_REQUEST,
            "Upload must contain exactly one non-empty disk image",
        ));
    }
    output.flush().await.map_err(staging_error)?;
    Ok(())
}

pub async fn upload(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<Image>), ApiError> {
    if !claims.is_admin() {
        return Err(reply(StatusCode::FORBIDDEN, "Administrator role required"));
    }
    let name = text_field(&mut multipart, "name").await?;
    let os_type = text_field(&mut multipart, "os_type").await?;
    if validate_zfs_name(&name).is_err() || os_type.parse::<OsType>().is_err() {
        return Err(reply(
            StatusCode::BAD_REQUEST,
            "Invalid image name or OS type",
        ));
    }
    state
        .application
        .images
        .preflight_import(name.clone())
        .await
        .map_err(import_error)?;
    let limit = state.settings.read().await.installer_media.max_upload_bytes as u64;
    let root = state.data_dir.clone();
    let (stage, source) = tokio::task::spawn_blocking(move || ImageService::import_stage(&root))
        .await
        .map_err(staging_error)?
        .map_err(staging_error)?;
    receive_image(&mut multipart, limit, stage.path(), &source).await?;
    let request = ImportImageRequest {
        name,
        os_type,
        source_path: String::new(),
        description: None,
    };
    state
        .application
        .images
        .import(request, stage, source)
        .await
        .map(|image| (StatusCode::CREATED, Json(image)))
        .map_err(import_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, extract::FromRequest, http::Request};
    use tower::ServiceExt;

    #[test]
    fn restart_removes_generated_upload_stages_only() {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join(".disk-image-upload-0123456789abcdef");
        let other = root.path().join(".disk-image-upload-manual");
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("image"), b"partial upload").unwrap();
        std::fs::create_dir(&other).unwrap();

        ImageService::reconcile_import_stages(root.path()).unwrap();

        assert!(!stage.exists());
        assert!(other.is_dir());
    }

    #[tokio::test]
    async fn one_image_is_received_and_anything_else_is_refused() {
        let file = "--disk\r\nContent-Disposition: form-data; name=\"file\"; filename=\"disk.raw\"\r\n\r\ndata\r\n";
        let empty = file.replace("data", "");
        for (parts, limit, expected) in [
            (file.to_owned(), 4, Ok(())),
            (file.to_owned(), 3, Err(StatusCode::PAYLOAD_TOO_LARGE)),
            (format!("{file}{file}"), 4, Err(StatusCode::BAD_REQUEST)),
            (empty, 4, Err(StatusCode::BAD_REQUEST)),
        ] {
            let request = Request::post("/")
                .header("content-type", "multipart/form-data; boundary=disk")
                .body(Body::from(format!("{parts}--disk--\r\n")))
                .unwrap();
            let mut multipart = Multipart::from_request(request, &()).await.unwrap();
            let stage = tempfile::tempdir().unwrap();
            let source = stage.path().join("image");

            let result = receive_image(&mut multipart, limit, stage.path(), &source).await;

            assert_eq!(result.map_err(|(status, _)| status), expected);
            if expected.is_ok() {
                assert_eq!(std::fs::read(&source).unwrap(), b"data");
            }
        }
    }

    #[tokio::test]
    async fn upload_requires_admin_and_rejects_out_of_order_fields() {
        let (_, app, admin, operator) = crate::api::security_tests::setup().await;
        let body = "--disk\r\nContent-Disposition: form-data; name=\"file\"; filename=\"disk.raw\"\r\n\r\ndata\r\n--disk--\r\n";
        for (token, status) in [
            (operator, StatusCode::FORBIDDEN),
            (admin, StatusCode::BAD_REQUEST),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::post("/api/images/upload")
                        .header("authorization", format!("Bearer {token}"))
                        .header("content-type", "multipart/form-data; boundary=disk")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let error: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            for field in ["code", "message", "operation_id", "details"] {
                assert!(error.get(field).is_some());
            }
        }
    }
}
