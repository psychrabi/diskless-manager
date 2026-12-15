//! Windows image servicing API.
//!
//! These endpoints are admin-only because they mount and mutate offline Windows
//! images on the host. Dry-run preparation still invokes DISM and therefore
//! remains privileged.

use crate::application::installation_service::{CreateInstallation, InstallationService};
use crate::persistence::repositories::client;
use crate::persistence::repositories::image;
use crate::persistence::repositories::installation;
use crate::persistence::repositories::windows_hardware;
use crate::persistence::{InstallerMediaRepository, InstallerMediaType, StructuralValidationState};
use crate::{
    infrastructure::pxe::{
        boot_arm_config_for_client, select_managed_image_driver_ids, windows_servicing_available,
        NetworkDriverInjectionPlugin, RemoteWindowsCapabilitiesRequest,
        RemoteWindowsCatalogPreparationResult, RemoteWindowsServicer,
        RemoteWindowsServicingCapabilities, RemoteWindowsServicingRequest, StagedDriverPackage,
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
use std::sync::Arc;

const WINDOWS_IMAGE_WORKFLOW_RESOURCE: &str = "windows-image-revisions";

#[derive(Debug, Deserialize)]
pub struct PrepareWindowsAssignmentRequest {
    pub image_name: String,
    pub snapshot: Option<String>,
    pub mac: String,
}

#[derive(Debug, Serialize)]
pub struct WindowsAssignmentPreparation {
    pub master: String,
    pub snapshot: Option<String>,
    pub prepared: bool,
    pub reused: bool,
    pub already_covered: bool,
    /// Set when an uncovered Windows assignment started a client-bound WinPE
    /// adaptation session. The client is assigned the adapted image only after
    /// the session's normal-boot verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptation_session: Option<String>,
}

fn normalize_mac(value: &str) -> String {
    value
        .chars()
        .filter(|character| !matches!(character, ':' | '-'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Boot NIC facts recorded for one client.
///
/// The hardware IDs select a driver family; `boot_nic_instance_ids` is that
/// client's own PnP device path (PCI location included) and is what makes its
/// prepared revision specific to the machine instead of the family.
#[derive(Debug)]
struct AssignmentBootInventory {
    boot_nic_ids: Vec<String>,
    architecture: String,
    boot_nic_instance_ids: Vec<String>,
}

async fn load_assignment_boot_inventory(
    pool: &sqlx::SqlitePool,
    target_mac: &str,
) -> anyhow::Result<Option<AssignmentBootInventory>> {
    let normalized_mac = normalize_mac(target_mac);
    let record = windows_hardware::boot_nic_by_normalized_mac(pool, &normalized_mac)
        .await
        .context("failed to read Boot NIC evidence")?;
    let Some((ids, architecture, instance_id)) = record else {
        return Ok(None);
    };
    let boot_nic_ids: Vec<String> =
        serde_json::from_str(&ids).context("stored Boot NIC hardware IDs are invalid JSON")?;
    anyhow::ensure!(
        !boot_nic_ids.is_empty(),
        "stored Boot NIC inventory is empty"
    );
    Ok(Some(AssignmentBootInventory {
        boot_nic_ids,
        architecture,
        boot_nic_instance_ids: instance_id
            .into_iter()
            .filter(|instance| !instance.trim().is_empty())
            .collect(),
    }))
}

/// Boot contract prepared for exactly one client.
#[derive(Debug)]
struct ClientPreparationScope {
    /// Hardware and compatible IDs of the client's Boot NIC, used as the
    /// revision's NIC scope and as the worker's expected Boot NIC IDs.
    boot_nic_ids: Vec<String>,
    /// One group per adapter the client reported.
    boot_nic_groups: Vec<Vec<String>>,
    package_ids: Vec<String>,
    boot_arm: WindowsBootArmConfig,
}

/// Select driver packages and the boot-arm plan for the assigning client.
///
/// The scope is that client's own adapter set and device identity, never the
/// union of every known client: a revision is a per-client boot contract, so
/// mixing inventories would tie one machine's revision to another machine's
/// hardware and let two clients share a revision armed for only one of them.
fn assignment_preparation_scope(
    packages: &[crate::infrastructure::pxe::NetworkDriverPackage],
    inventory: &AssignmentBootInventory,
    strategy: crate::infrastructure::pxe::WindowsDriverInstallStrategy,
) -> anyhow::Result<ClientPreparationScope> {
    // A revision that holds only a driver family is not valid for a machine
    // whose adapter sits at another PCI location, so preparation refuses to
    // build one instead of emitting a revision that can fail at boot.
    anyhow::ensure!(
        !inventory.boot_nic_instance_ids.is_empty(),
        "no Boot NIC device instance is recorded for this client; run a WinPE inventory boot for the client so preparation can arm its own adapter, then prepare the drivers again"
    );
    let package_ids = select_managed_image_driver_ids(
        packages,
        &inventory.boot_nic_ids,
        std::slice::from_ref(&inventory.architecture),
        &[],
    )
    .map_err(anyhow::Error::msg)?;
    let boot_nic_groups = vec![inventory.boot_nic_ids.clone()];
    let mut boot_arm = boot_arm_config_for_client(
        packages,
        &package_ids,
        &boot_nic_groups,
        &inventory.boot_nic_instance_ids,
    )?;
    // `offline_dism` has no live adapter to copy the identity from, so the
    // worker must stage the client's own device instance into the offline
    // hive and fail when it cannot. The WinPE adaptation strategy writes the
    // identity from the running adapter instead.
    boot_arm.require_boot_nic_identity = matches!(
        strategy,
        crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism
    );
    Ok(ClientPreparationScope {
        boot_nic_ids: inventory.boot_nic_ids.clone(),
        boot_nic_groups,
        package_ids,
        boot_arm,
    })
}

async fn load_managed_driver_inventory(
    pool: &sqlx::SqlitePool,
) -> anyhow::Result<Vec<(String, Vec<String>, String)>> {
    let records: Vec<(String, String, String)> = windows_hardware::effective_nic_inventory(pool)
        .await
        .context("failed to read Windows client NIC inventory")?;
    records
        .into_iter()
        .map(|(mac, ids, architecture)| {
            let ids: Vec<String> = serde_json::from_str(&ids)
                .context("stored Boot NIC hardware IDs are invalid JSON")?;
            anyhow::ensure!(
                !ids.is_empty(),
                "stored Boot NIC inventory is empty for {mac}"
            );
            Ok((mac, ids, architecture))
        })
        .collect()
}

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

    let unique_ids = request
        .driver_ids
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();

    let root = state.settings.read().await.http.root_dir.clone();
    let packages =
        tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<StagedDriverPackage>> {
            let plugin = NetworkDriverInjectionPlugin::new(PathBuf::from(root));
            unique_ids
                .into_iter()
                .map(|id| {
                    let source_dir = plugin.package_directory(&id)?;
                    Ok(StagedDriverPackage { id, source_dir })
                })
                .collect()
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

/// The detached task finishes release even if the HTTP caller closes its connection.
pub async fn prepare_image_managed(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(request): Json<crate::application::windows_servicing::ManagedWindowsPreparationRequest>,
) -> Result<
    Json<crate::application::windows_servicing::ManagedWindowsPreparationResult>,
    (StatusCode, Json<WindowsServicingError>),
> {
    require_admin(&claims)?;
    request.validate().map_err(operation_error)?;
    let result = tokio::spawn(async move {
        let _guard = state
            .client_mutations
            .lock_resource(WINDOWS_IMAGE_WORKFLOW_RESOURCE)
            .await;
        let settings = state.settings.read().await;
        let root = settings.http.root_dir.clone();
        drop(settings);
        let driver_root = request
            .driver_root
            .as_ref()
            .is_some_and(|path| !path.as_os_str().is_empty());
        let inventory = if driver_root {
            Vec::new()
        } else {
            load_managed_driver_inventory(&state.db_pool).await?
        };
        let explicit_ids = request.driver_ids.clone();
        let packages =
            tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<StagedDriverPackage>> {
                let plugin = NetworkDriverInjectionPlugin::new(PathBuf::from(root));
                let selected_ids = if driver_root {
                    Vec::new()
                } else {
                    let packages = plugin.list()?;
                    let mut selected_ids = BTreeSet::new();
                    for (mac, boot_nic_ids, architecture) in inventory {
                        let selected = select_managed_image_driver_ids(
                            &packages,
                            &boot_nic_ids,
                            &[architecture],
                            &[],
                        )
                        .map_err(|error| anyhow::anyhow!("client inventory {mac}: {error}"))?;
                        selected_ids.extend(selected);
                    }
                    selected_ids.extend(explicit_ids);
                    if selected_ids.is_empty() {
                        return Err(anyhow::anyhow!(
                            "no Windows Boot NIC inventory is available; inventory clients before building a managed image"
                        ));
                    }
                    selected_ids.into_iter().collect()
                };
                selected_ids
                    .into_iter()
                    .map(|id| {
                        let source_dir = plugin.package_directory(&id)?;
                        Ok(StagedDriverPackage { id, source_dir })
                    })
                    .collect()
            })
            .await??;
        crate::application::windows_servicing::prepare_managed(
            state.db_pool.clone(),
            Arc::clone(&state.application.iscsi),
            state.config.clone(),
            request,
            packages,
        )
        .await
    })
    .await
    .map_err(|error| internal_message(error.to_string()))?
    .map_err(operation_error)?;
    Ok(Json(result))
}

/// Prepare a Windows assignment with every catalog NIC package matching the
/// recorded client inventory. This task is detached so a closed browser does
/// not cancel a worker that is modifying its private image clone.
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
    let result = tokio::spawn(async move {
        let _guard = state
            .client_mutations
            .lock_resource(WINDOWS_IMAGE_WORKFLOW_RESOURCE)
            .await;
        let settings = state.settings.read().await.clone();
        let profile = settings.windows_servicing;
        let strategy = if profile.driver_install_strategy == "nexboot_boot_time" {
            WindowsDriverInstallStrategy::NexbootBootTime
        } else {
            WindowsDriverInstallStrategy::OfflineDism
        };

        let images = crate::application::image_service::ImageService::new(
            crate::persistence::repositories::image::ImageRepository::new(
                state.db_pool.clone(),
            ),
        );
        let source = images.get(&request.image_name).await?;
        if source.os_type != crate::core::image::OsType::Windows
            || source.kind == crate::core::image::ImageKind::Snapshot
        {
            return Ok(WindowsAssignmentPreparation {
                master: source.name,
                snapshot: request.snapshot,
                prepared: false,
                reused: false,
                already_covered: false,
                adaptation_session: None,
            });
        }
        anyhow::ensure!(
            source.kind == crate::core::image::ImageKind::Master && source.status == "ready",
            "choose a ready public Windows master image before preparing an assignment"
        );
        let snapshot = request
            .snapshot
            .as_deref()
            .context("select a ready snapshot before preparing Windows drivers")?;
        let (snapshot_image, snapshot_name) = snapshot
            .split_once('@')
            .context("Windows driver preparation requires an image@snapshot selection")?;
        anyhow::ensure!(
            snapshot_image == source.name,
            "selected snapshot does not belong to Windows image '{}'",
            source.name
        );
        anyhow::ensure!(
            images.snapshots(&source.id).await?.iter().any(|candidate| {
                candidate.name == snapshot_name && candidate.status == "ready"
            }),
            "selected Windows snapshot is not a ready snapshot of this image"
        );

        let target_mac = request.mac.clone();
        let Some(inventory) = load_assignment_boot_inventory(&state.db_pool, &target_mac).await?
        else {
            anyhow::bail!("no Boot NIC inventory is recorded for client MAC '{target_mac}'");
        };
        let root = settings.http.root_dir.clone();
        // One client, one revision: the scope carries this client's own adapter
        // IDs and device instance paths. Another machine with the same NIC
        // family has a different instance path and therefore a different
        // revision hash, so it never reuses this client's armed image.
        let (scope, packages) = tokio::task::spawn_blocking(move || {
            let plugin = NetworkDriverInjectionPlugin::new(PathBuf::from(root));
            let catalog = plugin.list()?;
            let scope = assignment_preparation_scope(&catalog, &inventory, strategy)?;
            let packages = scope
                .package_ids
                .iter()
                .map(|id| {
                    Ok(StagedDriverPackage {
                        id: id.clone(),
                        source_dir: plugin.package_directory(id)?,
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>((scope, packages))
        })
        .await
        .context("driver catalog selection worker failed")?
        .with_context(|| {
            if strategy == WindowsDriverInstallStrategy::NexbootBootTime {
                "Boot NIC coverage was not confirmed. Import a matching network driver pack, then open Verified Image Factory and choose Adapt existing Windows image; NexBoot mode does not use a remote Windows worker"
            } else {
                "could not select Boot NIC driver packages"
            }
        })?;

        let ClientPreparationScope {
            boot_nic_ids,
            boot_nic_groups: shared_boot_nic_groups,
            package_ids,
            boot_arm,
            ..
        } = scope;
        let planned = crate::application::windows_servicing::plan_driver_revision_with_scope(
            &source.id,
            snapshot_name,
            &package_ids,
            strategy,
            &boot_nic_ids,
            &crate::infrastructure::pxe::boot_arm_policy_digest(&boot_arm),
        );

        let repository = crate::persistence::repositories::image::ImageRepository::new(
            state.db_pool.clone(),
        );
        if let Some(existing) = repository
            .find_driver_revision_by_hash(&source.id, snapshot_name, &planned.driver_set_hash)
            .await?
        {
            match existing.status {
                crate::core::image::DriverRevisionStatus::AwaitingTest
                | crate::core::image::DriverRevisionStatus::Ready => {
                    let candidate_id = existing
                        .revision_image_id
                        .context("prepared Windows revision has no image")?;
                    let (master, snapshot_name) =
                        reusable_revision_snapshot(&state.db_pool, &candidate_id).await?;
                    return Ok(WindowsAssignmentPreparation {
                        snapshot: Some(format!("{master}@{snapshot_name}")),
                        master,
                        prepared: true,
                        reused: true,
                        already_covered: false,
                        adaptation_session: None,
                    });
                }
                crate::core::image::DriverRevisionStatus::Preparing => {
                    anyhow::bail!(
                        "an identical Windows driver revision has been preparing since {}; wait for that build to finish, or restart the diskless-manager service to abandon an interrupted one",
                        existing.updated_at.to_rfc3339()
                    );
                }
                crate::core::image::DriverRevisionStatus::Failed => {}
            }
        }

        // NexBoot-style preparation uses a client-bound WinPE adaptation job
        // for uncovered NICs, never an implicit SSH-worker fallback. Start that
        // job automatically so assigning an uncovered image does not require a
        // separate Verified Image Factory trip. A startup script cannot install
        // the driver needed to reach the boot disk.
        if strategy == WindowsDriverInstallStrategy::NexbootBootTime {
            let normalized = normalize_mac(&target_mac);
            let client: Option<(String, Option<String>)> = client::id_and_media_by_normalized_mac(&state.db_pool, &normalized).await
            .context("failed to load the client for automatic Boot NIC adaptation")?;
            let Some((client_id, client_media)) = client else {
                anyhow::bail!(
                    "this Windows snapshot requires Boot NIC adaptation before assignment; add the client first, then assign the image so the adaptation job can be bound to it"
                );
            };
            let media_id = match client_media.filter(|id| !id.is_empty()) {
                Some(id) => id,
                None => InstallerMediaRepository::new(state.db_pool.clone())
                    .list()
                    .await?
                    .into_iter()
                    .filter(|media| {
                        media.media_type == InstallerMediaType::WindowsIso
                            && media.validation_state == StructuralValidationState::Valid
                    })
                    .min_by_key(|media| (!media.is_default, media.display_name.clone()))
                    .map(|media| media.id)
                    .context(
                        "no valid Windows installer media is available for automatic Boot NIC adaptation",
                    )?,
            };
            let revision = crate::application::windows_servicing::ensure_managed_revision_with_scope(
                &state.db_pool,
                &source.id,
                snapshot_name,
                &package_ids,
                strategy,
                &boot_nic_ids,
                &crate::infrastructure::pxe::boot_arm_policy_digest(&boot_arm),
            )
            .await?;
            anyhow::ensure!(
                revision.status == crate::core::image::DriverRevisionStatus::Preparing,
                "matching Windows driver revision changed while adaptation was starting"
            );
            let session_result = InstallationService::new(state.clone())
                .create(
                    client_id,
                    CreateInstallation {
                        recipe: "windows".into(),
                        media_id,
                        image_name: Some(format!("adapt-{}", uuid::Uuid::new_v4().simple())),
                        size_gb: None,
                        source_image_id: Some(source.id.clone()),
                        source_snapshot: Some(snapshot_name.to_string()),
                        assign_on_ready: true,
                        confirm_erase: true,
                        username: None,
                        password_hash: None,
                        shared_driver_revision_id: Some(revision.id.clone()),
                        shared_boot_nic_groups: Some(shared_boot_nic_groups),
                        expected_boot_nic_instance: boot_arm.expected_boot_nic_instances.first().cloned(),
                        shared_boot_driver_ids: Some(package_ids.clone()),
                    },
                )
                .await;
            let session = match session_result {
                Ok(session) => session,
                Err(error) => {
                    match installation::has_revision_in_configuration(&state.db_pool, &revision.id).await
                    {
                        Ok(false) => {
                            if let Err(mark_error) = crate::application::windows_servicing::fail_managed_revision(&state.db_pool, &revision.id).await {
                                tracing::warn!(revision_id = %revision.id, %mark_error, "failed to abandon Windows revision after adaptation session creation failed");
                            }
                        }
                        Ok(true) => {}
                        Err(check_error) => tracing::warn!(revision_id = %revision.id, %check_error, "could not determine whether failed adaptation session retained its Windows revision"),
                    }
                    return Err(error).with_context(|| {
                    format!(
                        "could not start Boot NIC adaptation for client '{target_mac}'; power the client off and retry"
                    )
                    });
                }
            };
            return Ok(WindowsAssignmentPreparation {
                master: source.name,
                snapshot: request.snapshot,
                prepared: false,
                reused: false,
                already_covered: false,
                adaptation_session: Some(session.id),
            });
        }
        // Reusing a published revision never needs a servicing worker. The
        // legacy offline-DISM path may explicitly use a configured worker.
        if !profile.is_configured() {
            anyhow::bail!(
                "the selected snapshot has no confirmed Boot NIC driver coverage or reusable driver revision; prepare this NIC in WinPE and publish a new snapshot, or configure a Windows servicing worker in System Settings"
            );
        }
        let helper = profile.helper_executable_path.trim().to_owned();
        let preparation =
            crate::application::windows_servicing::ManagedWindowsPreparationRequest {
                worker: RemoteWindowsCapabilitiesRequest {
                    host: profile.worker_host,
                    username: profile.worker_username,
                    password: None,
                    executable_path: (!helper.is_empty()).then_some(helper),
                },
                image_id: source.id,
                source_snapshot: snapshot_name.to_owned(),
                new_name: format!("auto-serviced-{}", uuid::Uuid::new_v4().simple()),
                portal: profile.iscsi_portal,
                driver_ids: package_ids,
                boot_nic_ids,
                driver_root: None,
                commit: true,
                report_server_url: Some(profile.report_server_url),
                boot_arm,
                driver_install_strategy: strategy,
                personalization: None,
            };
        preparation.validate()?;
        let prepared = crate::application::windows_servicing::prepare_managed(
            state.db_pool.clone(),
            Arc::clone(&state.application.iscsi),
            state.config.clone(),
            preparation,
            packages,
        )
        .await?;
        let master = prepared
            .image
            .context("Windows servicing completed without publishing an image")?
            .name;
        let snapshot = prepared
            .snapshot
            .context("Windows servicing completed without publishing a snapshot")?;
        Ok(WindowsAssignmentPreparation {
            master: master.clone(),
            snapshot: Some(format!("{master}@{}", snapshot.name)),
            prepared: true,
            reused: false,
            already_covered: false,
            adaptation_session: None,
        })
    })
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

async fn reusable_revision_snapshot(
    pool: &sqlx::SqlitePool,
    revision_image_id: &str,
) -> anyhow::Result<(String, String)> {
    let rows: Vec<(String, String)> = image::prepared_windows_snapshots(pool, revision_image_id)
        .await
        .context("failed to read prepared Windows revision snapshot")?;
    anyhow::ensure!(
        rows.len() == 1,
        "prepared Windows revision must have one ready servicing snapshot"
    );
    rows.into_iter()
        .next()
        .context("prepared Windows revision snapshot query returned no row")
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
    state
        .application
        .provisioning
        .assign_pending_boot_test_client(
            client.id.as_str(),
            &candidate_master,
            &candidate_snapshot,
            storage_spec,
            &settings.dhcp.next_server_ip,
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
mod automatic_assignment_tests {
    use super::{
        assignment_preparation_scope, load_assignment_boot_inventory,
        load_managed_driver_inventory, reusable_revision_snapshot, AssignmentBootInventory,
    };
    use crate::infrastructure::pxe::{
        boot_arm_config_for_nics, boot_arm_policy_digest, build_windows_boot_arm_plan,
        critical_device_for_boot_nic, NetworkDriverPackage, RegistryArmChange,
        WindowsBootInventory, WindowsDriverInstallStrategy,
    };
    use sqlx::sqlite::SqlitePoolOptions;

    // One driver family, two machines: the INF and hardware IDs match, but the
    // PCI location and the Enum instance path do not.
    const REALTEK_IDS: &str = "PCI\\VEN_10EC&DEV_8125";
    const REALTEK_INSTANCE_A: &str =
        "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05\\4&11583659&0&10";
    const REALTEK_INSTANCE_B: &str =
        "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05\\4&2A3B4C5D&0&00E0";

    fn realtek_package() -> NetworkDriverPackage {
        serde_json::from_value(serde_json::json!({
            "id": "realtek",
            "name": "Realtek",
            "service_name": "rt640x64",
            "inf_files": ["rt640x64.inf"],
            "architectures": ["x64"],
            "hardware_ids": [REALTEK_IDS],
            "compatible_ids": [REALTEK_IDS],
            "catalog_files": ["rt640x64.cat"],
            "imported_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    fn client_inventory(instance: &str) -> AssignmentBootInventory {
        AssignmentBootInventory {
            boot_nic_ids: vec![REALTEK_IDS.to_string()],
            architecture: "x64".to_string(),
            boot_nic_instance_ids: vec![instance.to_string()],
        }
    }

    fn planned_revision(
        inventory: &AssignmentBootInventory,
        strategy: WindowsDriverInstallStrategy,
    ) -> crate::core::image::ImageDriverRevision {
        use crate::application::windows_servicing::plan_driver_revision_with_scope;
        let packages = vec![realtek_package()];
        let scope = assignment_preparation_scope(&packages, inventory, strategy).unwrap();
        plan_driver_revision_with_scope(
            "source",
            "source-snapshot",
            &scope.package_ids,
            strategy,
            &scope.boot_nic_ids,
            &boot_arm_policy_digest(&scope.boot_arm),
        )
    }

    /// Image state for the plan tests: one installed Realtek adapter from the
    /// capture machine, so the plan has a network-class key to bind to. Neither
    /// test client's own PCI location is in the image.
    fn image_with_donor_adapter() -> WindowsBootInventory {
        let donor = "ven_10ec&dev_8125&subsys_b0021f4c&rev_05";
        let mut enum_pci_services = std::collections::BTreeMap::new();
        enum_pci_services.insert(donor.to_string(), ["rt640x64".to_string()].into());
        let mut enum_pci_driver_classes = std::collections::BTreeMap::new();
        enum_pci_driver_classes.insert(
            donor.to_string(),
            "{4d36e972-e325-11ce-bfc1-08002be10318}\\0001".to_string(),
        );
        WindowsBootInventory {
            active_control_set: "ControlSet001".into(),
            native_nic_services: vec!["rt640x64".into()],
            selected_nic_services: vec!["rt640x64".into()],
            existing_services: vec!["rt640x64".into(), "iScsiPrt".into(), "Tcpip".into()],
            driver_services: vec!["rt640x64".into(), "iScsiPrt".into()],
            driver_boot_flags: Default::default(),
            hive_dirty: false,
            msiscsi_image_path: None,
            wfp_lwf_start: None,
            wfp_lwf_start_override: None,
            enum_pci_devices: vec![donor.into()],
            // The capture machine's PCI location, which is neither test
            // client's own instance.
            enum_pci_instance_paths: vec![format!("{donor}\\4&D1E2F3A4&0&30")],
            enum_pci_services,
            enum_pci_driver_classes,
            critical_device_database: Vec::new(),
        }
    }

    /// Staged registry changes the strategy's worker would write for one
    /// client, built from that client's own preparation scope.
    fn staged_identity_changes(
        inventory: &AssignmentBootInventory,
        strategy: WindowsDriverInstallStrategy,
    ) -> Vec<RegistryArmChange> {
        let packages = vec![realtek_package()];
        let scope = assignment_preparation_scope(&packages, inventory, strategy).unwrap();
        build_windows_boot_arm_plan(&image_with_donor_adapter(), &scope.boot_arm)
            .unwrap()
            .changes
    }

    fn staged_instance_keys(changes: &[RegistryArmChange]) -> Vec<String> {
        changes
            .iter()
            .filter(|change| change.key.contains("\\Enum\\PCI\\"))
            .map(|change| change.key.to_ascii_lowercase())
            .collect()
    }

    #[test]
    fn boot_binding_prefers_the_matching_board_and_revision_over_a_generic_package() {
        let mut generic = realtek_package();
        generic.id = "a-generic".into();
        let mut board = realtek_package();
        board.id = "z-board".into();
        board.hardware_ids = vec![format!("{REALTEK_IDS}&SUBSYS_B0021F4C&REV_05")];
        board.compatible_ids.clear();
        board.service_name = Some("boardnic".into());
        let packages = [generic, board];
        let mut inventory = client_inventory(REALTEK_INSTANCE_A);
        inventory.boot_nic_ids = vec![
            packages[1].hardware_ids[0].clone(),
            format!("{REALTEK_IDS}&SUBSYS_B0021F4C"),
        ];
        let scope = assignment_preparation_scope(
            &packages,
            &inventory,
            WindowsDriverInstallStrategy::NexbootBootTime,
        )
        .unwrap();
        assert_eq!(
            scope.boot_arm.critical_device_boot_nics[0].service,
            "boardnic"
        );
        inventory.boot_nic_ids[0] = inventory.boot_nic_ids[0].replace("REV_05", "REV_06");
        inventory.boot_nic_instance_ids[0] = REALTEK_INSTANCE_A.replace("REV_05", "REV_06");
        let fallback = assignment_preparation_scope(
            &packages,
            &inventory,
            WindowsDriverInstallStrategy::NexbootBootTime,
        )
        .unwrap();
        assert_eq!(fallback.package_ids, ["a-generic"]);
        assert_eq!(
            fallback.boot_arm.critical_device_boot_nics[0].service,
            "rt640x64"
        );
    }

    #[test]
    fn clients_that_share_a_nic_family_get_distinct_prepared_revisions() {
        let packages = vec![realtek_package()];
        let client_a = assignment_preparation_scope(
            &packages,
            &client_inventory(REALTEK_INSTANCE_A),
            WindowsDriverInstallStrategy::NexbootBootTime,
        )
        .unwrap();
        let client_b = assignment_preparation_scope(
            &packages,
            &client_inventory(REALTEK_INSTANCE_B),
            WindowsDriverInstallStrategy::NexbootBootTime,
        )
        .unwrap();

        // Same driver family, same package set, same hardware IDs.
        assert_eq!(client_a.package_ids, client_b.package_ids);
        assert_eq!(client_a.boot_nic_ids, client_b.boot_nic_ids);
        // Each scope carries its own machine identity.
        assert_eq!(
            client_a.boot_arm.expected_boot_nic_instances,
            vec![REALTEK_INSTANCE_A.to_string()]
        );
        assert_eq!(
            client_b.boot_arm.expected_boot_nic_instances,
            vec![REALTEK_INSTANCE_B.to_string()]
        );
        assert!(boot_arm_policy_digest(&client_a.boot_arm).contains("nic_instances=pci\\ven_10ec"));
        assert_ne!(
            boot_arm_policy_digest(&client_a.boot_arm),
            boot_arm_policy_digest(&client_b.boot_arm),
            "the client's own device instance must be part of the boot contract"
        );

        for strategy in [
            WindowsDriverInstallStrategy::NexbootBootTime,
            WindowsDriverInstallStrategy::OfflineDism,
        ] {
            let revision_a = planned_revision(&client_inventory(REALTEK_INSTANCE_A), strategy);
            let revision_b = planned_revision(&client_inventory(REALTEK_INSTANCE_B), strategy);
            assert_ne!(
                revision_a.driver_set_hash, revision_b.driver_set_hash,
                "two clients on one image must not share an armed revision ({strategy:?})"
            );
        }
    }

    /// Both preparation strategies must hand the client a revision that stages
    /// that client's own device instance. The assertion reads the registry
    /// changes the strategy's worker would write, not only the revision hash.
    #[test]
    fn both_strategies_stage_each_clients_own_device_instance() {
        // The instance path already carries the `PCI\` bus prefix.
        let instance_a = format!(
            "controlset001\\enum\\pci\\{}",
            REALTEK_INSTANCE_A
                .strip_prefix("PCI\\")
                .unwrap()
                .to_ascii_lowercase()
        );
        let instance_b = format!(
            "controlset001\\enum\\pci\\{}",
            REALTEK_INSTANCE_B
                .strip_prefix("PCI\\")
                .unwrap()
                .to_ascii_lowercase()
        );
        for strategy in [
            WindowsDriverInstallStrategy::NexbootBootTime,
            WindowsDriverInstallStrategy::OfflineDism,
        ] {
            let changes_a =
                staged_identity_changes(&client_inventory(REALTEK_INSTANCE_A), strategy);
            let changes_b =
                staged_identity_changes(&client_inventory(REALTEK_INSTANCE_B), strategy);
            let keys_a = staged_instance_keys(&changes_a);
            let keys_b = staged_instance_keys(&changes_b);
            assert!(
                keys_a.iter().any(|key| key.ends_with(&instance_a)),
                "{strategy:?} did not stage client A's device instance: {keys_a:?}"
            );
            assert!(
                !keys_a.iter().any(|key| key.ends_with(&instance_b)),
                "{strategy:?} staged another client's device instance for A"
            );
            assert!(
                keys_b.iter().any(|key| key.ends_with(&instance_b)),
                "{strategy:?} did not stage client B's device instance: {keys_b:?}"
            );
            assert!(
                !keys_b.iter().any(|key| key.ends_with(&instance_a)),
                "{strategy:?} staged another client's device instance for B"
            );
            // The staged instance carries the driver binding that makes it
            // bootable, taken from the image's own installed adapter.
            for changes in [&changes_a, &changes_b] {
                let names: Vec<&str> = changes
                    .iter()
                    .filter(|change| change.key.contains("\\Enum\\PCI\\"))
                    .map(|change| change.name.as_str())
                    .collect();
                assert!(names.contains(&"HardwareID"), "{names:?}");
                assert!(names.contains(&"Service"), "{names:?}");
                assert!(names.contains(&"ClassGUID"), "{names:?}");
                assert!(names.contains(&"Driver"), "{names:?}");
            }
        }
    }

    /// `offline_dism` must refuse an image that has no installed adapter to
    /// bind the client's instance to, instead of publishing a revision that
    /// cannot start that NIC before the iSCSI root.
    #[test]
    fn offline_dism_refuses_an_image_without_a_driver_binding_for_the_instance() {
        let packages = vec![realtek_package()];
        let mut image = image_with_donor_adapter();
        image.enum_pci_services.clear();
        image.enum_pci_driver_classes.clear();
        image.enum_pci_devices.clear();
        image.enum_pci_instance_paths.clear();

        let scope = assignment_preparation_scope(
            &packages,
            &client_inventory(REALTEK_INSTANCE_A),
            WindowsDriverInstallStrategy::OfflineDism,
        )
        .unwrap();
        let error = build_windows_boot_arm_plan(&image, &scope.boot_arm).unwrap_err();
        assert!(
            format!("{error:#}").contains("no installed rt640x64 adapter"),
            "{error:#}"
        );

        // The WinPE adaptation strategy writes the identity from the live
        // adapter, so it plans without a donor instead of failing.
        let scope = assignment_preparation_scope(
            &packages,
            &client_inventory(REALTEK_INSTANCE_A),
            WindowsDriverInstallStrategy::NexbootBootTime,
        )
        .unwrap();
        assert!(build_windows_boot_arm_plan(&image, &scope.boot_arm).is_ok());
    }

    /// A client with no recorded device instance must get an actionable
    /// failure, never a driver-family-only revision.
    #[test]
    fn preparation_refuses_a_client_without_a_recorded_device_instance() {
        let packages = vec![realtek_package()];
        let mut inventory = client_inventory(REALTEK_INSTANCE_A);
        inventory.boot_nic_instance_ids.clear();
        for strategy in [
            WindowsDriverInstallStrategy::NexbootBootTime,
            WindowsDriverInstallStrategy::OfflineDism,
        ] {
            let error = assignment_preparation_scope(&packages, &inventory, strategy).unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains("no Boot NIC device instance is recorded")
                    && message.contains("WinPE inventory boot"),
                "{message}"
            );
        }
    }

    #[test]
    fn preparation_refuses_another_clients_device_instance() {
        let packages = vec![realtek_package()];
        let mut inventory = client_inventory(REALTEK_INSTANCE_A);
        inventory.boot_nic_instance_ids =
            vec!["PCI\\VEN_8086&DEV_15F3\\3&11583659&0&FE".to_string()];
        let error = assignment_preparation_scope(
            &packages,
            &inventory,
            WindowsDriverInstallStrategy::OfflineDism,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("does not match any armed Boot NIC hardware ID"),
            "{error:#}"
        );
    }

    #[test]
    fn preparation_requires_a_driver_package_for_the_assigning_client() {
        let packages = vec![realtek_package()];
        let mut inventory = client_inventory(REALTEK_INSTANCE_A);
        inventory.boot_nic_ids = vec!["PCI\\VEN_9999&DEV_9999".to_string()];
        let error = assignment_preparation_scope(
            &packages,
            &inventory,
            WindowsDriverInstallStrategy::OfflineDism,
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("VEN_9999&DEV_9999"),
            "{error:#}"
        );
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

    /// The hash scope orders and normalizes IDs so a re-read of the same
    /// inventory is stable, and a changed adapter or policy is not.
    #[test]
    fn prepared_revision_is_scoped_to_the_shared_boot_nic_set() {
        use crate::application::windows_servicing::plan_driver_revision_with_scope;
        use crate::infrastructure::pxe::WindowsDriverInstallStrategy;

        let packages = vec!["realtek".to_string()];
        let first = plan_driver_revision_with_scope(
            "img",
            "snap",
            &packages,
            WindowsDriverInstallStrategy::OfflineDism,
            &[
                "PCI\\VEN_8086&DEV_15F3".into(),
                "PCI\\VEN_10EC&DEV_8125&SUBSYS_7D991462&REV_05".into(),
                "PCI\\VEN_10EC&DEV_8125".into(),
            ],
            "",
        );
        let same = plan_driver_revision_with_scope(
            "img",
            "snap",
            &packages,
            WindowsDriverInstallStrategy::OfflineDism,
            &[
                "pci\\ven_10ec&dev_8125".into(),
                "PCI\\VEN_10EC&DEV_8125&SUBSYS_7D991462&REV_05".into(),
                "PCI\\VEN_8086&DEV_15F3".into(),
            ],
            "",
        );
        let other = plan_driver_revision_with_scope(
            "img",
            "snap",
            &packages,
            WindowsDriverInstallStrategy::OfflineDism,
            &["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            "",
        );
        let other_policy = plan_driver_revision_with_scope(
            "img",
            "snap",
            &packages,
            WindowsDriverInstallStrategy::OfflineDism,
            &[
                "PCI\\VEN_10EC&DEV_8125&SUBSYS_7D991462&REV_05".into(),
                "PCI\\VEN_10EC&DEV_8125".into(),
            ],
            "disk_timeout=1;task_offload=1;crash_dump=0;paging_files=0;wfp_lwf=1;cddb=",
        );
        assert_eq!(first.driver_set_hash, same.driver_set_hash);
        assert_ne!(first.driver_set_hash, other.driver_set_hash);
        assert_ne!(
            first.driver_set_hash, other_policy.driver_set_hash,
            "a different boot-arm policy must not reuse the same revision"
        );
    }

    #[test]
    fn assignment_arms_multiple_client_boot_nics_in_one_image() {
        let packages: Vec<NetworkDriverPackage> = serde_json::from_value(serde_json::json!([
            {
                "id": "realtek",
                "name": "Realtek",
                "service_name": "rt640x64",
                "inf_files": ["rt640x64.inf"],
                "architectures": ["x64"],
                "hardware_ids": ["PCI\\VEN_10EC&DEV_8125"],
                "compatible_ids": ["PCI\\VEN_10EC&DEV_8125"],
                "catalog_files": ["rt640x64.cat"],
                "imported_at": "2026-01-01T00:00:00Z"
            },
            {
                "id": "intel",
                "name": "Intel",
                "service_name": "e2fexpress",
                "inf_files": ["e2fexpress.inf"],
                "architectures": ["x64"],
                "hardware_ids": ["PCI\\VEN_8086&DEV_15F3"],
                "catalog_files": ["e2fexpress.cat"],
                "imported_at": "2026-01-01T00:00:00Z"
            }
        ]))
        .unwrap();
        let groups = vec![
            vec![
                "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".to_string(),
                "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C".to_string(),
                "PCI\\VEN_10EC&DEV_8125".to_string(),
            ],
            vec!["PCI\\VEN_8086&DEV_15F3".to_string()],
        ];
        let selected = vec!["intel".to_string(), "realtek".to_string()];
        let config = boot_arm_config_for_nics(&packages, &selected, &groups).unwrap();
        assert_eq!(config.expected_boot_nic_groups.len(), 2);
        assert!(config.require_boot_nic_binding);
        assert!(
            config.disable_task_offload,
            "assignments must service with TCP task offload disabled"
        );
        assert!(
            config.stabilize_nic_driver_defaults,
            "assignments must service NIC stability defaults"
        );
        assert_eq!(config.critical_device_boot_nics.len(), 2);
        assert!(config
            .critical_device_boot_nics
            .iter()
            .any(|entry| entry.service == "rt640x64"
                && entry
                    .hardware_ids
                    .contains(&"PCI\\VEN_10EC&DEV_8125".to_string())
                && entry.hardware_ids.len() == 3));
        assert!(config
            .critical_device_boot_nics
            .iter()
            .any(|entry| entry.service == "e2fexpress"
                && entry.hardware_ids == ["PCI\\VEN_8086&DEV_15F3"]));
        let mut duplicate_groups = groups.clone();
        duplicate_groups.push(groups[0].clone());
        let deduplicated =
            boot_arm_config_for_nics(&packages, &selected, &duplicate_groups).unwrap();
        assert_eq!(
            deduplicated.expected_boot_nic_groups,
            config.expected_boot_nic_groups
        );
        assert_eq!(
            crate::infrastructure::pxe::boot_arm_policy_digest(&deduplicated),
            crate::infrastructure::pxe::boot_arm_policy_digest(&config)
        );

        let instance_id = "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05\\4&11583659&0&10";
        let critical = critical_device_for_boot_nic(
            &packages,
            &["realtek".to_string()],
            &[instance_id.to_string()],
        )
        .unwrap();
        assert!(!critical.hardware_ids[0].contains("11583659"));
        let adaptation = boot_arm_config_for_nics(
            &packages,
            &["realtek".to_string()],
            &[vec![instance_id.to_string()]],
        )
        .unwrap();
        assert_eq!(
            adaptation.expected_boot_nic_ids,
            vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05"]
        );

        let mut subsystem_only = packages;
        subsystem_only[0].hardware_ids = vec![groups[0][1].clone()];
        let critical =
            critical_device_for_boot_nic(&subsystem_only, &selected, &groups[0]).unwrap();
        assert_eq!(critical.hardware_ids, groups[0]);

        subsystem_only[0].compatible_ids.clear();
        let critical =
            critical_device_for_boot_nic(&subsystem_only, &selected, &groups[0]).unwrap();
        assert_eq!(critical.hardware_ids, groups[0][..2]);
    }

    #[test]
    fn ambiguous_driver_service_metadata_never_maps_a_boot_nic_to_the_first_service() {
        let packages: Vec<NetworkDriverPackage> = serde_json::from_value(serde_json::json!([
            {
                "id":"combined", "name":"Combined NIC pack", "service_name":"net_a",
                "service_names":["net_a", "net_b"],
                "associated_service_names":["net_a", "net_b"],
                "inf_files":["combined.inf"], "architectures":["x64"],
                "hardware_ids":["PCI\\VEN_1234&DEV_0001", "PCI\\VEN_1234&DEV_0002"],
                "catalog_files":["combined.cat"], "imported_at":"2026-01-01T00:00:00Z"
            }
        ]))
        .unwrap();

        assert!(critical_device_for_boot_nic(
            &packages,
            &["combined".into()],
            &["PCI\\VEN_1234&DEV_0001".into()]
        )
        .is_none());
    }

    #[tokio::test]
    async fn assignment_prefers_verified_client_report_to_stale_preboot_inventory() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE clients (id TEXT PRIMARY KEY, mac TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE windows_driver_reports (client_id TEXT, boot_nic_ids TEXT, architecture TEXT, boot_nic_instance_id TEXT, reported_at TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE windows_nic_inventory (mac TEXT, boot_nic_ids TEXT, architecture TEXT, boot_nic_instance_id TEXT, observed_at TEXT)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO clients (id, mac) VALUES ('client-1', '02:00:00:00:00:01')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO windows_driver_reports (client_id, boot_nic_ids, architecture, boot_nic_instance_id, reported_at) VALUES ('client-1', ?, 'x64', ?, ?)")
            .bind(serde_json::json!(["PCI\\VEN_1234&DEV_0002"]).to_string())
            .bind("PCI\\VEN_1234&DEV_0002\\3&11583659&0&FE")
            .bind("2026-12-10T08:00:00+00:00")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO windows_nic_inventory (mac, boot_nic_ids, architecture, observed_at) VALUES ('02:00:00:00:00:01', '[\"PCI\\\\VEN_1234&DEV_0001\"]', 'x64', ?)")
            .bind("2026-12-09T08:00:00+00:00")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO windows_nic_inventory (mac, boot_nic_ids, architecture) VALUES ('02:00:00:00:00:99', '[\"PCI\\\\VEN_9999&DEV_9999\"]', 'x64')")
            .execute(&pool)
            .await
            .unwrap();

        let inventory = load_assignment_boot_inventory(&pool, "02-00-00-00-00-01")
            .await
            .unwrap()
            .unwrap();

        assert_eq!(inventory.boot_nic_ids, vec!["PCI\\VEN_1234&DEV_0002"]);
        assert_eq!(inventory.architecture, "x64");
        // The verified report's own device instance travels with the
        // inventory, so preparation can arm this machine and not its family.
        assert_eq!(
            inventory.boot_nic_instance_ids,
            vec!["PCI\\VEN_1234&DEV_0002\\3&11583659&0&FE".to_string()]
        );

        let managed_inventory = load_managed_driver_inventory(&pool).await.unwrap();
        assert_eq!(managed_inventory.len(), 2);
        assert_eq!(managed_inventory[0].0, "02:00:00:00:00:01");
        assert_eq!(managed_inventory[0].1, vec!["PCI\\VEN_1234&DEV_0002"]);
        assert_eq!(managed_inventory[1].0, "02:00:00:00:00:99");
        assert_eq!(managed_inventory[1].1, vec!["PCI\\VEN_9999&DEV_9999"]);
    }

    /// A WinPE inventory captured after the last Windows report describes the
    /// machine's current adapter and must win, or re-preparing after an
    /// adapter change arms the old PCI location and fails at boot.
    #[tokio::test]
    async fn assignment_prefers_newer_preboot_inventory_to_stale_client_report() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE clients (id TEXT PRIMARY KEY, mac TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE windows_driver_reports (client_id TEXT, boot_nic_ids TEXT, architecture TEXT, boot_nic_instance_id TEXT, reported_at TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE windows_nic_inventory (mac TEXT, boot_nic_ids TEXT, architecture TEXT, boot_nic_instance_id TEXT, observed_at TEXT)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO clients (id, mac) VALUES ('client-1', '02:00:00:00:00:01')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO windows_driver_reports (client_id, boot_nic_ids, architecture, boot_nic_instance_id, reported_at) VALUES ('client-1', ?, 'x64', ?, ?)")
            .bind(serde_json::json!(["PCI\\VEN_1234&DEV_0001"]).to_string())
            .bind("PCI\\VEN_1234&DEV_0001\\3&11583659&0&AA")
            .bind("2026-12-09T08:00:00+00:00")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO windows_nic_inventory (mac, boot_nic_ids, architecture, boot_nic_instance_id, observed_at) VALUES ('02:00:00:00:00:01', ?, 'x64', ?, ?)")
            .bind(serde_json::json!(["PCI\\VEN_1234&DEV_0002"]).to_string())
            .bind("PCI\\VEN_1234&DEV_0002\\3&11583659&0&FE")
            .bind("2026-12-10T08:00:00+00:00")
            .execute(&pool)
            .await
            .unwrap();

        let inventory = load_assignment_boot_inventory(&pool, "02-00-00-00-00-01")
            .await
            .unwrap()
            .unwrap();

        assert_eq!(inventory.boot_nic_ids, vec!["PCI\\VEN_1234&DEV_0002"]);
        assert_eq!(
            inventory.boot_nic_instance_ids,
            vec!["PCI\\VEN_1234&DEV_0002\\3&11583659&0&FE".to_string()]
        );
    }

    /// Two clients that share one Windows image and one NIC family still get
    /// separate revisions, because each revision carries that client's own PCI
    /// location. Re-preparing one client must reuse its own revision and leave
    /// the other client's revision untouched.
    #[tokio::test]
    async fn two_clients_on_one_image_get_separate_revisions_without_cross_invalidation() {
        two_clients_on_one_image_keep_separate_revisions(
            WindowsDriverInstallStrategy::NexbootBootTime,
        )
        .await;
    }

    /// The same isolation must hold for `offline_dism`, which stages the
    /// device instance from the image instead of from a live adapter.
    #[tokio::test]
    async fn two_clients_on_one_image_get_separate_revisions_offline_dism() {
        two_clients_on_one_image_keep_separate_revisions(WindowsDriverInstallStrategy::OfflineDism)
            .await;
    }

    async fn two_clients_on_one_image_keep_separate_revisions(
        strategy: WindowsDriverInstallStrategy,
    ) {
        use crate::application::windows_servicing::{
            ensure_managed_revision_with_scope, publish_managed_revision,
        };
        use crate::core::image::{DriverRevisionStatus, Image, ImageFormat, ImageKind, OsType};
        use crate::persistence::repositories::image::ImageRepository;

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let repository = ImageRepository::new(pool.clone());
        let now = chrono::Utc::now();
        for image in [
            Image {
                id: "source".into(),
                name: "tank/image/windows".into(),
                kind: ImageKind::Master,
                os_type: OsType::Windows,
                size_gb: 50,
                path: "/dev/zvol/tank/image/windows".into(),
                format: ImageFormat::Raw,
                status: "ready".into(),
                description: None,
                parent_id: None,
                source_snapshot: None,
                checksum: None,
                is_default: false,
                created_at: now,
                updated_at: now,
            },
            Image {
                id: "published".into(),
                name: "tank/image/published".into(),
                kind: ImageKind::Master,
                os_type: OsType::Windows,
                size_gb: 50,
                path: "/dev/zvol/tank/image/published".into(),
                format: ImageFormat::Raw,
                status: "ready".into(),
                description: None,
                parent_id: None,
                source_snapshot: None,
                checksum: None,
                is_default: false,
                created_at: now,
                updated_at: now,
            },
            Image {
                id: "published-snapshot".into(),
                name: "serviced-adaptation".into(),
                kind: ImageKind::Snapshot,
                os_type: OsType::Windows,
                size_gb: 50,
                path: "/dev/zvol/tank/image/published".into(),
                format: ImageFormat::Raw,
                status: "ready".into(),
                description: None,
                parent_id: Some("published".into()),
                source_snapshot: None,
                checksum: None,
                is_default: false,
                created_at: now,
                updated_at: now,
            },
        ] {
            repository.insert(&image).await.unwrap();
        }

        let packages = vec![realtek_package()];
        let client_a = assignment_preparation_scope(
            &packages,
            &client_inventory(REALTEK_INSTANCE_A),
            strategy,
        )
        .unwrap();
        let client_b = assignment_preparation_scope(
            &packages,
            &client_inventory(REALTEK_INSTANCE_B),
            strategy,
        )
        .unwrap();
        // Each client's worker stages its own device instance for this
        // strategy, so the published revision is valid for that machine.
        for (scope, instance) in [
            (&client_a, REALTEK_INSTANCE_A),
            (&client_b, REALTEK_INSTANCE_B),
        ] {
            let changes = build_windows_boot_arm_plan(&image_with_donor_adapter(), &scope.boot_arm)
                .unwrap()
                .changes;
            let keys = staged_instance_keys(&changes);
            // The instance path already carries the `PCI\` bus prefix.
            let own = format!(
                "controlset001\\enum\\pci\\{}",
                instance.strip_prefix("PCI\\").unwrap().to_ascii_lowercase()
            );
            let other = if instance == REALTEK_INSTANCE_A {
                REALTEK_INSTANCE_B
            } else {
                REALTEK_INSTANCE_A
            };
            let other = format!(
                "controlset001\\enum\\pci\\{}",
                other.strip_prefix("PCI\\").unwrap().to_ascii_lowercase()
            );
            assert!(keys.iter().any(|key| key.ends_with(&own)), "{keys:?}");
            assert!(!keys.iter().any(|key| key.ends_with(&other)), "{keys:?}");
        }
        let revision_a = ensure_managed_revision_with_scope(
            &pool,
            "source",
            "source-snapshot",
            &client_a.package_ids,
            strategy,
            &client_a.boot_nic_ids,
            &boot_arm_policy_digest(&client_a.boot_arm),
        )
        .await
        .unwrap();
        let revision_b = ensure_managed_revision_with_scope(
            &pool,
            "source",
            "source-snapshot",
            &client_b.package_ids,
            strategy,
            &client_b.boot_nic_ids,
            &boot_arm_policy_digest(&client_b.boot_arm),
        )
        .await
        .unwrap();
        assert_eq!(revision_a.status, DriverRevisionStatus::Preparing);
        assert_eq!(revision_b.status, DriverRevisionStatus::Preparing);
        assert_ne!(
            revision_a.id, revision_b.id,
            "clients at different PCI locations must not share a prepared revision"
        );
        assert_ne!(revision_a.driver_set_hash, revision_b.driver_set_hash);

        // Publish only client A's revision. It then reuses its own published
        // image, while client B stays a separate, still-preparing revision.
        publish_managed_revision(&pool, &revision_a.id, "published")
            .await
            .unwrap();
        let reprepared_a = ensure_managed_revision_with_scope(
            &pool,
            "source",
            "source-snapshot",
            &client_a.package_ids,
            strategy,
            &client_a.boot_nic_ids,
            &boot_arm_policy_digest(&client_a.boot_arm),
        )
        .await
        .unwrap();
        assert_eq!(reprepared_a.id, revision_a.id);
        assert_eq!(reprepared_a.status, DriverRevisionStatus::AwaitingTest);
        assert_eq!(
            reusable_revision_snapshot(&pool, reprepared_a.revision_image_id.as_deref().unwrap())
                .await
                .unwrap(),
            ("tank/image/published".into(), "serviced-adaptation".into())
        );

        let stored = repository.list_driver_revisions("source").await.unwrap();
        let stored_b = stored
            .iter()
            .find(|revision| revision.id == revision_b.id)
            .unwrap();
        assert_eq!(
            stored_b.status,
            DriverRevisionStatus::Preparing,
            "re-preparing client A must not complete or invalidate client B"
        );
        assert_eq!(stored_b.revision_image_id, None);
        assert_eq!(stored_b.driver_set_hash, revision_b.driver_set_hash);
        let found_b = repository
            .find_driver_revision_by_hash("source", "source-snapshot", &revision_b.driver_set_hash)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found_b.id, revision_b.id);
    }
}
