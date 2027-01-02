//! Windows image servicing API.
//!
//! These endpoints are admin-only because they mount and mutate offline Windows
//! images on the host. Dry-run preparation still invokes DISM and therefore
//! remains privileged.

use crate::application::windows_servicing::{
    assignment_workflow, managed_workflow, stage_catalog_packages,
    ManagedWindowsPreparationRequest, ManagedWindowsPreparationResult,
    WINDOWS_IMAGE_WORKFLOW_RESOURCE,
};
pub use crate::application::windows_servicing::{
    PrepareWindowsAssignmentRequest, WindowsAssignmentPreparation,
};
use crate::persistence::repositories::image;
use crate::persistence::repositories::windows_hardware;
use crate::{
    infrastructure::pxe::{
        windows_servicing_available, NetworkDriverInjectionPlugin,
        RemoteWindowsCapabilitiesRequest, RemoteWindowsCatalogPreparationResult,
        RemoteWindowsServicer, RemoteWindowsServicingCapabilities, RemoteWindowsServicingRequest,
        WindowsBootArmConfig, WindowsDriverInstallStrategy, WindowsImagePreparationRequest,
        WindowsImagePreparationResult, WindowsImagePreparer,
    },
    state::AppState,
    types::Claims,
};
use anyhow::Context;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Debug, Serialize)]
pub struct WindowsServicingCapabilities {
    pub available: bool,
    pub host_platform: &'static str,
}

#[derive(Debug, Serialize)]
pub struct WindowsServicingError {
    pub error: String,
}

fn default_image_index() -> u32 {
    1
}

#[derive(Debug, Deserialize)]
pub struct CatalogWindowsPreparationRequest {
    #[serde(default)]
    pub updates: Option<crate::infrastructure::pxe::windows_image_preparation::WindowsUpdatePlan>,
    pub host: String,
    pub username: String,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub executable_path: Option<String>,
    pub image_path: PathBuf,
    #[serde(default = "default_image_index")]
    pub image_index: u32,
    #[serde(default)]
    pub commit: bool,
    #[serde(default)]
    pub boot_arm: WindowsBootArmConfig,
    pub driver_ids: Vec<String>,
}

fn require_admin(claims: &Claims) -> Result<(), (StatusCode, Json<WindowsServicingError>)> {
    if !claims.is_admin() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(WindowsServicingError {
                error: "Forbidden: admin role required".to_string(),
            }),
        ));
    }
    Ok(())
}

pub async fn capabilities(
    Extension(claims): Extension<Claims>,
) -> Result<Json<WindowsServicingCapabilities>, (StatusCode, Json<WindowsServicingError>)> {
    require_admin(&claims)?;

    let available = tokio::task::spawn_blocking(windows_servicing_available)
        .await
        .map_err(|error| internal_message(error.to_string()))?;

    Ok(Json(WindowsServicingCapabilities {
        available,
        host_platform: std::env::consts::OS,
    }))
}

pub async fn prepare_image(
    Extension(claims): Extension<Claims>,
    Json(request): Json<WindowsImagePreparationRequest>,
) -> Result<Json<WindowsImagePreparationResult>, (StatusCode, Json<WindowsServicingError>)> {
    require_admin(&claims)?;

    let result = tokio::task::spawn_blocking(move || {
        let preparer = WindowsImagePreparer::new()?;
        preparer.prepare(request)
    })
    .await
    .map_err(|error| internal_message(error.to_string()))?
    .map_err(operation_error)?;

    Ok(Json(result))
}

fn operation_error(error: anyhow::Error) -> (StatusCode, Json<WindowsServicingError>) {
    log::error!("Windows servicing operation failed: {error:#}");
    (
        StatusCode::BAD_REQUEST,
        Json(WindowsServicingError {
            error: format!("{error:#}"),
        }),
    )
}

fn internal_message(message: String) -> (StatusCode, Json<WindowsServicingError>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(WindowsServicingError { error: message }),
    )
}

pub async fn remote_capabilities(
    Extension(claims): Extension<Claims>,
    Json(request): Json<RemoteWindowsCapabilitiesRequest>,
) -> Result<Json<RemoteWindowsServicingCapabilities>, (StatusCode, Json<WindowsServicingError>)> {
    require_admin(&claims)?;

    RemoteWindowsServicer::new()
        .capabilities(request)
        .await
        .map(Json)
        .map_err(operation_error)
}

