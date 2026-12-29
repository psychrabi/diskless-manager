use crate::api::error::internal_status;
use crate::application::image_service::ImageService;
use crate::core::image::{Image, ImageKind};
use crate::persistence::repositories::image::ImageRepository;
use crate::persistence::repositories::installation;
use crate::state::AppState;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::types::image::Snapshot;

type ImageApiError = (StatusCode, Json<serde_json::Value>);

fn image_api_error(status: StatusCode, message: impl Into<String>) -> ImageApiError {
    crate::api::error::api_error(status, message, serde_json::json!({}))
}

async fn image_reserved(state: &AppState, image_id: &str) -> anyhow::Result<bool> {
    let reserved: i64 =
        installation::active_session_reserves_image(&state.db_pool, image_id).await?;
    Ok(reserved != 0)
}

fn image_service(state: &AppState) -> ImageService {
    state.application.images.clone()
}

pub async fn list_images(State(state): State<AppState>) -> Result<Json<Vec<Image>>, StatusCode> {
    let service = image_service(&state);

    service.list().await.map(Json).map_err(|error| {
        log::error!("Failed to list images: {}", error);

        StatusCode::INTERNAL_SERVER_ERROR
    })
}

#[derive(Serialize)]
pub struct MasterWithSnapshots {
    #[serde(flatten)]
    pub image: Image,

    pub snapshots: Vec<Snapshot>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub clone_origin: Option<String>,
}

#[derive(Deserialize)]
pub struct MasterListQuery {
    #[serde(default)]
    include_dependencies: bool,
}

/// Group snapshots in list order before attaching them to visible catalog rows.
fn build_master_catalog(
    images: Vec<Image>,
    include_dependencies: bool,
    mut origins: HashMap<String, String>,
) -> Vec<MasterWithSnapshots> {
    let mut snapshots: HashMap<String, Vec<Snapshot>> = HashMap::new();
    let mut visible = Vec::new();
    for image in images {
        match image {
            Image {
                kind: ImageKind::Snapshot,
                parent_id: Some(parent_id),
                name,
                created_at,
                size_gb,
                ..
            } => {
                let size = format!("{size_gb}GB");
                snapshots.entry(parent_id).or_default().push(Snapshot {
                    name,
                    created: created_at.to_rfc3339(),
                    used: size.clone(),
                    size: Some(size),
                });
            }
            image
                if image.parent_id.is_none()
                    || (include_dependencies && image.kind == ImageKind::Clone) =>
            {
                visible.push(image);
            }
            _ => {}
        }
    }
    visible
        .into_iter()
        .map(|image| MasterWithSnapshots {
            snapshots: snapshots.remove(&image.id).unwrap_or_default(),
            clone_origin: origins.remove(&image.name),
            image,
        })
        .collect()
}

