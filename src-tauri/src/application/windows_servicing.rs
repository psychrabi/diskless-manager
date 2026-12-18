//! A servicing job owns a clone and a unique target; source/client targets are never changed.
use crate::{
    application::image_service::ImageService,
    core::image::{
        DriverRevisionStatus, Image, ImageDriverRevision, ImageKind, OsType, UpdateImageRequest,
    },
    infrastructure::{
        iscsi::{ChapCredentials, IscsiProvisioner, IscsiTargetSpec},
        pxe::{
            windows_iscsi_servicing::{WindowsIscsiConnection, SERVICING_IQN_PREFIX},
            NetworkDriverPackage, RemoteWindowsCapabilitiesRequest, RemoteWindowsServicer,
            RemoteWindowsServicingRequest, StagedDriverPackage, WindowsBootArmConfig,
            WindowsDriverInstallStrategy, WindowsImagePreparationRequest,
            WindowsImagePreparationResult,
        },
    },
    persistence::repositories::image::ImageRepository,
    validation::validate_zfs_name,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    net::{Ipv4Addr, UdpSocket},
    path::PathBuf,
    sync::Arc,
};
use uuid::Uuid;

mod workflows;

pub(crate) use workflows::{
    assignment_workflow, managed_workflow, stage_catalog_packages, WINDOWS_IMAGE_WORKFLOW_RESOURCE,
};
pub use workflows::{PrepareWindowsAssignmentRequest, WindowsAssignmentPreparation};

#[derive(Deserialize)]
pub struct ManagedWindowsPreparationRequest {
    #[serde(flatten)]
    pub worker: RemoteWindowsCapabilitiesRequest,
    pub image_id: String,
    pub source_snapshot: String,
    pub new_name: String,
    /// Server address reachable from the worker, not the worker's address.
    pub portal: String,
    #[serde(default)]
    pub driver_ids: Vec<String>,
    /// Exact Boot NIC hardware IDs the revision is armed for. Included in the
    /// revision hash so a prepared image is never reused for a different NIC
    /// that merely shares the same driver package.
    #[serde(default)]
    pub boot_nic_ids: Vec<String>,
    #[serde(default)]
    pub driver_root: Option<PathBuf>,
    #[serde(default)]
    pub commit: bool,
    #[serde(default)]
    pub report_server_url: Option<String>,
    #[serde(default)]
    pub boot_arm: WindowsBootArmConfig,
    #[serde(default)]
    pub driver_install_strategy: WindowsDriverInstallStrategy,
    /// Opt-in identity, network and drive-letter cleanup applied offline to the
    /// job-owned clone. `commit` decides whether it is written or only diffed.
    #[serde(default)]
    pub personalization:
        Option<crate::infrastructure::pxe::windows_personalization::WindowsPersonalizationPlan>,
}

impl ManagedWindowsPreparationRequest {
    pub fn validate(&self) -> Result<()> {
        validate_zfs_name(&self.new_name)?;
        validate_zfs_name(&self.source_snapshot)?;
        let portal: Ipv4Addr = self
            .portal
            .parse()
            .context("server portal must be an IPv4 address")?;
        if portal.is_unspecified()
            || portal.is_loopback()
            || portal.is_multicast()
            || portal.is_broadcast()
        {
            bail!("server portal must be a reachable server address");
        }
        if self.driver_ids.len() > 64 {
            bail!("select at most 64 driver packages");
        }
        let folder = self
            .driver_root
            .as_ref()
            .is_some_and(|p| !p.as_os_str().is_empty());
        if folder && !self.driver_ids.is_empty() {
            bail!("choose imported driver packages or an existing worker folder, not both");
        }
        if folder && self.commit {
            bail!("managed commits require imported catalog packages so the tested revision records its drivers; the existing worker-folder path is available for dry runs only");
        }
        if self.commit && self.report_server_url.is_none() {
            bail!("a report server URL is required for managed commits");
        }
        if self.commit {
            validate_report_server_url(
                self.report_server_url
                    .as_deref()
                    .context("a report server URL is required for managed commits")?,
            )?;
        }
        if let Some(personalization) = &self.personalization {
            personalization.validate()?;
        }
        Ok(())
    }
}

fn validate_report_server_url(value: &str) -> Result<()> {
    crate::infrastructure::pxe::windows_image_preparation::validate_report_origin(value)
}

#[derive(Serialize)]
pub struct ManagedWindowsPreparationResult {
    pub preparation: WindowsImagePreparationResult,
    pub image: Option<Image>,
    pub snapshot: Option<Image>,
    pub staged_package_count: usize,
    pub uploaded_bytes: u64,
    pub staging_cleanup_succeeded: bool,
    pub revision: Option<ImageDriverRevision>,
}

pub fn package_matches_boot_nic(package: &NetworkDriverPackage, boot_nic_id: &str) -> bool {
    package
        .hardware_ids
        .iter()
        .chain(package.compatible_ids.iter())
        .any(|candidate| crate::infrastructure::pxe::pnp_id_matches(candidate, boot_nic_id))
}