pub async fn prepare_image_remote(
    Extension(claims): Extension<Claims>,
    Json(request): Json<RemoteWindowsServicingRequest>,
) -> Result<Json<WindowsImagePreparationResult>, (StatusCode, Json<WindowsServicingError>)> {
    require_admin(&claims)?;

    RemoteWindowsServicer::new()
        .prepare(request)
        .await
        .map(Json)
        .map_err(operation_error)
}

pub async fn prepare_image_remote_catalog(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<CatalogWindowsPreparationRequest>,
) -> Result<Json<RemoteWindowsCatalogPreparationResult>, (StatusCode, Json<WindowsServicingError>)>
{
    require_admin(&claims)?;

    if let Some(updates) = &request.updates {
        updates
            .validate(&request.image_path)
            .map_err(operation_error)?;
    }
    if request.driver_ids.is_empty() {
        return Err(operation_error(anyhow::anyhow!(
            "select at least one imported network driver package"
        )));
    }
    if request.driver_ids.len() > 64 {
        return Err(operation_error(anyhow::anyhow!(
            "no more than 64 driver packages may be staged in one operation"
        )));
    }

    let unique_ids = request.driver_ids.into_iter().collect::<BTreeSet<_>>();
    let root = state.settings.read().await.http.root_dir.clone();
    let packages = tokio::task::spawn_blocking(move || {
        stage_catalog_packages(&NetworkDriverInjectionPlugin::new(root), unique_ids)
    })
    .await
    .map_err(|error| internal_message(error.to_string()))?
    .map_err(operation_error)?;

    let preparation = WindowsImagePreparationRequest {
        updates: request.updates,
        image_path: request.image_path,
        driver_root: PathBuf::new(),
        mount_root: None,
        image_index: request.image_index,
        recursive: true,
        commit: request.commit,
        boot_arm: request.boot_arm,
        iscsi: None,
        reporter: None,
        driver_install_strategy: WindowsDriverInstallStrategy::OfflineDism,
        prefer_installed_boot_drivers: false,
        // Catalog preparation builds a master image; per-client identity
        // belongs to the clone that boots it, not to the master.
        personalization: None,
    };

    RemoteWindowsServicer::new()
        .prepare_with_driver_packages(
            request.host,
            request.username,
            request.password,
            request.executable_path,
            preparation,
            packages,
        )
        .await
        .map(Json)
        .map_err(operation_error)
}

/// The configured report server, or else the address clients enroll at.
fn default_report_server_url(
    settings: &crate::core::config::Settings,
    enroll_addr: Option<&str>,
) -> anyhow::Result<String> {
    let configured = settings.windows_servicing.report_server_url.trim();
    if !configured.is_empty() {
        return Ok(configured.trim_end_matches('/').to_owned());
    }
    crate::api::enroll::client_url(enroll_addr, &settings.http.server_ip).context(
        "the address for client reports cannot be determined; enter a Report server URL in System Settings",
    )
}

/// The detached task finishes release even if the HTTP caller closes its connection.
pub async fn prepare_image_managed(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(mut request): Json<ManagedWindowsPreparationRequest>,
) -> Result<Json<ManagedWindowsPreparationResult>, (StatusCode, Json<WindowsServicingError>)> {
    require_admin(&claims)?;
    if request.commit && request.report_server_url.is_none() {
        let configured = std::env::var("DISKLESS_ENROLL_ADDR").ok();
        let url = default_report_server_url(&*state.settings.read().await, configured.as_deref());
        request.report_server_url = Some(url.map_err(operation_error)?);
    }
    request.validate().map_err(operation_error)?;
    let result = tokio::spawn(managed_workflow(state, request))
        .await
        .map_err(|error| internal_message(error.to_string()))?
        .map_err(operation_error)?;
    Ok(Json(result))
}