pub async fn list_masters(
    State(state): State<AppState>,
    Query(query): Query<MasterListQuery>,
) -> Result<Json<Vec<MasterWithSnapshots>>, StatusCode> {
    let service = image_service(&state);

    let images = service.list().await.map_err(|error| {
        log::error!("Failed to list images: {}", error);

        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    log::info!("list_masters: Found {} total images", images.len());

    let origins = if query.include_dependencies && !images.is_empty() {
        service.clone_origins().await.map_err(|error| {
            log::error!("Failed to list image origins: {}", error);
            StatusCode::INTERNAL_SERVER_ERROR
        })?
    } else {
        Default::default()
    };

    Ok(Json(build_master_catalog(
        images,
        query.include_dependencies,
        origins,
    )))
}

/// Driver readiness summary for one source image, plus candidate/failed
/// counts for the servicing and boot-test workflow. Readiness is diagnostic;
/// it does not determine which image a client can be assigned.
#[derive(Debug, Serialize)]
pub struct DriverReadiness {
    pub image_id: String,
    pub latest_ready_revision: Option<crate::core::image::ImageDriverRevision>,
    pub candidate_count: usize,
    pub failed_count: usize,
}

pub async fn get_driver_readiness(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<DriverReadiness>, StatusCode> {
    let repository = ImageRepository::new(state.db_pool.clone());
    let image = repository.get(&id).await.map_err(|error| {
        log::error!("Failed to get image '{id}': {error}");
        StatusCode::NOT_FOUND
    })?;
    let image = image.ok_or(StatusCode::NOT_FOUND)?;
    if matches!(image.status.as_str(), "draft" | "verifying") {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut revisions = repository
        .list_driver_revisions(&image.id)
        .await
        .map_err(|error| {
            log::error!("Failed to list driver revisions for '{id}': {error:#}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    revisions.sort_by_key(|revision| revision.created_at);
    let latest_ready_revision = revisions
        .iter()
        .rev()
        .find(|revision| revision.status == crate::core::image::DriverRevisionStatus::Ready)
        .cloned();
    let candidate_count = revisions
        .iter()
        .filter(|revision| {
            matches!(
                revision.status,
                crate::core::image::DriverRevisionStatus::Preparing
                    | crate::core::image::DriverRevisionStatus::AwaitingTest
            )
        })
        .count();
    let failed_count = revisions
        .iter()
        .filter(|revision| revision.status == crate::core::image::DriverRevisionStatus::Failed)
        .count();
    Ok(Json(DriverReadiness {
        image_id: image.id,
        latest_ready_revision,
        candidate_count,
        failed_count,
    }))
}

pub async fn get_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Image>, StatusCode> {
    let service = image_service(&state);

    service
        .get(&id)
        .await
        .and_then(|image| {
            anyhow::ensure!(
                !matches!(image.status.as_str(), "draft" | "verifying"),
                "image not found"
            );
            Ok(image)
        })
        .map(Json)
        .map_err(|error| {
            log::error!("Failed to get image '{}': {}", id, error);

            StatusCode::NOT_FOUND
        })
}

#[derive(Deserialize)]
pub struct SnapshotListQuery {
    #[serde(default)]
    latest_only: bool,
    #[serde(default)]
    storage_order: bool,
}

pub async fn get_snapshots(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<SnapshotListQuery>,
) -> Result<Json<Vec<Image>>, StatusCode> {
    let service = image_service(&state);

    let snapshots = if query.latest_only || query.storage_order {
        service
            .storage_ordered_snapshots(&id, query.latest_only)
            .await
    } else {
        service.snapshots(&id).await
    };
    snapshots.map(Json).map_err(|error| {
        log::error!("Failed to get snapshots for '{}': {}", id, error);

        StatusCode::INTERNAL_SERVER_ERROR
    })
}

pub async fn create_image(
    State(state): State<AppState>,
    Json(request): Json<crate::core::image::CreateImageRequest>,
) -> Result<Json<Image>, StatusCode> {
    let service = image_service(&state);

    service.create(request).await.map(Json).map_err(|error| {
        log::error!("Failed to create image: {}", error);

        StatusCode::INTERNAL_SERVER_ERROR
    })
}

pub async fn update_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<crate::core::image::UpdateImageRequest>,
) -> Result<Json<Image>, StatusCode> {
    if image_reserved(&state, &id).await.map_err(internal_status(
        "failed to check whether an installation reserves the image",
    ))? {
        return Err(StatusCode::CONFLICT);
    }
    let service = image_service(&state);

    let image = service.update(&id, request).await.map_err(|error| {
        log::error!("Failed to update image '{}': {}", id, error);

        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    log::info!("Successfully updated image '{}'", image.name);

    Ok(Json(image))
}

#[derive(Deserialize)]
pub struct RenameImageRequest {
    pub new_name: String,
}

pub async fn rename_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<RenameImageRequest>,
) -> Result<Json<Image>, StatusCode> {
    if image_reserved(&state, &id).await.map_err(internal_status(
        "failed to check whether an installation reserves the image",
    ))? {
        return Err(StatusCode::CONFLICT);
    }
    let service = image_service(&state);

    service
        .rename(&id, &request.new_name)
        .await
        .map(Json)
        .map_err(|error| {
            log::error!("Failed to rename image '{}': {}", id, error);

            StatusCode::INTERNAL_SERVER_ERROR
        })
}

pub async fn delete_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<(), ImageApiError> {
    if image_reserved(&state, &id)
        .await
        .map_err(|error| image_api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    {
        return Err(image_api_error(
            StatusCode::CONFLICT,
            "Image storage is reserved by an unfinished client installation session",
        ));
    }
    let service = image_service(&state);

    match service.delete(&id).await {
        Ok(()) => Ok(()),

        Err(error) => {
            let message = format!("{error:#}");

            log::error!("Failed to delete image '{}': {message}", id);

            /*
             * Image lifecycle conflicts are expected application-level
             * conditions, not server failures.
             *
             * Examples:
             *
             * - master has snapshots
             * - master has clones
             * - clone has snapshots
             * - image is marked as default
             */
            if message.contains("while dependent snapshots or clones exist")
                || message.contains("while clients are assigned to it")
            {
                return Err(image_api_error(StatusCode::CONFLICT, message));
            }

            if message.contains("cannot delete the default image")
                || message.contains("cannot delete image:")
            {
                return Err(image_api_error(StatusCode::CONFLICT, message));
            }

            Err(image_api_error(StatusCode::INTERNAL_SERVER_ERROR, message))
        }
    }
}

/// Import a disk image from a server path. The server reads the path with its
/// own privileges, so only an administrator may name one.
pub async fn import_image(
    State(state): State<AppState>,
    axum::Extension(claims): axum::Extension<crate::types::Claims>,
    Json(request): Json<crate::core::image::ImportImageRequest>,
) -> Result<Json<Image>, ImageApiError> {
    if !claims.is_admin() {
        return Err(image_api_error(
            StatusCode::FORBIDDEN,
            "Administrator role required",
        ));
    }
    let service = image_service(&state);

    service.import(request).await.map(Json).map_err(|error| {
        log::error!("Failed to import image: {error:#}");

        image_api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to import image; see the server log",
        )
    })
}

/// Scan the ZFS pool for existing image ZVOLs and snapshots and register any
/// that are not already tracked in the database.
pub async fn import_existing_images(
    State(state): State<AppState>,
) -> Result<Json<crate::application::image_service::ImportScanResult>, StatusCode> {
    let service = image_service(&state);

    service
        .import_existing_images()
        .await
        .map(Json)
        .map_err(|error| {
            log::error!("Failed to scan for existing images: {}", error);

            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[derive(Debug, Deserialize)]
pub struct CloneImageRequest {
    pub snapshot_name: String,
    pub new_name: String,
}

pub async fn clone_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<CloneImageRequest>,
) -> Result<Json<Image>, StatusCode> {
    let service = image_service(&state);

    service
        .clone_image(&id, &request.snapshot_name, &request.new_name)
        .await
        .map(Json)
        .map_err(|error| {
            log::error!("Failed to clone image '{}': {}", id, error);

            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[derive(Debug, Deserialize)]
pub struct ApplySnapshotRequest {
    pub new_name: String,
}

/// Create a new master from a snapshot without rolling back the source image.
pub async fn apply_snapshot(
    State(state): State<AppState>,
    axum::Extension(claims): axum::Extension<crate::types::Claims>,
    Path((id, snapshot_name)): Path<(String, String)>,
    Json(request): Json<ApplySnapshotRequest>,
) -> Result<Json<Image>, ImageApiError> {
    if !claims.is_admin() {
        return Err(image_api_error(
            StatusCode::FORBIDDEN,
            "Administrator role required",
        ));
    }

    let service = image_service(&state);

    service
        .apply_snapshot(&id, &snapshot_name, &request.new_name)
        .await
        .map(Json)
        .map_err(|error| {
            let message = format!("{error:#}");

            log::error!(
                "Failed to apply snapshot '{}@{}': {message}",
                id,
                snapshot_name
            );

            let status = if message.contains("already exists") {
                StatusCode::CONFLICT
            } else if message.contains("not found") {
                StatusCode::NOT_FOUND
            } else if message.contains("failed to clone ZFS snapshot")
                || message.contains("failed to persist")
            {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::BAD_REQUEST
            };

            image_api_error(status, message)
        })
}

#[derive(Deserialize)]
pub struct CreateSnapshotRequest {
    pub snapshot_name: String,
}

pub async fn create_snapshot(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<CreateSnapshotRequest>,
) -> Result<Json<Image>, StatusCode> {
    let service = image_service(&state);

    service
        .create_snapshot(&id, &request.snapshot_name)
        .await
        .map(Json)
        .map_err(|error| {
            log::error!(
                "Failed to create snapshot '{}': {:#}",
                request.snapshot_name,
                error
            );

            StatusCode::INTERNAL_SERVER_ERROR
        })
}

pub async fn get_image_info(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<crate::core::image::ImageInfo>, StatusCode> {
    let service = image_service(&state);

    service.get_info(&id).await.map(Json).map_err(|error| {
        log::error!("Failed to get image info '{}': {}", id, error);

        StatusCode::INTERNAL_SERVER_ERROR
    })
}

#[derive(Deserialize)]
pub struct ResizeImageRequest {
    pub new_size_gb: u64,
}

pub async fn resize_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<ResizeImageRequest>,
) -> Result<Json<Image>, ImageApiError> {
    if image_reserved(&state, &id)
        .await
        .map_err(|error| image_api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
    {
        return Err(image_api_error(
            StatusCode::CONFLICT,
            "Image storage is reserved by an unfinished client installation session",
        ));
    }
    let service = image_service(&state);

    service
        .resize(&id, request.new_size_gb)
        .await
        .map(Json)
        .map_err(|error| {
            let message = format!("{error:#}");

            log::error!("Failed to resize image '{}': {message}", id);

            let status = if message.contains("cannot shrink")
                || message.contains("must be greater than zero")
            {
                StatusCode::BAD_REQUEST
            } else if message.contains("Image not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };

            image_api_error(status, message)
        })
}

pub async fn verify_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let service = image_service(&state);

    let valid = service.verify(&id).await.map_err(|error| {
        log::error!("Failed to verify image '{}': {}", id, error);

        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(Json(serde_json::json!({
        "valid": valid
    })))
}

pub async fn get_image_health(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<crate::core::image::ImageHealth>, StatusCode> {
    let service = image_service(&state);

    service.health(&id).await.map(Json).map_err(|error| {
        let message = format!("{error:#}");
        log::error!("Failed to inspect health of image '{}': {}", id, message);
        if message.contains("Image not found") {
            StatusCode::NOT_FOUND
        } else if message.contains("health inspection requires") {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    })
}

pub async fn delete_snapshot(
    State(state): State<AppState>,
    Path((master_name, snapshot_name)): Path<(String, String)>,
) -> Result<(), ImageApiError> {
    let service = image_service(&state);

    let master = service.get(&master_name).await.map_err(|error| {
        let message = format!("{error:#}");
        let status = if message.starts_with("Image not found:") {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        log::error!(
            "Failed to find image '{}' for snapshot deletion: {message}",
            master_name
        );
        image_api_error(status, message)
    })?;

    let snapshots = service.snapshots(&master.id).await.map_err(|error| {
        let message = format!("{error:#}");
        log::error!("Failed to list snapshots for '{}': {message}", master.name);

        image_api_error(StatusCode::INTERNAL_SERVER_ERROR, message)
    })?;

    let snapshot = snapshots
        .into_iter()
        .find(|image| image.name == snapshot_name)
        .ok_or_else(|| {
            image_api_error(
                StatusCode::NOT_FOUND,
                format!(
                    "Snapshot '{}' was not found for image '{}'",
                    snapshot_name, master.name
                ),
            )
        })?;

    service.delete(&snapshot.id).await.map_err(|error| {
        let message = format!("{error:#}");
        log::error!("Failed to delete snapshot '{}': {message}", snapshot_name);

        let status = if message.contains("dependent clones")
            || message.contains("has clones")
            || message.contains("cannot delete image:")
        {
            StatusCode::CONFLICT
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        image_api_error(status, message)
    })
}

pub async fn set_default_image(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let service = image_service(&state);
    let image = service.set_default(&id).await.map_err(|error| {
        log::error!("Failed to set default image '{}': {}", id, error);

        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(Json(serde_json::json!({
        "success": true,
        "image": image
    })))
}

pub async fn rollback_snapshot(
    State(state): State<AppState>,
    axum::Extension(claims): axum::Extension<crate::types::Claims>,
    Path((master_name, snapshot_name)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if !claims.is_admin() {
        return Err(StatusCode::FORBIDDEN);
    }
    let request = if body.is_empty() {
        RollbackSnapshotRequest::default()
    } else {
        serde_json::from_slice::<RollbackSnapshotRequest>(&body)
            .map_err(|_| StatusCode::BAD_REQUEST)?
    };
    let _client_mutations = state.client_mutations.lock().await;
    let service = image_service(&state);
    let removed = service
        .rollback_snapshot(
            &master_name,
            &snapshot_name,
            request.prune_newer_snapshots,
            &request.expected_newer_snapshots,
        )
        .await
        .map_err(|error| {
            log::error!(
                "Failed to rollback snapshot '{}@{}': {:#}",
                master_name,
                snapshot_name,
                error
            );
            if error.to_string().contains("cannot rollback")
                || error.to_string().contains("explicit prune approval")
                || error.to_string().contains("changed since confirmation")
            {
                StatusCode::CONFLICT
            } else if error.to_string().contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        })?;

    Ok(Json(serde_json::json!({
        "message": format!(
            "Successfully rolled back to snapshot '{}' and removed {} newer snapshots",
            snapshot_name,
            removed
        )
    })))
}

#[derive(Default, Deserialize)]
pub struct RollbackSnapshotRequest {
    #[serde(default)]
    pub prune_newer_snapshots: bool,
    #[serde(default)]
    pub expected_newer_snapshots: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::{build_master_catalog, Image, ImageKind};
    use crate::core::image::{ImageFormat, OsType};
    use std::collections::HashMap;

    fn image(id: &str, name: &str, kind: ImageKind, parent: Option<&str>) -> Image {
        let created_at = chrono::DateTime::from_timestamp(0, 0).unwrap();
        Image {
            id: id.into(),
            name: name.into(),
            kind,
            os_type: OsType::Windows,
            size_gb: 50,
            path: format!("/dev/zvol/{name}").into(),
            format: ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: parent.map(str::to_owned),
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at,
            updated_at: created_at,
        }
    }

    #[test]
    fn master_catalog_groups_snapshots_without_exposing_dependencies_by_default() {
        let images = vec![
            image("stable", "stable", ImageKind::Snapshot, Some("base")),
            image("clone", "tank/test", ImageKind::Clone, Some("base")),
            image("clone-snap", "verified", ImageKind::Snapshot, Some("clone")),
            image("base", "tank/base", ImageKind::Master, None),
            image("latest", "latest", ImageKind::Snapshot, Some("base")),
            image("other", "tank/other", ImageKind::Master, None),
        ];
        let masters = build_master_catalog(images.clone(), false, HashMap::new());
        assert_eq!(
            masters
                .iter()
                .map(|row| row.image.id.as_str())
                .collect::<Vec<_>>(),
            ["base", "other"]
        );
        assert_eq!(
            masters[0]
                .snapshots
                .iter()
                .map(|snapshot| snapshot.name.as_str())
                .collect::<Vec<_>>(),
            ["stable", "latest"]
        );
        assert!(masters[1].snapshots.is_empty());
        let json = serde_json::to_value(&masters[0]).unwrap();
        assert_eq!(
            json["snapshots"][0],
            serde_json::json!({
                "name": "stable", "created": "1970-01-01T00:00:00+00:00", "used": "50GB", "size": "50GB",
            })
        );
        assert!(json.get("clone_origin").is_none());

        let catalog = build_master_catalog(
            images,
            true,
            HashMap::from([("tank/test".into(), "tank/base@stable".into())]),
        );
        assert_eq!(
            catalog
                .iter()
                .map(|row| row.image.id.as_str())
                .collect::<Vec<_>>(),
            ["clone", "base", "other"]
        );
        assert_eq!(catalog[0].clone_origin.as_deref(), Some("tank/base@stable"));
        assert_eq!(catalog[0].snapshots.len(), 1);
        assert_eq!(catalog[0].snapshots[0].name, "verified");
    }
}