pub async fn prepare_managed(
    pool: sqlx::SqlitePool,
    iscsi: Arc<dyn IscsiProvisioner>,
    config: crate::config::RuntimeConfig,
    request: ManagedWindowsPreparationRequest,
    packages: Vec<StagedDriverPackage>,
) -> Result<ManagedWindowsPreparationResult> {
    request.validate()?;
    UdpSocket::bind((request.portal.parse::<Ipv4Addr>()?, 0))
        .context("servicing portal is not an address on this server")?;
    let images = ImageService::with_backend(
        ImageRepository::new(pool.clone()),
        std::sync::Arc::new(crate::infrastructure::image::ZfsImageBackend::with_config(
            config,
        )),
    );
    let source = images.get(&request.image_id).await?;
    if source.os_type != OsType::Windows
        || source.kind == ImageKind::Snapshot
        || source.status != "ready"
    {
        bail!("choose a ready Windows image and one of its snapshots");
    }
    // Committed builds publish an immutable candidate revision. A repeat of an
    // already-built driver set reuses the live record instead of cloning and
    // servicing the image again; dry runs record nothing.
    let package_ids = packages
        .iter()
        .map(|package| package.id.clone())
        .collect::<Vec<_>>();
    let mut revision = if request.commit {
        Some(
            ensure_managed_revision_with_scope(
                &pool,
                &source.id,
                &request.source_snapshot,
                &package_ids,
                request.driver_install_strategy,
                &request.boot_nic_ids,
                &crate::infrastructure::pxe::boot_arm_policy_digest(&request.boot_arm),
            )
            .await?,
        )
    } else {
        None
    };
    if let Some(existing) = revision.as_ref() {
        if matches!(
            existing.status,
            DriverRevisionStatus::AwaitingTest | DriverRevisionStatus::Ready
        ) {
            bail!(
                "driver set already built as revision '{}' ({}); awaiting boot test, not rebuilding",
                existing.id,
                existing.status
            );
        }
    }
    let job = Uuid::new_v4();
    let target = format!("{SERVICING_IQN_PREFIX}{job}");
    let backstore = format!("service_{}", job.simple());
    // The candidate record exists before the worker is probed so a duplicate
    // assignment notices the live build, but every later failure must abandon
    // it: the idempotency lookup ignores only `failed` records, so a record
    // left `preparing` rejects all identical assignments until a restart.
    let mut clone: Option<Image> = None;
    let operation = async {
        let worker = RemoteWindowsServicer::new();
        let capabilities = worker
            .capabilities(request.worker.clone())
            .await
            .with_context(|| {
                format!(
                    "Windows servicing worker '{}' failed its capability check",
                    request.worker.host
                )
            })?;
        if !capabilities.available || !capabilities.elevated || !capabilities.iscsi_volume_servicing {
            bail!("install the updated helper on an elevated Windows worker with iSCSI volume servicing support");
        }
        if request.driver_install_strategy == WindowsDriverInstallStrategy::NexbootBootTime
            && !capabilities.nexboot_boot_time
        {
            bail!("the Windows worker does not advertise NexBoot boot-time support; install helper protocol version 3 or select Offline DISM");
        }
        // Refuse before cloning: a worker that cannot personalize would leave
        // the operator believing the published revision carries the identity.
        if request.personalization.is_some() && !capabilities.personalization {
            bail!("the Windows worker does not advertise offline personalization support; update the helper or remove the personalization plan");
        }
        let created = images
            .clone_image(&source.id, &request.source_snapshot, &request.new_name)
            .await?;
        let clone_id = created.id.clone();
        let clone_path = created.path.clone();
        clone = Some(created);
        set_status(&images, &clone_id, "preparing").await?;
        let chap = ChapCredentials::generate(&format!("servicing-{job}"))?;
        let mut spec = IscsiTargetSpec::new(&target, &backstore, &clone_path, 0);
        spec.chap = Some(chap.clone());
        let exists = {
            let (iscsi, target) = (Arc::clone(&iscsi), target.clone());
            run_iscsi(move || iscsi.target_exists(&target)).await?
        };
        if exists {
            bail!("servicing target already exists");
        }
        let size = images.get_info(&clone_id).await?.virtual_size;
        {
            let iscsi = Arc::clone(&iscsi);
            run_iscsi(move || iscsi.create_target_transaction(&spec)).await?;
        }
        let reporter = if request.commit {
            Some(crate::infrastructure::pxe::windows_image_preparation::WindowsReporterInstallConfig {
                server_url: request
                    .report_server_url
                    .clone()
                    .context("a report server URL is required for managed commits")?,
                export_package: true,
                installation_verification: false,
                image_revision: Some(revision
                    .as_ref()
                    .context("committed preparation has no candidate revision")?
                    .id
                    .clone()),
            })
        } else {
            None
        };
        let preparation = WindowsImagePreparationRequest {
            updates: None,
            image_path: PathBuf::new(),
            driver_root: request.driver_root.clone().unwrap_or_default(),
            mount_root: None,
            image_index: 1,
            recursive: true,
            commit: request.commit,
            boot_arm: request.boot_arm.clone(),
            iscsi: Some(WindowsIscsiConnection {
                portal: request.portal.clone(),
                target_iqn: target.clone(),
                chap_username: chap.username,
                chap_password: chap.password,
                expected_size_bytes: size,
            }),
            reporter,
            driver_install_strategy: request.driver_install_strategy,
            prefer_installed_boot_drivers: false,
            personalization: request.personalization.clone(),
        };
        let (preparation, count, bytes, cleaned) = if packages.is_empty() {
            let prepared = worker
                .prepare(RemoteWindowsServicingRequest {
                    host: request.worker.host.clone(),
                    username: request.worker.username.clone(),
                    password: request.worker.password.clone(),
                    executable_path: request.worker.executable_path.clone(),
                    preparation,
                })
                .await?;
            (prepared, 0, 0, true)
        } else {
            let result = worker
                .prepare_with_driver_packages(
                    request.worker.host.clone(),
                    request.worker.username.clone(),
                    request.worker.password.clone(),
                    request.worker.executable_path.clone(),
                    preparation,
                    packages,
                )
                .await?;
            (
                result.preparation,
                result.staged_package_count,
                result.uploaded_bytes,
                result.staging_cleanup_succeeded,
            )
        };
        // Safe provisioner refuses cleanup while a session exists. No snapshot precedes release.
        {
            let (iscsi, target, backstore) =
                (Arc::clone(&iscsi), target.clone(), backstore.clone());
            run_iscsi(move || {
                iscsi.remove_target_with_backstores(&target, std::slice::from_ref(&backstore))?;
                iscsi.remove_target(&target)
            })
            .await?;
        }
        let (image, snapshot) = if request.commit {
            let snapshot = images
                .create_snapshot(&clone_id, &format!("serviced-{}", job.simple()))
                .await?;
            let image = images.publish_serviced_clone(&clone_id).await?;
            (Some(image), Some(snapshot))
        } else {
            images.delete(&clone_id).await?;
            (None, None)
        };
        // Record the candidate only after the worker disconnected and all
        // owned temporary iSCSI resources were safely removed above. A
        // failure anywhere above leaves the source image untouched and
        // publishes neither an image nor a revision.
        if let Some(record) = revision.as_mut() {
            if let Some(published) = image.as_ref() {
                *record = mark_revision_awaiting_test(&pool, &record.id, &published.id).await?;
            }
        }
        Ok::<_, anyhow::Error>(ManagedWindowsPreparationResult {
            preparation,
            image,
            snapshot,
            staged_package_count: count,
            uploaded_bytes: bytes,
            staging_cleanup_succeeded: cleaned,
            revision: revision.clone(),
        })
    }
    .await;
    match operation {
        Ok(result) => Ok(result),
        Err(error) => {
            if let Some(clone) = clone.as_ref() {
                if let Err(status_error) = set_status(&images, &clone.id, "servicing-failed").await
                {
                    log::warn!(
                        "Failed to mark servicing clone '{}' as failed: {status_error:#}",
                        clone.name
                    );
                }
            }
            // A failed build must not publish: mark the candidate failed so a
            // retry starts a fresh attempt instead of reusing a stale record.
            if let Some(record) = revision.as_ref() {
                if let Err(mark_error) = fail_managed_revision(&pool, &record.id).await {
                    log::warn!(
                        "Failed to abandon driver revision '{}': {mark_error:#}",
                        record.id
                    );
                }
            }
            // An interrupted worker may still be writing. Retain the target and clone for recovery.
            Err(match clone.as_ref() {
                Some(clone) => error.context(format!(
                    "servicing failed; retained clone '{}' and any remaining target '{}' for inspection",
                    clone.name, target
                )),
                None => error.context(
                    "Windows driver preparation failed before any image clone or servicing target was created",
                ),
            })
        }
    }
}