/// Detach assignment preparation so a closed browser cannot cancel an active build.
pub async fn prepare_windows_assignment(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<PrepareWindowsAssignmentRequest>,
) -> Result<Json<WindowsAssignmentPreparation>, (StatusCode, Json<WindowsServicingError>)> {
    require_admin(&claims)?;
    if crate::validation::validate_mac_address(&request.mac).is_err() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(WindowsServicingError {
                error: "Invalid client MAC address".to_string(),
            }),
        ));
    }
    let result = tokio::spawn(assignment_workflow(state, request))
        .await
        .map_err(|error| internal_message(error.to_string()))?
        .map_err(operation_error)?;
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
pub struct RevisionListQuery {
    pub source_image_id: String,
}

#[derive(Debug, Deserialize)]
pub struct StartBootTestRequest {
    pub revision_id: String,
    pub test_client_id: String,
    pub expected_nic_id: String,
}

/// Admin-only designation of the disposable test client for one candidate
/// revision. Real hardware tests run only on this client; production
/// assignments never change here.
pub async fn start_boot_test(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<StartBootTestRequest>,
) -> Result<Json<crate::core::image::RevisionBootTest>, (StatusCode, Json<WindowsServicingError>)> {
    require_admin(&claims)?;
    let _guard = state
        .client_mutations
        .lock_client_and_resource(&request.test_client_id, WINDOWS_IMAGE_WORKFLOW_RESOURCE)
        .await;
    let candidates: Vec<(String, String)> =
        image::candidate_windows_snapshots(&state.db_pool, &request.revision_id)
            .await
            .map_err(|error| internal_message(error.to_string()))?;
    let Some((candidate_master, serviced_snapshot)) = candidates.first() else {
        return Err(operation_error(anyhow::anyhow!(
            "candidate revision has no ready servicing snapshot"
        )));
    };
    if candidates.len() != 1 {
        return Err(operation_error(anyhow::anyhow!(
            "candidate revision has ambiguous servicing snapshots"
        )));
    }
    let candidate_master = candidate_master.clone();
    let candidate_snapshot = format!("{candidate_master}@{serviced_snapshot}");
    let client = state
        .application
        .clients
        .get_by_string(&request.test_client_id)
        .await
        .map_err(operation_error)?
        .ok_or_else(|| operation_error(anyhow::anyhow!("test client not found")))?;
    let expected_nic = request.expected_nic_id.trim().replace('/', "\\");
    if expected_nic.is_empty() || expected_nic.len() > 128 {
        return Err(operation_error(anyhow::anyhow!(
            "a valid expected Boot NIC hardware ID is required"
        )));
    }
    let inventory: Option<(String,)> =
        windows_hardware::inventory_boot_nics(&state.db_pool, client.mac.as_str())
            .await
            .map_err(|error| internal_message(error.to_string()))?;
    let boot_nic_ids: Vec<String> = inventory
        .map(|(ids,)| serde_json::from_str(&ids))
        .transpose()
        .map_err(|error| internal_message(format!("stored NIC inventory is invalid: {error}")))?
        .unwrap_or_default();
    if expected_nic.is_empty()
        || !boot_nic_ids.iter().any(|id| {
            id.trim()
                .replace('/', "\\")
                .eq_ignore_ascii_case(&expected_nic)
        })
    {
        return Err(operation_error(anyhow::anyhow!(
            "expected Boot NIC must match the designated client's inventory"
        )));
    }
    let package_ids_json: String =
        image::revision_package_ids(&state.db_pool, &request.revision_id)
            .await
            .map_err(|error| internal_message(error.to_string()))?;
    let package_ids: Vec<String> = serde_json::from_str(&package_ids_json)
        .map_err(|error| internal_message(format!("candidate package list is invalid: {error}")))?;
    let root = state.settings.read().await.http.root_dir.clone();
    let catalog = tokio::task::spawn_blocking(move || {
        NetworkDriverInjectionPlugin::new(PathBuf::from(root)).list()
    })
    .await
    .map_err(|error| internal_message(error.to_string()))?
    .map_err(|error| internal_message(format!("{error:#}")))?;
    let package_match = package_ids.iter().any(|package_id| {
        catalog
            .iter()
            .find(|package| package.id == *package_id)
            .is_some_and(|package| {
                crate::application::windows_servicing::package_matches_boot_nic(
                    package,
                    &expected_nic,
                )
            })
    });
    if !package_match {
        return Err(operation_error(anyhow::anyhow!(
            "candidate revision has no driver package matching the expected Boot NIC"
        )));
    }
    let active_test: Option<(String, String, String)> =
        image::active_revision_test(&state.db_pool, &request.revision_id)
            .await
            .map_err(|error| internal_message(error.to_string()))?;
    if active_test
        .as_ref()
        .is_some_and(|(test_client_id, nic_id, snapshot)| {
            test_client_id != &request.test_client_id
                || !nic_id.eq_ignore_ascii_case(&expected_nic)
                || snapshot != &candidate_snapshot
        })
    {
        return Err(operation_error(anyhow::anyhow!(
            "another boot test is already active for this revision"
        )));
    }
    crate::application::provisioning_service::validate_pending_boot_test_client(
        &client,
        &candidate_master,
        &candidate_snapshot,
    )
    .map_err(operation_error)?;
    let settings = state.settings.read().await.clone();
    let mut storage_spec = crate::application::client_storage_mapping::storage_spec_for_values(
        &state.config,
        &settings,
        client.id.to_string(),
        &client.name,
        &candidate_master,
        Some(&candidate_snapshot),
        client.use_game_disk,
    )
    .await
    .map_err(|error| operation_error(anyhow::anyhow!(error)))?;
    let storage = state.application.storage.clone();
    let discovered_games = tokio::task::spawn_blocking(move || storage.discover_game_masters())
        .await
        .map_err(|error| internal_message(error.to_string()))?
        .map_err(operation_error)?;
    storage_spec.game_disks = crate::application::storage_service::resolve_game_selection(
        client.use_game_disk,
        &client.game_disks,
        &discovered_games
            .into_iter()
            .map(|master| master.dataset)
            .collect::<Vec<_>>(),
    );
    storage_spec.chap = crate::core::reconciliation::ensure_chap_credentials(
        &state.db_pool,
        client.id.as_str(),
        &client.name,
        client.chap_enabled,
    )
    .await
    .map_err(operation_error)?;
    let boot_loader =
        crate::application::client_boot_loader::get(&state.db_pool, client.id.as_str())
            .await
            .map_err(|error| operation_error(error.into()))?
            .unwrap_or_default();
    state
        .application
        .provisioning
        .assign_pending_boot_test_client(
            client.id.as_str(),
            &candidate_master,
            &candidate_snapshot,
            storage_spec,
            &settings.dhcp.next_server_ip,
            boot_loader.boot_file(),
        )
        .await
        .map_err(operation_error)?;
    crate::application::windows_servicing::start_boot_test(
        &state.db_pool,
        &request.revision_id,
        &request.test_client_id,
        &request.expected_nic_id,
    )
    .await
    .map(Json)
    .map_err(operation_error)
}

