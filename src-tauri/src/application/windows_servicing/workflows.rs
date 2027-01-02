//! Application workflows for managed Windows images and client assignments.

use super::{
    ensure_managed_revision_with_scope, fail_managed_revision, plan_driver_revision_with_scope,
    prepare_managed, ManagedWindowsPreparationRequest, ManagedWindowsPreparationResult,
};
use crate::{
    application::{
        image_service::ImageService,
        installation_service::{CreateInstallation, InstallationService},
    },
    core::image::{DriverRevisionStatus, ImageKind, OsType},
    infrastructure::pxe::{
        boot_arm_config_for_client, boot_arm_policy_digest, select_managed_image_driver_ids,
        BootNicIdentitySource, NetworkDriverInjectionPlugin, NetworkDriverPackage,
        RemoteWindowsCapabilitiesRequest, StagedDriverPackage, WindowsBootArmConfig,
        WindowsDriverInstallStrategy,
    },
    persistence::{
        repositories::{
            client,
            image::{self, ImageRepository},
            installation, windows_hardware,
        },
        InstallerMediaRepository, InstallerMediaType, StructuralValidationState,
    },
    state::AppState,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};

pub(crate) const WINDOWS_IMAGE_WORKFLOW_RESOURCE: &str = "windows-image-revisions";