/// Run a synchronous iSCSI provisioner call on a blocking worker. The call
/// runs to completion even if the awaiting request is dropped.
async fn run_iscsi<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .context("iSCSI provisioner task panicked or was cancelled")?
}

async fn set_status(images: &ImageService, id: &str, status: &str) -> Result<()> {
    images
        .update(
            id,
            UpdateImageRequest {
                name: None,
                os_type: None,
                description: None,
                status: Some(status.into()),
            },
        )
        .await?;
    Ok(())
}

/// Build the deterministic candidate revision for one exact Boot NIC scope
/// and boot-arm policy.
pub fn plan_driver_revision_with_scope(
    source_image_id: &str,
    source_snapshot: &str,
    package_ids: &[String],
    strategy: WindowsDriverInstallStrategy,
    boot_nic_ids: &[String],
    arm_policy: &str,
) -> ImageDriverRevision {
    let mut ordered: Vec<String> = package_ids.to_vec();
    ordered.sort();
    ordered.dedup();
    let now = chrono::Utc::now();
    ImageDriverRevision {
        id: Uuid::new_v4().to_string(),
        source_image_id: source_image_id.to_string(),
        source_snapshot: source_snapshot.to_string(),
        revision_image_id: None,
        driver_set_hash: ImageDriverRevision::hash_driver_set_with_scope(
            &ordered,
            match strategy {
                WindowsDriverInstallStrategy::OfflineDism => "offline_dism",
                WindowsDriverInstallStrategy::NexbootBootTime => "nexboot_boot_time",
            },
            boot_nic_ids,
            arm_policy,
        ),
        driver_package_ids: ordered,
        status: DriverRevisionStatus::Preparing,
        created_at: now,
        updated_at: now,
    }
}

pub async fn ensure_managed_revision_with_scope(
    pool: &sqlx::SqlitePool,
    source_image_id: &str,
    source_snapshot: &str,
    package_ids: &[String],
    strategy: WindowsDriverInstallStrategy,
    boot_nic_ids: &[String],
    arm_policy: &str,
) -> Result<ImageDriverRevision> {
    let repository = ImageRepository::new(pool.clone());
    let planned = plan_driver_revision_with_scope(
        source_image_id,
        source_snapshot,
        package_ids,
        strategy,
        boot_nic_ids,
        arm_policy,
    );
    if let Some(existing) = repository
        .find_driver_revision_by_hash(source_image_id, source_snapshot, &planned.driver_set_hash)
        .await
        .with_context(|| {
            format!("failed to check existing driver revisions for image '{source_image_id}'")
        })?
    {
        return Ok(existing);
    }
    match repository.insert_driver_revision(&planned).await {
        Ok(()) => Ok(planned),
        Err(_) => repository
            .find_driver_revision_by_hash(
                source_image_id,
                source_snapshot,
                &planned.driver_set_hash,
            )
            .await
            .with_context(|| {
                format!("failed to record driver revision for image '{source_image_id}'")
            })?
            .context("concurrent driver revision insert did not persist"),
    }
}

/// Record a failed build so it publishes nothing and never blocks a retry.
pub async fn fail_managed_revision(
    pool: &sqlx::SqlitePool,
    revision_id: &str,
) -> Result<ImageDriverRevision> {
    let repository = ImageRepository::new(pool.clone());
    repository
        .transition_driver_revision(revision_id, DriverRevisionStatus::Failed, None)
        .await
}

/// Mark a WinPE revision failed after its private session has been safely closed.
/// Cleanup can retry, so an already-failed record is accepted idempotently.
pub async fn abandon_managed_revision(pool: &sqlx::SqlitePool, revision_id: &str) -> Result<()> {
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM windows_image_driver_revisions WHERE id = ?")
            .bind(revision_id)
            .fetch_optional(pool)
            .await
            .context("failed to inspect Windows driver revision before cleanup")?;
    match status.as_deref() {
        Some("preparing") => {
            fail_managed_revision(pool, revision_id).await?;
            Ok(())
        }
        Some("failed") => Ok(()),
        Some(status) => bail!("cannot abandon Windows driver revision in '{status}' state"),
        None => bail!("Windows driver revision '{revision_id}' not found"),
    }
}

/// Complete the WinPE revision after its verified image snapshot is durable.
/// Published cleanup may resume after a restart, so matching completed states
/// are accepted while conflicting image identities still fail closed.
pub async fn publish_managed_revision(
    pool: &sqlx::SqlitePool,
    revision_id: &str,
    revision_image_id: &str,
) -> Result<()> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, revision_image_id FROM windows_image_driver_revisions WHERE id = ?",
    )
    .bind(revision_id)
    .fetch_optional(pool)
    .await
    .context("failed to inspect Windows driver revision before publication")?;
    let Some((status, current_image_id)) = row else {
        bail!("Windows driver revision '{revision_id}' not found");
    };
    match status.as_str() {
        "preparing" => {
            mark_revision_awaiting_test(pool, revision_id, revision_image_id).await?;
        }
        "awaiting-test" | "ready" => anyhow::ensure!(
            current_image_id.as_deref() == Some(revision_image_id),
            "published Windows revision points to a different image"
        ),
        "failed" => bail!("Windows driver revision failed before image publication"),
        _ => bail!("invalid Windows driver revision state '{status}'"),
    }
    Ok(())
}