#[derive(Debug, Deserialize)]
pub struct BootTestListQuery {
    pub revision_id: String,
}

/// Admin-only listing of boot tests for one candidate revision, newest last.
pub async fn list_boot_tests(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Query(query): Query<BootTestListQuery>,
) -> Result<
    Json<Vec<crate::core::image::RevisionBootTest>>,
    (StatusCode, Json<WindowsServicingError>),
> {
    require_admin(&claims)?;
    let rows = image::revision_boot_tests(&state.db_pool, &query.revision_id)
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(WindowsServicingError {
                    error: format!("failed to list boot tests: {error}"),
                }),
            )
        })?;
    let mut tests = Vec::with_capacity(rows.len());
    for (
        id,
        revision_id,
        test_client_id,
        expected_nic_id,
        candidate_image_id,
        candidate_snapshot,
        status,
        reported_revision,
        reported_nic_id,
        result_at,
        created_at,
    ) in rows
    {
        let parse_time = |value: &str| {
            chrono::DateTime::parse_from_rfc3339(value)
                .map(|value| value.with_timezone(&chrono::Utc))
                .map_err(|error| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(WindowsServicingError {
                            error: format!("invalid boot test timestamp: {error}"),
                        }),
                    )
                })
        };
        tests.push(crate::core::image::RevisionBootTest {
            id,
            revision_id,
            test_client_id,
            expected_nic_id,
            candidate_image_id,
            candidate_snapshot,
            status: status.parse().map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(WindowsServicingError {
                        error: format!("invalid boot test status: {error}"),
                    }),
                )
            })?,
            reported_revision,
            reported_nic_id,
            result_at: result_at.as_deref().map(parse_time).transpose()?,
            created_at: parse_time(&created_at)?,
        });
    }
    Ok(Json(tests))
}