const MISSING_NEXBOOT_COVERAGE: &str = concat!(
    "Boot NIC coverage was not confirmed. Import a matching network driver pack, then open ",
    "Verified Image Factory and choose Adapt existing Windows image; NexBoot mode does not use ",
    "a remote Windows worker"
);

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
    packages: &[NetworkDriverPackage],
    inventory: &AssignmentBootInventory,
    strategy: WindowsDriverInstallStrategy,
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
    let identity_source = match strategy {
        WindowsDriverInstallStrategy::OfflineDism => BootNicIdentitySource::OfflineHive,
        WindowsDriverInstallStrategy::NexbootBootTime => BootNicIdentitySource::LiveWinPe,
    };
    let boot_arm = boot_arm_config_for_client(
        packages,
        &package_ids,
        &boot_nic_groups,
        &inventory.boot_nic_instance_ids,
        identity_source,
    )?;
    Ok(ClientPreparationScope {
        boot_nic_ids: inventory.boot_nic_ids.clone(),
        boot_nic_groups,
        package_ids,
        boot_arm,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct ManagedNicInventory {
    mac: String,
    boot_nic_ids: Vec<String>,
    architecture: String,
}

async fn load_managed_driver_inventory(
    pool: &sqlx::SqlitePool,
) -> Result<Vec<ManagedNicInventory>> {
    windows_hardware::effective_nic_inventory(pool)
        .await
        .context("failed to read Windows client NIC inventory")?
        .into_iter()
        .map(|(mac, ids, architecture)| {
            let boot_nic_ids: Vec<String> = serde_json::from_str(&ids)
                .context("stored Boot NIC hardware IDs are invalid JSON")?;
            anyhow::ensure!(
                !boot_nic_ids.is_empty(),
                "stored Boot NIC inventory is empty for {mac}"
            );
            Ok(ManagedNicInventory {
                mac,
                boot_nic_ids,
                architecture,
            })
        })
        .collect()
}

fn managed_package_ids(
    catalog: &[NetworkDriverPackage],
    inventory: Vec<ManagedNicInventory>,
    explicit_ids: Vec<String>,
) -> Result<BTreeSet<String>> {
    let mut selected_ids = BTreeSet::new();
    for nic in inventory {
        let selected =
            select_managed_image_driver_ids(catalog, &nic.boot_nic_ids, &[nic.architecture], &[])
                .map_err(|error| anyhow::anyhow!("client inventory {}: {error}", nic.mac))?;
        selected_ids.extend(selected);
    }
    selected_ids.extend(explicit_ids);
    if selected_ids.is_empty() {
        bail!(concat!(
            "no Windows Boot NIC inventory is available; ",
            "inventory clients before building a managed image"
        ));
    }
    Ok(selected_ids)
}

/// Resolve each catalog ID to a staging directory using the catalog's checks.
/// This reads the filesystem; call it from a blocking worker.
pub(crate) fn stage_catalog_packages(
    catalog: &NetworkDriverInjectionPlugin,
    ids: impl IntoIterator<Item = String>,
) -> Result<Vec<StagedDriverPackage>> {
    ids.into_iter()
        .map(|id| {
            let source_dir = catalog.package_directory(&id)?;
            Ok(StagedDriverPackage { id, source_dir })
        })
        .collect()
}

/// Select the managed image's staging packages and service it. The workflow
/// owns the revision lock until the worker and its cleanup have completed.
/// Run this in an owned task when the caller can disconnect.
pub(crate) async fn managed_workflow(
    state: AppState,
    request: ManagedWindowsPreparationRequest,
) -> anyhow::Result<ManagedWindowsPreparationResult> {
    let _guard = state
        .client_mutations
        .lock_resource(WINDOWS_IMAGE_WORKFLOW_RESOURCE)
        .await;
    let packages = if request
        .driver_root
        .as_ref()
        .is_some_and(|path| !path.as_os_str().is_empty())
    {
        Vec::new()
    } else {
        let root = state.settings.read().await.http.root_dir.clone();
        let inventory = load_managed_driver_inventory(&state.db_pool).await?;
        let explicit_ids = request.driver_ids.clone();
        tokio::task::spawn_blocking(move || {
            let plugin = NetworkDriverInjectionPlugin::new(root);
            let selected = managed_package_ids(&plugin.list()?, inventory, explicit_ids)?;
            stage_catalog_packages(&plugin, selected)
        })
        .await??
    };
    prepare_managed(
        state.db_pool.clone(),
        Arc::clone(&state.application.iscsi),
        state.config.clone(),
        request,
        packages,
    )
    .await
}

/// Resolve the client's boot contract, then reuse a matching revision or
/// prepare a new one. Run this in an owned task so a caller can disconnect
/// without dropping the revision lock or interrupting session creation.
pub(crate) async fn assignment_workflow(
    state: AppState,
    request: PrepareWindowsAssignmentRequest,
) -> anyhow::Result<WindowsAssignmentPreparation> {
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

    let repository = ImageRepository::new(state.db_pool.clone());
    let images = ImageService::new(repository.clone());
    let source = images.get(&request.image_name).await?;
    if source.os_type != OsType::Windows || source.kind == ImageKind::Snapshot {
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
        source.kind == ImageKind::Master && source.status == "ready",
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
        images
            .snapshots(&source.id)
            .await?
            .iter()
            .any(|candidate| { candidate.name == snapshot_name && candidate.status == "ready" }),
        "selected Windows snapshot is not a ready snapshot of this image"
    );

    let target_mac = request.mac;
    let Some(inventory) = load_assignment_boot_inventory(&state.db_pool, &target_mac).await? else {
        anyhow::bail!("no Boot NIC inventory is recorded for client MAC '{target_mac}'");
    };
    let root = settings.http.root_dir.clone();
    // One client, one revision: the scope carries this client's own adapter
    // IDs and device instance paths. Another machine with the same NIC
    // family has a different instance path and therefore a different
    // revision hash, so it never reuses this client's armed image.
    let (scope, packages) = tokio::task::spawn_blocking(move || {
        let plugin = NetworkDriverInjectionPlugin::new(root);
        let scope = assignment_preparation_scope(&plugin.list()?, &inventory, strategy)?;
        let packages = stage_catalog_packages(&plugin, scope.package_ids.iter().cloned())?;
        Ok::<_, anyhow::Error>((scope, packages))
    })
    .await
    .context("driver catalog selection worker failed")?
    .with_context(|| match strategy {
        WindowsDriverInstallStrategy::NexbootBootTime => MISSING_NEXBOOT_COVERAGE,
        WindowsDriverInstallStrategy::OfflineDism => "could not select Boot NIC driver packages",
    })?;

    let ClientPreparationScope {
        boot_nic_ids,
        boot_nic_groups: shared_boot_nic_groups,
        package_ids,
        boot_arm,
    } = scope;
    let boot_policy = boot_arm_policy_digest(&boot_arm);
    let planned = plan_driver_revision_with_scope(
        &source.id,
        snapshot_name,
        &package_ids,
        strategy,
        &boot_nic_ids,
        &boot_policy,
    );

    if let Some(existing) = repository
        .find_driver_revision_by_hash(&source.id, snapshot_name, &planned.driver_set_hash)
        .await?
    {
        match existing.status {
            DriverRevisionStatus::AwaitingTest | DriverRevisionStatus::Ready => {
                let (master, snapshot_name) =
                    reusable_revision_snapshot(&state.db_pool, &existing.id).await?;
                return Ok(WindowsAssignmentPreparation {
                    snapshot: Some(format!("{master}@{snapshot_name}")),
                    master,
                    prepared: true,
                    reused: true,
                    already_covered: false,
                    adaptation_session: None,
                });
            }
            DriverRevisionStatus::Preparing => {
                anyhow::bail!(
                "an identical Windows driver revision has been preparing since {}; wait for that build to finish, or restart the diskless-manager service to abandon an interrupted one",
                existing.updated_at.to_rfc3339()
            );
            }
            DriverRevisionStatus::Failed => {}
        }
    }

    // NexBoot-style preparation uses a client-bound WinPE adaptation job
    // for uncovered NICs, never an implicit SSH-worker fallback. Start that
    // job automatically so assigning an uncovered image does not require a
    // separate Verified Image Factory trip. A startup script cannot install
    // the driver needed to reach the boot disk.
    if strategy == WindowsDriverInstallStrategy::NexbootBootTime {
        let normalized = normalize_mac(&target_mac);
        let client: Option<(String, Option<String>)> =
            client::id_and_media_by_normalized_mac(&state.db_pool, &normalized)
                .await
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
                .context(concat!(
                    "no valid Windows installer media is available ",
                    "for automatic Boot NIC adaptation"
                ))?,
        };
        let revision = ensure_managed_revision_with_scope(
            &state.db_pool,
            &source.id,
            snapshot_name,
            &package_ids,
            strategy,
            &boot_nic_ids,
            &boot_policy,
        )
        .await?;
        anyhow::ensure!(
            revision.status == DriverRevisionStatus::Preparing,
            "matching Windows driver revision changed while adaptation was starting"
        );
        let session_result = InstallationService::new(state.clone())
            .create(
                client_id,
                CreateInstallation {
                    capture_windows: false,
                    raw_capture_source: None,
                    raw_capture_sparse: false,
                    profile: None,
                    windows_profile: None,
                    recipe: "windows".into(),
                    media_id,
                    windows_image_index: None,
                    // The result is added to the source image, under the
                    // revision's own snapshot name.
                    image_name: None,
                    publish_snapshot: None,
                    super_client_id: None,
                    super_client_tools: false,
                    super_verify_only: false,
                    regression_clients: Vec::new(),
                    saved_network_cards: Vec::new(),
                    unattended: false,
                    size_gb: None,
                    source_image_id: Some(source.id.clone()),
                    source_snapshot: Some(snapshot_name.to_string()),
                    assign_on_ready: true,
                    confirm_erase: true,
                    username: None,
                    password_hash: None,
                    shared_driver_revision_id: Some(revision.id.clone()),
                    shared_boot_nic_groups: Some(shared_boot_nic_groups),
                    expected_boot_nic_instance: boot_arm
                        .expected_boot_nic_instances
                        .first()
                        .cloned(),
                    shared_boot_driver_ids: Some(package_ids.clone()),
                },
            )
            .await;
        let session = match session_result {
            Ok(session) => session,
            Err(error) => {
                match installation::has_revision_in_configuration(&state.db_pool, &revision.id)
                    .await
                {
                    Ok(false) => {
                        if let Err(mark_error) =
                            fail_managed_revision(&state.db_pool, &revision.id).await
                        {
                            tracing::warn!(revision_id = %revision.id, %mark_error, "failed to abandon Windows revision after adaptation session creation failed");
                        }
                    }
                    Ok(true) => {}
                    Err(check_error) => {
                        tracing::warn!(revision_id = %revision.id, %check_error, "could not determine whether failed adaptation session retained its Windows revision")
                    }
                }
                return Err(error).with_context(|| {
                    format!("could not start Boot NIC adaptation for client '{target_mac}'")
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
    let preparation = ManagedWindowsPreparationRequest {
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
    let prepared = prepare_managed(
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
}

async fn reusable_revision_snapshot(
    pool: &sqlx::SqlitePool,
    revision_id: &str,
) -> anyhow::Result<(String, String)> {
    let rows: Vec<(String, String)> = image::prepared_windows_snapshots(pool, revision_id)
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

#[cfg(test)]
mod tests;