/// Abandon interrupted builds, except WinPE sessions that startup resumes or
/// lets the administrator retry. A published adaptation must finish cleanup
/// before its shared revision becomes reusable.
pub async fn recover_interrupted_revisions(pool: &sqlx::SqlitePool) -> Result<u64> {
    let abandoned = sqlx::query(
        "UPDATE windows_image_driver_revisions SET status = 'failed', updated_at = ? WHERE status = 'preparing' AND NOT EXISTS (SELECT 1 FROM installation_sessions WHERE instr(config_json, windows_image_driver_revisions.id) > 0 AND state IN ('saving', 'verifying', 'verification_failed', 'published'))",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .context("failed to abandon interrupted Windows driver revisions")?
    .rows_affected();
    Ok(abandoned)
}

/// Record a successfully serviced candidate as `awaiting-test` with its
/// published image. A passing boot report moves it to `ready` for diagnostics;
/// revision readiness does not restrict client image assignment.
pub async fn mark_revision_awaiting_test(
    pool: &sqlx::SqlitePool,
    revision_id: &str,
    revision_image_id: &str,
) -> Result<ImageDriverRevision> {
    let repository = ImageRepository::new(pool.clone());
    repository
        .transition_driver_revision(
            revision_id,
            DriverRevisionStatus::AwaitingTest,
            Some(revision_image_id),
        )
        .await
}

/// Start a boot test for a candidate revision on its designated test client.
///
/// The revision must be `awaiting-test` and the client registered. Starting
/// never changes production client assignments; it only records which
/// machine may promote the candidate by booting it.
pub async fn start_boot_test(
    pool: &sqlx::SqlitePool,
    revision_id: &str,
    test_client_id: &str,
    expected_nic_id: &str,
) -> Result<crate::core::image::RevisionBootTest> {
    use crate::core::image::{BootTestStatus, RevisionBootTest};
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, revision_image_id FROM windows_image_driver_revisions WHERE id = ?",
    )
    .bind(revision_id)
    .fetch_optional(pool)
    .await
    .with_context(|| format!("failed to inspect revision '{revision_id}'"))?;
    let Some((status, candidate_image_id)) = row else {
        bail!("driver revision '{revision_id}' not found");
    };
    if status != DriverRevisionStatus::AwaitingTest.to_string() {
        bail!("only an awaiting-test revision can start a boot test (revision '{revision_id}' is '{status}')");
    }
    let candidate_image_id =
        candidate_image_id.context("candidate revision has no published image")?;
    let candidate: Option<(String, String)> = sqlx::query_as(
        "SELECT images.name, snapshots.name FROM images JOIN images AS snapshots ON snapshots.parent_id = images.id AND snapshots.kind = 'snapshot' AND snapshots.name LIKE 'serviced-%' AND snapshots.status = 'ready' WHERE images.id = ? AND images.status = 'ready'",
    ).bind(&candidate_image_id).fetch_optional(pool).await.context("failed to inspect candidate image snapshot")?;
    let Some((candidate_image_name, snapshot_name)) = candidate else {
        bail!("candidate revision must have one ready servicing snapshot");
    };
    let duplicate_snapshot: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM images WHERE parent_id = ? AND kind = 'snapshot' AND name LIKE 'serviced-%' AND status = 'ready' LIMIT 1 OFFSET 1",
    ).bind(&candidate_image_id).fetch_optional(pool).await.context("failed to verify candidate snapshot uniqueness")?;
    if duplicate_snapshot.is_some() {
        bail!("candidate revision has ambiguous servicing snapshots");
    }
    let candidate_snapshot = format!("{candidate_image_name}@{snapshot_name}");
    let assigned: Option<(String,)> =
        sqlx::query_as("SELECT id FROM clients WHERE id = ? AND master = ? AND snapshot = ?")
            .bind(test_client_id)
            .bind(&candidate_image_name)
            .bind(&candidate_snapshot)
            .fetch_optional(pool)
            .await
            .context("failed to verify test client image assignment")?;
    if assigned.is_none() {
        bail!("designated test client is not assigned to the candidate revision snapshot");
    }
    let expected = expected_nic_id.trim().replace('/', "\\");
    if expected.is_empty() || expected.len() > 128 {
        bail!("a valid expected Boot NIC hardware ID is required");
    }
    let active: Option<(String, String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT id, test_client_id, expected_nic_id, candidate_image_id, candidate_snapshot, created_at FROM windows_revision_boot_tests WHERE revision_id = ? AND status = 'candidate'",
    )
    .bind(revision_id)
    .fetch_optional(pool)
    .await
    .context("failed to check for an active boot test")?;
    if let Some((id, active_client, active_nic, active_image, active_snapshot, created_at)) = active
    {
        if active_client != test_client_id
            || !active_nic.eq_ignore_ascii_case(&expected)
            || active_image.as_deref() != Some(candidate_image_id.as_str())
            || active_snapshot != candidate_snapshot
        {
            bail!("another boot test is already active for revision '{revision_id}'");
        }
        return Ok(RevisionBootTest {
            id,
            revision_id: revision_id.to_string(),
            test_client_id: active_client,
            expected_nic_id: active_nic,
            candidate_image_id: active_image,
            candidate_snapshot: active_snapshot,
            status: BootTestStatus::Candidate,
            reported_revision: None,
            reported_nic_id: None,
            result_at: None,
            created_at: chrono::DateTime::parse_from_rfc3339(&created_at)
                .context("active boot test has an invalid creation timestamp")?
                .with_timezone(&chrono::Utc),
        });
    }
    let now = chrono::Utc::now();
    let test = RevisionBootTest {
        id: Uuid::new_v4().to_string(),
        revision_id: revision_id.to_string(),
        test_client_id: test_client_id.to_string(),
        expected_nic_id: expected,
        candidate_image_id: Some(candidate_image_id),
        candidate_snapshot,
        status: BootTestStatus::Candidate,
        reported_revision: None,
        reported_nic_id: None,
        result_at: None,
        created_at: now,
    };
    sqlx::query(
        r#"INSERT INTO windows_revision_boot_tests
        (id, revision_id, test_client_id, expected_nic_id, candidate_image_id, candidate_snapshot, status, created_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)"#,
    )
    .bind(&test.id)
    .bind(&test.revision_id)
    .bind(&test.test_client_id)
    .bind(&test.expected_nic_id)
    .bind(&test.candidate_image_id)
    .bind(&test.candidate_snapshot)
    .bind(test.status.to_string())
    .bind(now.to_rfc3339())
    .execute(pool)
    .await
    .map_err(|error| anyhow::anyhow!("failed to start boot test: {error}"))?;
    Ok(test)
}

/// Outcome of evaluating one boot report against its candidate test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootTestOutcome {
    Passed,
    Failed,
    NoCandidate,
}

type CandidateBootTest = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
);