/// Admin-only listing of driver revision records for one source image, newest
/// last. The boot-test result controls revision readiness reporting, not image
/// assignment.
pub async fn list_revisions(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Query(query): Query<RevisionListQuery>,
) -> Result<
    Json<Vec<crate::core::image::ImageDriverRevision>>,
    (StatusCode, Json<WindowsServicingError>),
> {
    require_admin(&claims)?;
    crate::persistence::repositories::image::ImageRepository::new(state.db_pool.clone())
        .list_driver_revisions(&query.source_image_id)
        .await
        .map(Json)
        .map_err(operation_error)
}

#[cfg(test)]
mod tests {
    #[test]
    fn report_server_defaults_to_the_enrollment_address() {
        let mut settings = crate::core::config::Settings::default();
        settings.http.server_ip = "192.0.2.1".into();
        let url = |settings: &_| super::default_report_server_url(settings, Some("0.0.0.0:4321"));
        assert_eq!(url(&settings).unwrap(), "http://192.0.2.1:4321");
        settings.windows_servicing.report_server_url = "http://192.0.2.9:8080/".into();
        assert_eq!(url(&settings).unwrap(), "http://192.0.2.9:8080");
    }

    #[tokio::test]
    async fn commit_asks_for_a_report_server_when_none_can_be_determined() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let (state, app, admin, _) = crate::api::security_tests::setup().await;
        state.settings.write().await.http.server_ip = String::new();
        let request = serde_json::json!({
            "host": "worker", "username": "admin", "image_id": "image",
            "source_snapshot": "installed", "new_name": "prepared",
            "portal": "192.0.2.1", "commit": true,
        });
        let response = app
            .oneshot(
                Request::post("/api/pxe/windows/prepare-image/managed")
                    .header("authorization", format!("Bearer {admin}"))
                    .header("content-type", "application/json")
                    .body(Body::from(request.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("enter a Report server URL"), "{body}");
    }

    #[tokio::test]
    async fn assignment_rejects_unpublished_sources_before_driver_inspection() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let (state, app, admin, _) = crate::api::security_tests::setup().await;
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, created_at, updated_at) VALUES ('base', 'tank/image/windows', 'master', 'windows', 50, '/dev/zvol/tank/image/windows', 'raw', 'ready', ?, ?)")
            .bind(&now).bind(&now).execute(&state.db_pool).await.unwrap();
        sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, parent_id, created_at, updated_at) VALUES ('snap', 'installed', 'snapshot', 'windows', 50, '/dev/zvol/tank/image/windows@installed', 'raw', 'ready', 'base', ?, ?)")
            .bind(&now).bind(&now).execute(&state.db_pool).await.unwrap();

        for (kind, status, snapshot_status, expected) in [
            ("clone", "ready", "ready", "ready public Windows master"),
            ("master", "draft", "ready", "ready public Windows master"),
            (
                "master",
                "verifying",
                "ready",
                "ready public Windows master",
            ),
            ("master", "ready", "draft", "not a ready snapshot"),
        ] {
            sqlx::query("UPDATE images SET kind = ?, status = ? WHERE id = 'base'")
                .bind(kind)
                .bind(status)
                .execute(&state.db_pool)
                .await
                .unwrap();
            sqlx::query("UPDATE images SET status = ? WHERE id = 'snap'")
                .bind(snapshot_status)
                .execute(&state.db_pool)
                .await
                .unwrap();
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/pxe/windows/prepare-assignment")
                        .header("authorization", format!("Bearer {admin}"))
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::json!({
                                "image_name": "tank/image/windows",
                                "snapshot": "tank/image/windows@installed",
                                "mac": "02:00:00:00:00:01",
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
            let body: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(
                body["message"].as_str().unwrap().contains(expected),
                "{body}"
            );
        }
    }
}