/// Record a boot report against the client's open candidate test.
///
/// The caller must have already verified the reporter's active iSCSI session;
/// this function matches identity only. A pass moves the test to `passed`
/// and the revision to `ready` in one transaction, making that driver version
/// eligible for new client assignments. A mismatch marks the test `failed`
/// without changing the revision, keeping the prior revision current.
pub async fn record_boot_test_result(
    pool: &sqlx::SqlitePool,
    client_id: &str,
    reported_revision: &str,
    reported_nic_id: &str,
) -> Result<BootTestOutcome> {
    let mut transaction = pool
        .begin()
        .await
        .context("failed to record boot test result")?;
    let test: Option<CandidateBootTest> = sqlx::query_as(
        r#"SELECT tests.id, tests.revision_id, tests.test_client_id, tests.expected_nic_id,
                  tests.candidate_image_id, tests.candidate_snapshot, clients.master, COALESCE(clients.snapshot, '')
        FROM windows_revision_boot_tests AS tests
        JOIN clients ON clients.id = tests.test_client_id
        WHERE tests.test_client_id = ? AND tests.status = 'candidate'
        ORDER BY tests.created_at DESC LIMIT 1"#,
    )
    .bind(client_id)
    .fetch_optional(&mut *transaction)
    .await
    .context("failed to look up the candidate boot test")?;
    let Some((
        test_id,
        revision_id,
        _,
        expected_nic,
        candidate_image_id,
        candidate_snapshot,
        assigned_master,
        assigned_snapshot,
    )) = test
    else {
        return Ok(BootTestOutcome::NoCandidate);
    };
    let image_name: Option<(String,)> = if let Some(candidate_image_id) = &candidate_image_id {
        sqlx::query_as(
            "SELECT images.name FROM windows_image_driver_revisions AS revisions JOIN images ON images.id = revisions.revision_image_id WHERE revisions.id = ? AND revisions.revision_image_id = ?",
        )
        .bind(&revision_id)
        .bind(candidate_image_id)
        .fetch_optional(&mut *transaction)
        .await
        .context("failed to verify candidate image provenance")?
    } else {
        None
    };
    let provenance_matches = image_name.is_some_and(|(name,)| {
        !candidate_snapshot.is_empty()
            && assigned_master == name
            && assigned_snapshot == candidate_snapshot
    });
    let matches = provenance_matches
        && revision_id == reported_revision.trim()
        && expected_nic.eq_ignore_ascii_case(reported_nic_id.trim());
    let now = chrono::Utc::now().to_rfc3339();
    if matches {
        let test_update = sqlx::query(
            "UPDATE windows_revision_boot_tests SET status = 'passed', reported_revision = ?, reported_nic_id = ?, result_at = ? WHERE id = ?",
        )
        .bind(reported_revision.trim())
        .bind(reported_nic_id.trim())
        .bind(&now)
        .bind(&test_id)
        .execute(&mut *transaction)
        .await
        .context("failed to record a passing boot test")?;
        if test_update.rows_affected() != 1 {
            bail!("candidate boot test changed before it could be recorded");
        }
        let revision_update = sqlx::query(
            "UPDATE windows_image_driver_revisions SET status = 'ready', updated_at = ? WHERE id = ? AND status = 'awaiting-test'",
        )
        .bind(&now)
        .bind(&revision_id)
        .execute(&mut *transaction)
        .await
        .context("failed to promote the tested revision")?;
        if revision_update.rows_affected() != 1 {
            bail!("candidate revision changed before it could be promoted");
        }
        transaction
            .commit()
            .await
            .context("failed to record a passing boot test")?;
        tracing::info!(
            revision = %revision_id,
            client = %client_id,
            "candidate revision passed its boot test"
        );
        Ok(BootTestOutcome::Passed)
    } else {
        let test_update = sqlx::query(
            "UPDATE windows_revision_boot_tests SET status = 'failed', reported_revision = ?, reported_nic_id = ?, result_at = ? WHERE id = ?",
        )
        .bind(reported_revision.trim())
        .bind(reported_nic_id.trim())
        .bind(&now)
        .bind(&test_id)
        .execute(&mut *transaction)
        .await
        .context("failed to record a failed boot test")?;
        if test_update.rows_affected() != 1 {
            bail!("candidate boot test changed before it could be recorded");
        }
        transaction
            .commit()
            .await
            .context("failed to record a failed boot test")?;
        Ok(BootTestOutcome::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_managed_request_rejects_ambiguous_drivers_and_invalid_names() {
        let mut request: ManagedWindowsPreparationRequest = serde_json::from_value(serde_json::json!({
            "host":"worker", "username":"admin", "image_id":"image", "source_snapshot":"installed",
            "new_name":"windows-serviced", "portal":"192.168.123.1", "driver_ids":["netkvm"]
        })).unwrap();
        assert!(request.validate().is_ok());
        request.driver_root = Some("C:\\drivers".into());
        assert!(request.validate().is_err());
        request.driver_ids.clear();
        assert!(request.validate().is_ok());
        request.commit = true;
        assert!(request.validate().is_err());
        request.new_name = "../source".into();
        assert!(request.validate().is_err());
        request.new_name = "new-image".into();
        request.portal = "0.0.0.0".into();
        assert!(request.validate().is_err());
    }

    #[test]
    fn managed_requests_validate_the_personalization_plan_before_cloning() {
        let mut request: ManagedWindowsPreparationRequest = serde_json::from_value(serde_json::json!({
            "host":"worker", "username":"admin", "image_id":"image", "source_snapshot":"installed",
            "new_name":"windows-serviced", "portal":"192.168.123.1", "driver_ids":["netkvm"]
        })).unwrap();
        assert!(request.personalization.is_none());
        request.personalization = Some(Default::default());
        assert!(
            request
                .validate()
                .unwrap_err()
                .to_string()
                .contains("no change"),
            "an empty plan must not be accepted as personalization"
        );
        request.personalization = Some(
            serde_json::from_value(serde_json::json!({"computer_name": "pc with space"})).unwrap(),
        );
        assert!(request.validate().is_err());
        request.personalization = Some(
            serde_json::from_value(serde_json::json!({
                "computer_name": "pc-lab-01",
                "convert_static_ipv4_to_dhcp": true,
                "clear_stale_drive_letters": true
            }))
            .unwrap(),
        );
        assert!(request.validate().is_ok());
        // Without a computer name the plan is only network and drive-letter
        // cleanup, which is still a change.
        request.personalization = Some(
            serde_json::from_value(serde_json::json!({"clear_stale_drive_letters": true})).unwrap(),
        );
        assert!(request.validate().is_ok());
    }

    #[test]
    fn managed_commits_require_a_valid_report_origin_but_dry_runs_do_not() {
        let mut request: ManagedWindowsPreparationRequest = serde_json::from_value(serde_json::json!({
            "host":"worker", "username":"admin", "image_id":"image", "source_snapshot":"installed",
            "new_name":"windows-serviced", "portal":"192.168.123.1", "driver_ids":["netkvm"]
        })).unwrap();
        request.commit = true;
        assert!(request
            .validate()
            .unwrap_err()
            .to_string()
            .contains("report server URL"));
        request.report_server_url = Some("https://manager.example".into());
        assert!(request.validate().is_ok());
        request.report_server_url = Some("https://user:secret@manager.example".into());
        assert!(request.validate().is_err());
        request.report_server_url = None;
        request.commit = false;
        assert!(request.validate().is_ok());
    }
    #[tokio::test]
    async fn windows_publication_requires_a_completed_clone_and_preserves_source() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let repository = ImageRepository::new(pool.clone());
        let now = chrono::Utc::now();
        let source = Image {
            id: "source".into(),
            name: "tank/image/windows".into(),
            kind: ImageKind::Master,
            os_type: OsType::Windows,
            size_gb: 50,
            path: "/dev/zvol/tank/image/windows".into(),
            format: crate::core::image::ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: None,
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: now,
            updated_at: now,
        };
        repository.insert(&source).await.unwrap();
        let mut clone = source.clone();
        clone.id = "clone".into();
        clone.name = "tank/image/prepared".into();
        clone.kind = ImageKind::Clone;
        clone.parent_id = Some(source.id.clone());
        clone.source_snapshot = Some("installed".into());
        clone.status = "preparing".into();
        repository.insert(&clone).await.unwrap();
        let images = ImageService::new(repository.clone());
        assert!(images.publish_serviced_clone(&clone.id).await.is_err());
        let mut snapshot = clone.clone();
        snapshot.id = "snapshot".into();
        snapshot.name = "serviced-test".into();
        snapshot.kind = ImageKind::Snapshot;
        snapshot.parent_id = Some(clone.id.clone());
        repository.insert(&snapshot).await.unwrap();
        let published = images.publish_serviced_clone(&clone.id).await.unwrap();
        assert_eq!(published.kind, ImageKind::Master);
        assert_eq!(published.status, "ready");
        assert!(published.parent_id.is_none());
        assert_eq!(images.get("source").await.unwrap().name, source.name);
        assert!(images.publish_serviced_clone("source").await.is_err());
    }
    #[test]
    fn revision_plan_is_deterministic_and_dedupes_packages() {
        let a = plan_driver_revision_with_scope(
            "img",
            "snap",
            &["b".into(), "a".into(), "a".into()],
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        );
        let b = plan_driver_revision_with_scope(
            "img",
            "snap",
            &["a".into(), "b".into()],
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        );
        assert_eq!(a.driver_package_ids, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(a.driver_set_hash, b.driver_set_hash);
        let nexboot = plan_driver_revision_with_scope(
            "img",
            "snap",
            &["a".into(), "b".into()],
            WindowsDriverInstallStrategy::NexbootBootTime,
            &[],
            "",
        );
        assert_ne!(a.driver_set_hash, nexboot.driver_set_hash);
        assert_eq!(a.status, DriverRevisionStatus::Preparing);
        // Terminal/invalid transitions are rejected at the model level.
        assert!(a.can_transition(DriverRevisionStatus::AwaitingTest));
        assert!(!a.can_transition(DriverRevisionStatus::Ready));
    }
    #[tokio::test]
    async fn managed_revision_is_idempotent_and_gates_awaiting_test() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let repo = ImageRepository::new(pool.clone());
        let now = chrono::Utc::now();
        repo.insert(&Image {
            id: "img".into(),
            name: "tank/image/windows".into(),
            kind: ImageKind::Master,
            os_type: OsType::Windows,
            size_gb: 50,
            path: "/dev/zvol/tank/image/windows".into(),
            format: crate::core::image::ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: None,
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let ids = vec!["pkg-a".to_string()];
        let first = ensure_managed_revision_with_scope(
            &pool,
            "img",
            "snap",
            &ids,
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        let second = ensure_managed_revision_with_scope(
            &pool,
            "img",
            "snap",
            &ids,
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        assert_eq!(first.id, second.id);
        let newer_source = ensure_managed_revision_with_scope(
            &pool,
            "img",
            "newer-snap",
            &ids,
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        assert_ne!(first.id, newer_source.id);
        assert_eq!(newer_source.source_snapshot, "newer-snap");
        let awaiting = mark_revision_awaiting_test(&pool, &first.id, "rev-image")
            .await
            .unwrap();
        assert_eq!(awaiting.status, DriverRevisionStatus::AwaitingTest);
        assert_eq!(awaiting.revision_image_id.as_deref(), Some("rev-image"));
        // Duplicate revision IDs are rejected by the primary key.
        let repo = ImageRepository::new(pool.clone());
        assert!(repo.insert_driver_revision(&first).await.is_err());
        // awaiting-test -> preparing is an invalid transition.
        assert!(repo
            .transition_driver_revision(&first.id, DriverRevisionStatus::Preparing, None)
            .await
            .is_err());
    }
    #[tokio::test]
    async fn failed_revision_never_publishes_and_never_blocks_retry() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let repo = ImageRepository::new(pool.clone());
        let now = chrono::Utc::now();
        repo.insert(&Image {
            id: "img".into(),
            name: "tank/image/windows".into(),
            kind: ImageKind::Master,
            os_type: OsType::Windows,
            size_gb: 50,
            path: "/dev/zvol/tank/image/windows".into(),
            format: crate::core::image::ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: None,
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let ids = vec!["pkg-a".to_string()];
        let attempt = ensure_managed_revision_with_scope(
            &pool,
            "img",
            "snap",
            &ids,
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        let failed = fail_managed_revision(&pool, &attempt.id).await.unwrap();
        assert_eq!(failed.status, DriverRevisionStatus::Failed);
        // A failed attempt is invisible to the idempotency lookup...
        assert!(repo
            .find_driver_revision_by_hash("img", "snap", &attempt.driver_set_hash)
            .await
            .unwrap()
            .is_none());
        // ...so a retry starts a fresh record instead of reusing stale state.
        let retry = ensure_managed_revision_with_scope(
            &pool,
            "img",
            "snap",
            &ids,
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        assert_ne!(retry.id, attempt.id);
        assert_eq!(retry.status, DriverRevisionStatus::Preparing);
        // And a failed record can never become a candidate again.
        assert!(repo
            .transition_driver_revision(
                &attempt.id,
                DriverRevisionStatus::AwaitingTest,
                Some("rev-image")
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn interrupted_preparation_is_abandoned_so_a_retry_is_not_blocked() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let repo = ImageRepository::new(pool.clone());
        let now = chrono::Utc::now();
        repo.insert(&Image {
            id: "img".into(),
            name: "tank/image/windows".into(),
            kind: ImageKind::Master,
            os_type: OsType::Windows,
            size_gb: 50,
            path: "/dev/zvol/tank/image/windows".into(),
            format: crate::core::image::ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: None,
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        let ids = vec!["pkg-a".to_string()];
        // A build that died between recording its revision and finishing leaves
        // a `preparing` record behind; a live candidate must survive recovery.
        let interrupted = ensure_managed_revision_with_scope(
            &pool,
            "img",
            "snap",
            &ids,
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        let candidate = ensure_managed_revision_with_scope(
            &pool,
            "img",
            "other-snap",
            &["pkg-b".into()],
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        let candidate = mark_revision_awaiting_test(&pool, &candidate.id, "rev-image")
            .await
            .unwrap();

        assert_eq!(recover_interrupted_revisions(&pool).await.unwrap(), 1);

        let revisions = repo.list_driver_revisions("img").await.unwrap();
        let recovered = revisions
            .iter()
            .find(|revision| revision.id == interrupted.id)
            .unwrap();
        assert_eq!(recovered.status, DriverRevisionStatus::Failed);
        let kept = revisions
            .iter()
            .find(|revision| revision.id == candidate.id)
            .unwrap();
        assert_eq!(kept.status, DriverRevisionStatus::AwaitingTest);
        // The abandoned record no longer blocks an identical assignment.
        assert!(repo
            .find_driver_revision_by_hash("img", "snap", &interrupted.driver_set_hash)
            .await
            .unwrap()
            .is_none());
        let retry = ensure_managed_revision_with_scope(
            &pool,
            "img",
            "snap",
            &ids,
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        assert_ne!(retry.id, interrupted.id);
        assert_eq!(retry.status, DriverRevisionStatus::Preparing);
    }

    async fn boot_test_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let now = chrono::Utc::now();
        sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, description, created_at, updated_at) VALUES ('img', 'tank/image/windows', 'master', 'windows', 50, '/dev/zvol/tank/image/windows', 'raw', 'ready', NULL, ?, ?)")
            .bind(now.to_rfc3339())
            .bind(now.to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, target_iqn, created_at, updated_at) VALUES ('test-1', 'client-test-1', '02:00:00:00:00:71', '192.0.2.71', 'pending', 'iqn.2026-01.test:target.t1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    async fn awaiting_revision(pool: &sqlx::SqlitePool) -> ImageDriverRevision {
        let revision = ensure_managed_revision_with_scope(
            pool,
            "img",
            "snap",
            &["pkg-a".to_string()],
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        mark_revision_awaiting_test(pool, &revision.id, "rev-image")
            .await
            .unwrap()
    }

    async fn assign_test_client(pool: &sqlx::SqlitePool, image_name: &str, snapshot: &str) {
        sqlx::query("UPDATE clients SET master = ?, snapshot = ? WHERE id = 'test-1'")
            .bind(image_name)
            .bind(snapshot)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn add_revision_servicing_snapshot(pool: &sqlx::SqlitePool) {
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, description, created_at, updated_at) VALUES ('rev-image', 'tank/image/revision', 'master', 'windows', 50, '/dev/zvol/tank/image/revision', 'raw', 'ready', NULL, ?, ?)")
            .bind(&now).bind(&now).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, description, parent_id, created_at, updated_at) VALUES ('rev-snapshot', 'serviced-test', 'snapshot', 'windows', 50, '/dev/zvol/tank/image/revision', 'raw', 'ready', NULL, 'rev-image', ?, ?)")
            .bind(&now).bind(&now).execute(pool).await.unwrap();
        assign_test_client(
            pool,
            "tank/image/revision",
            "tank/image/revision@serviced-test",
        )
        .await;
    }

    async fn revision_status(pool: &sqlx::SqlitePool, id: &str) -> String {
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM windows_image_driver_revisions WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn boot_test_pass_promotes_revision_for_new_clients() {
        let pool = boot_test_pool().await;
        let revision = awaiting_revision(&pool).await;
        add_revision_servicing_snapshot(&pool).await;
        let test = start_boot_test(&pool, &revision.id, "test-1", "PCI\\VEN_8086&DEV_15F3")
            .await
            .unwrap();
        assert_eq!(test.status, crate::core::image::BootTestStatus::Candidate);
        let outcome =
            record_boot_test_result(&pool, "test-1", &revision.id, "PCI\\VEN_8086&DEV_15F3")
                .await
                .unwrap();
        assert_eq!(outcome, BootTestOutcome::Passed);
        assert_eq!(revision_status(&pool, &revision.id).await, "ready");
    }

    #[tokio::test]
    async fn boot_test_start_retries_same_client_and_rejects_a_second_client() {
        let pool = boot_test_pool().await;
        let revision = awaiting_revision(&pool).await;
        add_revision_servicing_snapshot(&pool).await;
        let first = start_boot_test(&pool, &revision.id, "test-1", "PCI\\VEN_8086&DEV_15F3")
            .await
            .unwrap();
        let retry = start_boot_test(&pool, &revision.id, "test-1", "pci/ven_8086&dev_15f3")
            .await
            .unwrap();
        assert_eq!(first.id, retry.id);

        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, snapshot, target_iqn, created_at, updated_at) VALUES ('test-2', 'client-test-2', '02:00:00:00:00:72', '192.0.2.72', 'tank/image/revision', 'tank/image/revision@serviced-test', 'iqn.2026-01.test:target.t2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            start_boot_test(&pool, &revision.id, "test-2", "PCI\\VEN_8086&DEV_15F3")
                .await
                .is_err(),
            "a second client cannot replace the active test"
        );
    }

    #[tokio::test]
    async fn boot_test_mismatch_fails_without_changing_revision() {
        for (reported_revision, reported_nic) in [
            ("other-revision", "PCI\\VEN_8086&DEV_15F3"),
            ("REV-PLACEHOLDER", "PCI\\VEN_10EC&DEV_8168"),
        ] {
            let pool = boot_test_pool().await;
            let revision = awaiting_revision(&pool).await;
            add_revision_servicing_snapshot(&pool).await;
            let reported = if reported_revision == "REV-PLACEHOLDER" {
                revision.id.clone()
            } else {
                reported_revision.to_string()
            };
            start_boot_test(&pool, &revision.id, "test-1", "PCI\\VEN_8086&DEV_15F3")
                .await
                .unwrap();
            let outcome = record_boot_test_result(&pool, "test-1", &reported, reported_nic)
                .await
                .unwrap();
            assert_eq!(
                outcome,
                BootTestOutcome::Failed,
                "report {reported}/{reported_nic}"
            );
            assert_eq!(revision_status(&pool, &revision.id).await, "awaiting-test");
        }
    }

    #[tokio::test]
    async fn changed_candidate_assignment_fails_claim_and_can_be_retried() {
        let pool = boot_test_pool().await;
        let revision = awaiting_revision(&pool).await;
        add_revision_servicing_snapshot(&pool).await;
        start_boot_test(&pool, &revision.id, "test-1", "PCI\\VEN_8086&DEV_15F3")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE clients SET master = 'tank/other', snapshot = NULL WHERE id = 'test-1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            record_boot_test_result(&pool, "test-1", &revision.id, "PCI\\VEN_8086&DEV_15F3")
                .await
                .unwrap(),
            BootTestOutcome::Failed
        );
        assert_eq!(revision_status(&pool, &revision.id).await, "awaiting-test");

        assign_test_client(
            &pool,
            "tank/image/revision",
            "tank/image/revision@serviced-test",
        )
        .await;
        start_boot_test(&pool, &revision.id, "test-1", "PCI\\VEN_8086&DEV_15F3")
            .await
            .unwrap();
        assert_eq!(
            record_boot_test_result(&pool, "test-1", &revision.id, "PCI\\VEN_8086&DEV_15F3")
                .await
                .unwrap(),
            BootTestOutcome::Passed
        );
        assert_eq!(revision_status(&pool, &revision.id).await, "ready");
    }

    #[tokio::test]
    async fn failed_promotion_rolls_back_test_pass_update() {
        let pool = boot_test_pool().await;
        let revision = awaiting_revision(&pool).await;
        add_revision_servicing_snapshot(&pool).await;
        let test = start_boot_test(&pool, &revision.id, "test-1", "PCI\\VEN_8086&DEV_15F3")
            .await
            .unwrap();
        sqlx::query("UPDATE windows_image_driver_revisions SET status = 'ready' WHERE id = ?")
            .bind(&revision.id)
            .execute(&pool)
            .await
            .unwrap();

        assert!(
            record_boot_test_result(&pool, "test-1", &revision.id, "PCI\\VEN_8086&DEV_15F3")
                .await
                .is_err()
        );
        let status: String =
            sqlx::query_scalar("SELECT status FROM windows_revision_boot_tests WHERE id = ?")
                .bind(test.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            status, "candidate",
            "the test update must roll back when promotion loses its state race"
        );
    }

    #[tokio::test]
    async fn provenance_migration_fails_unverifiable_open_rows_and_keeps_history() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql("CREATE TABLE clients (id TEXT PRIMARY KEY, master TEXT, snapshot TEXT); CREATE TABLE images (id TEXT PRIMARY KEY, name TEXT, kind TEXT, status TEXT, parent_id TEXT); CREATE TABLE windows_image_driver_revisions (id TEXT PRIMARY KEY, revision_image_id TEXT); CREATE TABLE windows_revision_boot_tests (id TEXT PRIMARY KEY, revision_id TEXT, test_client_id TEXT, expected_nic_id TEXT, status TEXT, reported_revision TEXT, reported_nic_id TEXT, result_at TEXT, created_at TEXT);")
            .execute(&pool).await.unwrap();
        sqlx::raw_sql("INSERT INTO clients VALUES ('client', 'old-image', NULL); INSERT INTO images VALUES ('img', 'old-image', 'master', 'ready', NULL); INSERT INTO windows_image_driver_revisions VALUES ('rev', 'img'); INSERT INTO windows_revision_boot_tests VALUES ('open', 'rev', 'client', 'NIC', 'candidate', NULL, NULL, NULL, '2026-01-01'); INSERT INTO windows_revision_boot_tests VALUES ('done', 'rev', 'client', 'NIC', 'passed', 'rev', 'NIC', '2026-01-02', '2026-01-01');")
            .execute(&pool).await.unwrap();
        sqlx::raw_sql(include_str!(
            "../../migrations/0011_windows_boot_test_provenance_retries.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();

        let statuses: Vec<(String, String)> =
            sqlx::query_as("SELECT id, status FROM windows_revision_boot_tests ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            statuses,
            vec![
                ("done".into(), "passed".into()),
                ("open".into(), "failed".into())
            ]
        );
        sqlx::query("INSERT INTO windows_revision_boot_tests (id, revision_id, test_client_id, expected_nic_id, candidate_image_id, candidate_snapshot, status, created_at) VALUES ('retry', 'rev', 'client', 'NIC', 'img', 'old-image@serviced-new', 'candidate', '2026-01-03')")
            .execute(&pool).await.unwrap();
    }

    #[tokio::test]
    async fn boot_test_without_candidate_changes_nothing() {
        let pool = boot_test_pool().await;
        let revision = awaiting_revision(&pool).await;
        let outcome = record_boot_test_result(
            &pool,
            "ghost-client",
            &revision.id,
            "PCI\\VEN_8086&DEV_15F3",
        )
        .await
        .unwrap();
        assert_eq!(outcome, BootTestOutcome::NoCandidate);
        assert_eq!(revision_status(&pool, &revision.id).await, "awaiting-test");
    }

    #[tokio::test]
    async fn boot_test_start_rejects_unknown_or_unready_subjects() {
        let pool = boot_test_pool().await;
        assert!(
            start_boot_test(&pool, "missing", "test-1", "PCI\\VEN_1&DEV_2")
                .await
                .is_err()
        );
        let preparing = ensure_managed_revision_with_scope(
            &pool,
            "img",
            "snap",
            &["pkg-b".to_string()],
            crate::infrastructure::pxe::WindowsDriverInstallStrategy::OfflineDism,
            &[],
            "",
        )
        .await
        .unwrap();
        assert!(
            start_boot_test(&pool, &preparing.id, "test-1", "PCI\\VEN_1&DEV_2")
                .await
                .is_err()
        );
        let revision = awaiting_revision(&pool).await;
        assert!(
            start_boot_test(&pool, &revision.id, "test-1", "PCI\\VEN_1&DEV_2")
                .await
                .is_err(),
            "must reject a client that is not booting the candidate"
        );
        add_revision_servicing_snapshot(&pool).await;
        assert!(
            start_boot_test(&pool, &revision.id, "ghost", "PCI\\VEN_1&DEV_2")
                .await
                .is_err()
        );
        assert!(start_boot_test(&pool, &revision.id, "test-1", "")
            .await
            .is_err());
    }
}
