use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use uuid::Uuid;

use crate::{
    core::image::{
        BootProbe, CreateImageRequest, DriverRevisionStatus, HealthCheckStatus, Image, ImageFormat,
        ImageHealth, ImageHealthCheck, ImageInfo, ImageKind, ImportImageRequest, OsType,
        UpdateImageRequest,
    },
    infrastructure::image::{ImageBackend, ZfsImageBackend},
    persistence::repositories::image::ImageRepository,
    validation::validate_zfs_name,
};

const IMPORT_STAGE_PREFIX: &str = ".disk-image-upload-";
const IMPORT_STAGE_ID_LENGTH: usize = 16;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ImageImportError {
    #[error("An image with that name already exists")]
    Exists,
    #[error("Insufficient server storage for the disk image")]
    NoSpace,
    #[error("Configure an image pool before importing a disk image")]
    NoPool,
    #[error("Invalid image name or OS type")]
    InvalidMetadata,
}

#[derive(Debug, thiserror::Error)]
#[error("Master image is reserved for Super Client. Select a snapshot to boot this image.")]
pub(crate) struct SuperMasterAssignmentReserved;

/// What became of changes offered to an image by
/// [`ImageService::publish_into_source`].
#[derive(Debug)]
pub enum Publication {
    /// The image has the new snapshot.
    Added,
    /// The image could not take them and is unchanged; the reason says why.
    Refused(String),
}

/// Image orchestration: run synchronous storage work on blocking workers,
/// using the existing runtime for database awaits.
#[derive(Clone)]
pub struct ImageService {
    repository: ImageRepository,
    backend: Arc<dyn ImageBackend>,
    master_mutations: Arc<tokio::sync::Mutex<()>>,
}

/// A unit of storage orchestration that may block and still awaits the
/// database internally; it therefore has to run on a blocking-pool thread.
type BlockingJob<T> = Pin<Box<dyn Future<Output = Result<T>> + Send>>;

fn health_check(
    id: &str,
    label: &str,
    status: HealthCheckStatus,
    detail: impl Into<String>,
) -> ImageHealthCheck {
    ImageHealthCheck {
        id: id.to_string(),
        label: label.to_string(),
        status,
        detail: detail.into(),
    }
}

fn is_linux_filesystem(filesystem: &str) -> bool {
    matches!(
        filesystem.to_ascii_lowercase().as_str(),
        "ext2" | "ext3" | "ext4" | "xfs" | "btrfs" | "f2fs"
    )
}

impl ImageService {
    pub fn new(repository: ImageRepository) -> Self {
        Self {
            repository,
            backend: Arc::new(ZfsImageBackend::new()),
            master_mutations: Default::default(),
        }
    }

    pub fn with_backend(repository: ImageRepository, backend: Arc<dyn ImageBackend>) -> Self {
        Self {
            repository,
            backend,
            master_mutations: Default::default(),
        }
    }

    pub(crate) async fn lock_master_mutations(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.master_mutations.clone().lock_owned().await
    }

    pub(crate) async fn lock_direct_assignment(
        &self,
        dataset: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        let guard = self.lock_master_mutations().await;
        anyhow::ensure!(
            !self.super_reserves_dataset(dataset).await?,
            SuperMasterAssignmentReserved
        );
        Ok(guard)
    }

    pub(crate) async fn super_reserves_dataset(&self, dataset: &str) -> Result<bool> {
        self.repository.super_reserves_dataset(dataset).await
    }

    /// Run a storage job on the blocking pool while database awaits inside it
    /// keep working.
    ///
    /// `Handle::block_on` is safe on a blocking-pool thread because it is not
    /// an async execution context; the request worker stays free meanwhile.
    /// Only call from async context, and never run blocking-pool work from
    /// inside a job: the pool is finite and nesting can starve it.
    async fn run_blocking<T, F>(&self, job: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(ImageService) -> BlockingJob<T> + Send + 'static,
    {
        let service = self.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || runtime.block_on(job(service)))
            .await
            .context("image worker failed")?
    }

    pub async fn list(&self) -> Result<Vec<Image>> {
        let mut images = self.repository.list().await?;
        let hidden: HashSet<String> = images
            .iter()
            .filter(|image| matches!(image.status.as_str(), "draft" | "verifying"))
            .map(|image| image.id.clone())
            .collect();
        images.retain(|image| {
            !hidden.contains(image.id.as_str())
                && image
                    .parent_id
                    .as_deref()
                    .map_or(true, |parent| !hidden.contains(parent))
        });
        if images.is_empty() {
            return Ok(images);
        }

        let names_by_id: HashMap<&str, &str> = images
            .iter()
            .map(|image| (image.id.as_str(), image.name.as_str()))
            .collect();
        let names = images
            .iter()
            .map(|image| {
                if image.kind != ImageKind::Snapshot {
                    return Ok(image.name.clone());
                }
                let parent = image
                    .parent_id
                    .as_deref()
                    .and_then(|id| names_by_id.get(id))
                    .with_context(|| format!("snapshot '{}' has no parent image", image.name))?;
                Ok(format!("{parent}@{}", image.name))
            })
            .collect::<Result<Vec<_>>>()?;
        let backend = self.backend.clone();
        let present = tokio::task::spawn_blocking(move || backend.check_presence(&names))
            .await
            .context("image worker failed")??;
        for (image, exists) in images.iter_mut().zip(present) {
            if !exists {
                image.status = "missing".to_owned();
            }
        }
        Ok(images)
    }

    /// Read live ZFS clone origins for the image catalog.
    /// Resolve registered snapshots in ZFS creation order for destructive confirmations.
    pub async fn storage_ordered_snapshots(
        &self,
        image_id: &str,
        latest_only: bool,
    ) -> Result<Vec<Image>> {
        let image = self.get(image_id).await?;
        let mut registered: HashMap<_, _> = self
            .snapshots(&image.id)
            .await?
            .into_iter()
            .map(|snapshot| (snapshot.name.clone(), snapshot))
            .collect();
        let backend = self.backend.clone();
        let names = tokio::task::spawn_blocking(move || backend.info(&image.name))
            .await??
            .snapshots;
        if latest_only {
            return Ok(names
                .last()
                .and_then(|name| registered.remove(name))
                .into_iter()
                .collect());
        }
        names
            .into_iter()
            .map(|name| {
                registered.remove(&name).with_context(|| {
                    format!("Untracked ZFS snapshot '{name}'; import it before rolling back")
                })
            })
            .collect()
    }

    pub async fn clone_origins(&self) -> Result<HashMap<String, String>> {
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || backend.clone_origins())
            .await
            .context("image worker failed")?
    }

    pub async fn get(&self, id_or_name: &str) -> Result<Image> {
        self.repository
            .get(id_or_name)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Image not found: {}", id_or_name))
    }

    pub async fn get_optional(&self, id_or_name: &str) -> Result<Option<Image>> {
        self.repository.get(id_or_name).await
    }

    pub async fn create(&self, request: CreateImageRequest) -> Result<Image> {
        self.run_blocking(move |service| {
            Box::pin(async move { service.create_blocking(request, "ready").await })
        })
        .await
    }

    pub async fn create_draft(&self, request: CreateImageRequest) -> Result<Image> {
        self.run_blocking(move |service| {
            Box::pin(async move { service.create_blocking(request, "draft").await })
        })
        .await
    }

    /// Validate a public Windows master and its immutable ready snapshot without
    /// touching storage. Creation repeats this check before cloning.
    pub async fn adaptation_source(&self, source_id: &str, snapshot_name: &str) -> Result<Image> {
        let source = self.get(source_id).await?;
        ensure_public_image(&source)?;
        anyhow::ensure!(
            source.kind == ImageKind::Master
                && source.os_type == OsType::Windows
                && source.status == "ready",
            "adaptation requires a ready public Windows master"
        );
        anyhow::ensure!(
            self.snapshots(&source.id)
                .await?
                .iter()
                .any(|snapshot| { snapshot.name == snapshot_name && snapshot.status == "ready" }),
            "adaptation requires a ready snapshot of the source master"
        );
        Ok(source)
    }

    /// Clone an immutable Windows source into a private factory-owned master.
    /// No source promotion, rollback, or client disk mutation is performed.
    pub async fn create_adaptation_draft(
        &self,
        source_id: &str,
        snapshot_name: &str,
        new_name: &str,
    ) -> Result<Image> {
        let (source_id, snapshot_name, new_name) = (
            source_id.to_owned(),
            snapshot_name.to_owned(),
            new_name.to_owned(),
        );
        self.run_blocking(move |service| {
            Box::pin(async move {
                service
                    .adaptation_source(&source_id, &snapshot_name)
                    .await?;
                service
                    .create_image_from_snapshot(
                        &source_id,
                        &snapshot_name,
                        &new_name,
                        ImageKind::Master,
                        "draft",
                        false,
                    )
                    .await
            })
        })
        .await
    }

    pub async fn publish_draft(&self, id: &str, description: String) -> Result<Image> {
        let id = id.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move {
                let _guard = service.lock_master_mutations().await;
                let mut image = service.get(&id).await?;
                if image.status != "draft" {
                    // A retry after the draft was already published (for
                    // example an interrupted refused-adaptation publication)
                    // must succeed without changing the image again.
                    anyhow::ensure!(
                        image.status == "ready",
                        "only a draft image can be published"
                    );
                    return Ok(image);
                }
                let expected = image.updated_at;
                image.status = "ready".into();
                image.description = Some(description);
                image.updated_at = Utc::now();
                service.repository.update(&image, expected).await?;
                Ok(image)
            })
        })
        .await
    }

    /// Keep a failed image build visible and removable instead of hiding its
    /// partially written ZVOL as an unreachable draft.
    pub async fn fail_draft(&self, id: &str) -> Result<Image> {
        let _guard = self.lock_master_mutations().await;
        let mut image = self.get(id).await?;
        let expected = image.updated_at;
        anyhow::ensure!(
            image.status == "draft",
            "only a draft image can be marked failed"
        );
        image.status = "failed".into();
        image.description =
            Some("Linux image build failed; delete and recreate it to retry.".into());
        image.updated_at = Utc::now();
        self.repository.update(&image, expected).await?;
        Ok(image)
    }

    pub async fn publish_verified_draft(
        &self,
        session: &crate::persistence::repositories::installation::InstallationSession,
        draft_id: &str,
        published_id: &str,
        result: &serde_json::Value,
        message: &str,
    ) -> Result<()> {
        self.repository
            .publish_verified_draft(session, draft_id, published_id, result, message)
            .await
    }

    /// Delete a private image only when its current lifecycle status matches the caller's.
    /// Missing images are treated as already cleaned up so interrupted cleanup can be retried.
    pub async fn delete_session_image(&self, id: &str, status: &str) -> Result<()> {
        let Some(image) = self.get_optional(id).await? else {
            return Ok(());
        };
        anyhow::ensure!(image.status == status, "session image status changed");
        let id = id.to_owned();
        let status = status.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move { service.delete_private_blocking(&id, &status, None).await })
        })
        .await
    }

    pub(crate) async fn delete_published_cleanup_image(
        &self,
        session_id: &str,
        image_id: &str,
        status: &str,
    ) -> Result<()> {
        let (session_id, image_id, status) = (
            session_id.to_owned(),
            image_id.to_owned(),
            status.to_owned(),
        );
        self.run_blocking(move |service| {
            Box::pin(async move {
                service
                    .delete_private_blocking(&image_id, &status, Some(&session_id))
                    .await
            })
        })
        .await
    }

    async fn delete_private_blocking(
        &self,
        id: &str,
        status: &str,
        published_session: Option<&str>,
    ) -> Result<()> {
        let Some(image) = self.get_optional(id).await? else {
            // Missing images are treated as already cleaned up so interrupted
            // cleanup can be retried.
            return Ok(());
        };
        anyhow::ensure!(image.status == status, "session image status changed");
        let storage_name = match image.kind {
            ImageKind::Snapshot => {
                let parent = image
                    .parent_id
                    .as_deref()
                    .context("session snapshot has no parent")?;
                format!("{}@{}", self.get(parent).await?.name, image.name)
            }
            ImageKind::Master | ImageKind::Clone => image.name.clone(),
        };
        if image.kind != ImageKind::Snapshot {
            anyhow::ensure!(
                !self
                    .repository
                    .list()
                    .await?
                    .iter()
                    .any(|item| item.parent_id.as_deref() == Some(&image.id)),
                "session image has dependent snapshots or clones"
            );
        }
        let missing = !self.backend.exists(&storage_name)?;
        let transaction = if let Some(session) = published_session {
            self.repository
                .begin_published_cleanup_delete(session, &image.id, missing)
                .await?
        } else {
            self.repository
                .begin_delete(&image.id, missing, &[])
                .await?
                .0
        };
        if !missing {
            let destroyed = if image.kind == ImageKind::Snapshot {
                let (parent, snapshot) = storage_name
                    .rsplit_once('@')
                    .context("snapshot name is invalid")?;
                self.backend.destroy_snapshot(parent, snapshot)
            } else {
                self.backend.destroy(&storage_name)
            };
            if let Err(error) = destroyed {
                drop(transaction);
                return Err(error).context("failed to destroy session image storage");
            }
        }
        transaction.commit().await?;
        Ok(())
    }

    async fn create_blocking(&self, request: CreateImageRequest, status: &str) -> Result<Image> {
        let _guard = self.lock_master_mutations().await;
        validate_create_request(&request)?;

        let os_type = request.os_type.parse::<OsType>()?;

        let format = request
            .format
            .as_deref()
            .unwrap_or("raw")
            .parse::<ImageFormat>()?;

        let parent = self.backend.image_parent()?;

        let zfs_name = format!("{}/{}", parent, request.name);

        if self.backend.exists(&zfs_name)? {
            bail!("image '{}' already exists", zfs_name);
        }

        self.backend
            .create_volume(&zfs_name, request.size_gb)
            .context("failed to create ZFS image volume")?;

        if let Err(error) = self.backend.set_os_type(&zfs_name, &request.os_type) {
            return Err(
                self.cleanup_volume(&zfs_name, error.context("failed to set image OS type"))
            );
        }

        let now = Utc::now();

        let image = Image {
            id: Uuid::new_v4().to_string(),

            name: zfs_name.clone(),

            kind: ImageKind::Master,

            os_type,

            size_gb: request.size_gb,

            path: PathBuf::from(format!("/dev/zvol/{}", zfs_name)),

            format,

            status: status.to_string(),

            description: request.description,

            parent_id: None,

            source_snapshot: None,

            checksum: None,

            is_default: false,

            created_at: now,

            updated_at: now,
        };

        if let Err(error) = self.repository.insert(&image).await {
            return Err(
                self.cleanup_volume(&zfs_name, error.context("failed to persist image metadata"))
            );
        }

        Ok(image)
    }

    fn cleanup_volume(&self, dataset: &str, error: anyhow::Error) -> anyhow::Error {
        match self.backend.destroy(dataset) {
            Ok(()) => error,
            Err(cleanup) => {
                tracing::error!(dataset, %cleanup, "Image volume cleanup failed, manual recovery required");
                error.context(format!("failed to remove {dataset}: {cleanup:#}"))
            }
        }
    }

    pub async fn rename(&self, id: &str, new_name: &str) -> Result<Image> {
        self.update(
            id,
            UpdateImageRequest {
                name: Some(new_name.into()),
                os_type: None,
                description: None,
                status: None,
            },
        )
        .await
    }

    pub(crate) async fn recover_image_storage(&self) -> Result<()> {
        self.run_blocking(|service| Box::pin(async move {
            let _guard = service.lock_master_mutations().await;
            for record in service.repository.image_storage_recovery().await? {
                if let Err(error) = service.recover_image_storage_record(&record).await {
                    tracing::error!(dataset = %record.dataset, %error, "Image storage recovery is pending");
                }
            }
            Ok(())
        })).await
    }

    async fn recover_image_storage_record(
        &self,
        record: &crate::persistence::repositories::image::ImageStorageRecovery,
    ) -> Result<()> {
        let image = self.repository.get(&record.image_id).await?;
        let current = image.as_ref().map(|image| image.name.as_str());
        let destination_exists = self.backend.exists(&record.dataset)?;
        if current == Some(record.dataset.as_str()) && destination_exists {
            return self
                .repository
                .clear_storage_recovery(&record.dataset)
                .await;
        }
        if let Some(old) = &record.old_dataset {
            anyhow::ensure!(current == Some(old), "image metadata changed during rename");
            let original_exists = self.backend.exists(old)?;
            anyhow::ensure!(
                original_exists != destination_exists,
                "rename has an ambiguous dataset state"
            );
            if destination_exists {
                self.backend.validate_unmounted(&record.dataset)?;
                self.backend.rename(&record.dataset, old)?;
            }
            if let Some(os_type) = &record.old_os {
                self.backend.set_os_type(old, os_type)?;
            }
        } else if destination_exists {
            anyhow::ensure!(
                self.repository.get(&record.dataset).await?.is_none(),
                "unpublished import destination is now registered"
            );
            anyhow::ensure!(
                self.backend
                    .owns_pending_import(&record.dataset, &record.image_id)?,
                "unpublished import volume lacks matching ownership; retained for inspection"
            );
            self.backend.validate_unmounted(&record.dataset)?;
            self.backend.destroy(&record.dataset)?;
        }
        self.repository
            .clear_storage_recovery(&record.dataset)
            .await
    }

    async fn ensure_not_super_master(&self, id: &str) -> Result<()> {
        anyhow::ensure!(
            !self.repository.has_super_master_reservation(id).await?,
            "Master image is reserved for Super Client"
        );
        Ok(())
    }

    pub async fn update(&self, id: &str, request: UpdateImageRequest) -> Result<Image> {
        let id = id.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move { service.update_blocking(&id, request).await })
        })
        .await
    }

    async fn update_blocking(&self, id: &str, request: UpdateImageRequest) -> Result<Image> {
        let os = request
            .os_type
            .as_deref()
            .map(str::parse::<OsType>)
            .transpose()?;
        anyhow::ensure!(
            !request
                .status
                .as_deref()
                .is_some_and(|status| matches!(status, "draft" | "verifying")),
            "private image statuses are managed by installation sessions"
        );
        let _guard = self.lock_master_mutations().await;
        let original = self.get(id).await?;
        let expected = original.updated_at;
        anyhow::ensure!(
            !self
                .repository
                .image_storage_recovery()
                .await?
                .iter()
                .any(|row| row.image_id == original.id),
            "image storage recovery is pending"
        );
        ensure_public_image(&original)?;
        let mut image = original.clone();
        if let Some(name) = request.name {
            validate_zfs_name(&name)?;
            self.ensure_not_super_master(&image.id).await?;
            anyhow::ensure!(
                image.parent_id.is_none(),
                "snapshots cannot be renamed as images"
            );
            image.name = format!("{}/{}", parent_dataset(&original.name)?, name);
            image.path = PathBuf::from(format!("/dev/zvol/{}", image.name));
            anyhow::ensure!(
                self.backend.exists(&original.name)?,
                "source image storage is missing"
            );
            anyhow::ensure!(
                !self.backend.exists(&image.name)?,
                "image '{}' already exists",
                image.name
            );
            self.backend.validate_unmounted(&original.name)?;
            self.repository
                .reserve_rename(&original, &image.name, os.is_some())
                .await?;
            self.backend.rename(&original.name, &image.name)?;
        }
        let restore_os = os.is_some();
        let result = async {
            if let Some(os) = os {
                self.backend.set_os_type(&image.name, os.as_str())?;
                image.os_type = os;
            }
            if let Some(description) = request.description {
                image.description = Some(description);
            }
            if let Some(status) = request.status {
                image.status = status;
            }
            image.updated_at = Utc::now();
            self.repository.update(&image, expected).await
        }
        .await;
        if let Err(mut error) = result {
            let mut recovered = true;
            // Undo storage changes in reverse order, attempting both even if one fails.
            if restore_os {
                if let Err(rollback) = self
                    .backend
                    .set_os_type(&image.name, original.os_type.as_str())
                {
                    recovered = false;
                    tracing::error!(dataset=%image.name, %rollback, "Image OS rollback failed");
                    error = error.context(format!(
                        "failed to restore OS property on {}: {rollback:#}",
                        image.name
                    ));
                }
            }
            if image.name != original.name {
                if let Err(rollback) = self.backend.rename(&image.name, &original.name) {
                    recovered = false;
                    tracing::error!(dataset=%image.name, original=%original.name, %rollback, "Image rename rollback failed");
                    error = error.context(format!(
                        "failed to rename {} back to {}: {rollback:#}",
                        image.name, original.name
                    ));
                }
                if recovered {
                    if let Err(cleanup) = self.repository.clear_storage_recovery(&image.name).await
                    {
                        error = error.context(format!(
                            "could not clear completed rename recovery: {cleanup:#}"
                        ));
                    }
                }
            }
            return Err(error);
        }
        if image.name != original.name {
            self.repository.clear_storage_recovery(&image.name).await?;
        }
        Ok(image)
    }

    pub async fn clone_image(
        &self,
        source_id: &str,
        snapshot_name: &str,
        new_name: &str,
    ) -> Result<Image> {
        self.clone_with_status(source_id, snapshot_name, new_name, "ready")
            .await
    }

    pub(crate) async fn clone_for_servicing(
        &self,
        source_id: &str,
        snapshot_name: &str,
        new_name: &str,
    ) -> Result<Image> {
        self.clone_with_status(source_id, snapshot_name, new_name, "preparing")
            .await
    }

    async fn clone_with_status(
        &self,
        source_id: &str,
        snapshot_name: &str,
        new_name: &str,
        status: &'static str,
    ) -> Result<Image> {
        let source_id = source_id.to_owned();
        let snapshot_name = snapshot_name.to_owned();
        let new_name = new_name.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move {
                service
                    .clone_image_blocking(&source_id, &snapshot_name, &new_name, status)
                    .await
            })
        })
        .await
    }

    /// Create a new master from a snapshot without rolling back the source.
    /// The source image and its newer snapshots are left untouched.
    pub async fn apply_snapshot(
        &self,
        source_id: &str,
        snapshot_name: &str,
        new_name: &str,
    ) -> Result<Image> {
        let source_id = source_id.to_owned();
        let snapshot_name = snapshot_name.to_owned();
        let new_name = new_name.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move {
                service
                    .create_image_from_snapshot(
                        &source_id,
                        &snapshot_name,
                        &new_name,
                        ImageKind::Master,
                        "ready",
                        false,
                    )
                    .await
            })
        })
        .await
    }

    async fn clone_image_blocking(
        &self,
        source_id: &str,
        snapshot_name: &str,
        new_name: &str,
        status: &str,
    ) -> Result<Image> {
        self.create_image_from_snapshot(
            source_id,
            snapshot_name,
            new_name,
            ImageKind::Clone,
            status,
            false,
        )
        .await
    }

    /// Clone a snapshot into a new dataset and persist it as either a dependent
    /// clone or an independent logical master. Neither path promotes or alters
    /// the source snapshot.
    async fn create_image_from_snapshot(
        &self,
        source_id: &str,
        snapshot_name: &str,
        new_name: &str,
        kind: ImageKind,
        status: &str,
        allow_draft_source: bool,
    ) -> Result<Image> {
        let _guard = self.lock_master_mutations().await;
        if !matches!(kind, ImageKind::Master | ImageKind::Clone) {
            bail!("snapshot derivatives must be a master or clone");
        }

        validate_zfs_name(new_name)?;

        if snapshot_name.trim().is_empty() {
            bail!("snapshot name cannot be empty");
        }

        let source = self.get(source_id).await?;
        if !allow_draft_source {
            ensure_public_image(&source)?;
        }

        /*
         * A new image can be created from either:
         *
         *     master -> snapshot -> clone
         *
         * or:
         *
         *     clone -> snapshot -> clone
         *
         * A snapshot itself cannot be used as the owning image.
         */
        match source.kind {
            ImageKind::Master | ImageKind::Clone => {}
            ImageKind::Snapshot => {
                bail!("cannot create an image from a snapshot record directly");
            }
        }

        /*
         * Snapshots belonging to this image are represented by child
         * Image records.
         */
        let snapshots = if allow_draft_source {
            self.repository
                .list()
                .await?
                .into_iter()
                .filter(|image| {
                    image.kind == ImageKind::Snapshot
                        && image.parent_id.as_deref() == Some(source.id.as_str())
                })
                .collect()
        } else {
            self.snapshots(&source.id).await?
        };

        let snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.name == snapshot_name)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "snapshot '{}' not found for '{}'",
                    snapshot_name,
                    source.name
                )
            })?;

        if snapshot.kind != ImageKind::Snapshot {
            bail!("'{}' is not a snapshot of '{}'", snapshot_name, source.name);
        }

        /*
         * Construct the real ZFS snapshot identifier:
         *
         *     diskless/image-disk/stage3e-test@v1
         */
        let snapshot_source = format!("{}@{}", source.name, snapshot.name);

        let parent = parent_dataset(&source.name)?;

        let destination = format!("{}/{}", parent, new_name);

        let exists = self.backend.exists(&destination)?;
        if exists {
            anyhow::ensure!(
                allow_draft_source
                    && status == "verifying"
                    && source.status == "draft"
                    && self.backend.clone_origin(&destination)?.as_deref()
                        == Some(snapshot_source.as_str()),
                "image '{}' already exists",
                destination
            );
            if let Some(image) = self.get_optional(&destination).await? {
                anyhow::ensure!(
                    image.status == "verifying"
                        && image.kind == ImageKind::Clone
                        && image.parent_id.as_deref() == Some(source.id.as_str())
                        && image.source_snapshot.as_deref() == Some(snapshot_name),
                    "existing verification candidate has different ownership"
                );
                return Ok(image);
            }
        } else {
            self.backend
                .clone_image(&snapshot_source, &destination)
                .context("failed to clone ZFS snapshot")?;
        }

        let now = Utc::now();
        let is_clone = kind == ImageKind::Clone;

        let image = Image {
            id: Uuid::new_v4().to_string(),

            name: destination.clone(),

            kind,

            os_type: source.os_type,

            size_gb: source.size_gb,

            path: PathBuf::from(format!("/dev/zvol/{}", destination)),

            format: source.format,

            status: status.to_owned(),

            description: Some(if is_clone {
                format!("Clone of {}@{}", source.name, snapshot.name)
            } else {
                format!("Restore point of {}@{}", source.name, snapshot.name)
            }),

            /*
             * A clone keeps its logical source image. An applied restore point
             * becomes a master so it can be assigned to clients directly.
             */
            parent_id: is_clone.then(|| source.id.clone()),

            /*
             * Record the exact snapshot used to create this clone.
             */
            source_snapshot: is_clone.then(|| snapshot.name.clone()),

            checksum: None,

            is_default: false,

            created_at: now,

            updated_at: now,
        };

        if let Err(error) = self.repository.insert(&image).await {
            let error = error.context("failed to persist image from snapshot");
            return Err(if exists {
                error
            } else {
                self.cleanup_volume(&destination, error)
            });
        }

        Ok(image)
    }

    /// Publish a completed servicing clone without ZFS promotion, preserving source snapshots.
    pub async fn publish_serviced_clone(&self, id: &str) -> Result<Image> {
        let _guard = self.lock_master_mutations().await;
        let mut image = self.get(id).await?;
        let expected = image.updated_at;
        ensure_public_image(&image)?;
        if image.kind != ImageKind::Clone
            || image.status != "preparing"
            || self.snapshots(id).await?.is_empty()
        {
            bail!("only a completed servicing clone with a snapshot can be published");
        }
        image.kind = ImageKind::Master;
        image.parent_id = None;
        image.source_snapshot = None;
        image.status = "ready".into();
        image.updated_at = Utc::now();
        self.repository.update(&image, expected).await?;
        Ok(image)
    }

    pub async fn rollback_snapshot(
        &self,
        master_id_or_name: &str,
        snapshot_name: &str,
        prune_newer_snapshots: bool,
        expected_newer_snapshots: &[String],
    ) -> Result<usize> {
        let master_id_or_name = master_id_or_name.to_owned();
        let snapshot_name = snapshot_name.to_owned();
        let expected_newer_snapshots = expected_newer_snapshots.to_vec();
        self.run_blocking(move |service| {
            Box::pin(async move {
                service
                    .rollback_snapshot_blocking(
                        &master_id_or_name,
                        &snapshot_name,
                        prune_newer_snapshots,
                        &expected_newer_snapshots,
                    )
                    .await
            })
        })
        .await
    }

    async fn rollback_snapshot_blocking(
        &self,
        master_id_or_name: &str,
        snapshot_name: &str,
        prune_newer_snapshots: bool,
        expected_newer_snapshots: &[String],
    ) -> Result<usize> {
        let _guard = self.lock_master_mutations().await;
        let master = self.get(master_id_or_name).await?;
        self.ensure_not_super_master(&master.id).await?;

        if master.kind == ImageKind::Snapshot {
            bail!("cannot rollback a snapshot");
        }

        let snapshots = self.snapshots(&master.id).await?;

        let target = snapshots
            .iter()
            .find(|snapshot| snapshot.name == snapshot_name)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "snapshot '{}' not found for '{}'",
                    snapshot_name,
                    master.name
                )
            })?;

        // `zfs rollback -r` also destroys snapshots that have no metadata row.
        // Refuse instead of silently deleting operator- or replication-created
        // snapshots; `import-scan` can register them first.
        let tracked_names: HashSet<&str> = snapshots
            .iter()
            .map(|snapshot| snapshot.name.as_str())
            .collect();
        let storage = self.backend.info(&master.name)?;
        let untracked: Vec<&str> = storage
            .snapshots
            .iter()
            .map(String::as_str)
            .filter(|name| !tracked_names.contains(name))
            .collect();
        if !untracked.is_empty() {
            bail!(
                "cannot rollback while untracked ZFS snapshots exist: {}; import or remove them first",
                untracked.join(", ")
            );
        }

        let target_index = storage
            .snapshots
            .iter()
            .position(|name| name == &target.name)
            .context("rollback target is missing from ZFS")?;
        let newer_snapshots: Vec<&Image> = snapshots
            .iter()
            .filter(|snapshot| storage.snapshots[target_index + 1..].contains(&snapshot.name))
            .collect();
        let newer_ids: Vec<String> = newer_snapshots
            .iter()
            .map(|snapshot| snapshot.id.clone())
            .collect();
        let newer_names: Vec<String> = newer_snapshots
            .iter()
            .map(|snapshot| snapshot.name.clone())
            .collect();

        if !newer_ids.is_empty() && !prune_newer_snapshots {
            bail!("rollback would delete newer snapshots; explicit prune approval is required");
        }
        if prune_newer_snapshots {
            let mut expected = expected_newer_snapshots.to_vec();
            let mut actual = newer_names.clone();
            expected.sort();
            actual.sort();
            if expected != actual {
                bail!("newer snapshots changed since confirmation; refresh and retry");
            }
        }
        if self
            .repository
            .has_non_snapshot_children(&master.id)
            .await?
        {
            bail!("cannot rollback an image with dependent clones");
        }
        if self.repository.has_pending_installation(&master.id).await? {
            bail!("cannot rollback an image with a pending installer session");
        }
        let assigned_clients = self
            .repository
            .clients_assigned_to_snapshots(&master.name, &newer_names)
            .await?;
        if !assigned_clients.is_empty() {
            bail!(
                "cannot rollback while clients are assigned to newer snapshots: {}",
                assigned_clients.join(", ")
            );
        }
        for target_iqn in self
            .repository
            .assigned_client_targets(&master.name)
            .await?
        {
            if crate::infrastructure::iscsi::target_has_active_sessions(&target_iqn)? {
                bail!("cannot rollback while a client has an active iSCSI session");
            }
        }

        let transaction = self.repository.begin_delete_snapshots(&newer_ids).await?;
        if newer_ids.is_empty() {
            self.backend
                .rollback_latest_snapshot(&master.name, &target.name)?;
        } else {
            self.backend.rollback_snapshot(&master.name, &target.name)?;
        }
        transaction.commit().await?;

        Ok(newer_ids.len())
    }

    pub(crate) fn import_stage(root: &Path) -> Result<(tempfile::TempDir, PathBuf)> {
        let root = root.canonicalize()?;
        let fs = rustix::fs::statfs(&root)?;
        anyhow::ensure!(
            !root.starts_with("/tmp")
                && !root.starts_with("/var/tmp")
                && !matches!(fs.f_type as u64, 0x01021994 | 0x858458f6),
            "disk image staging requires persistent storage"
        );
        let stage = tempfile::Builder::new()
            .prefix(IMPORT_STAGE_PREFIX)
            .rand_bytes(IMPORT_STAGE_ID_LENGTH)
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir_in(root)
            .context("failed to create disk image stage")?;
        let source = stage.path().join(Uuid::new_v4().to_string());
        Ok((stage, source))
    }

    pub(crate) fn staging_capacity(path: &Path) -> Result<u64> {
        Ok(fs2::available_space(path)?.saturating_sub(64 * 1024 * 1024))
    }

    pub(crate) fn reconcile_import_stages(root: &Path) -> Result<()> {
        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && entry
                    .file_name()
                    .as_encoded_bytes()
                    .strip_prefix(IMPORT_STAGE_PREFIX.as_bytes())
                    .is_some_and(|id| {
                        id.len() == IMPORT_STAGE_ID_LENGTH
                            && id.iter().all(u8::is_ascii_alphanumeric)
                    })
            {
                std::fs::remove_dir_all(entry.path())
                    .context("failed to remove abandoned disk image stage")?;
            }
        }
        Ok(())
    }

    pub async fn import(
        &self,
        request: ImportImageRequest,
        stage: tempfile::TempDir,
        source: PathBuf,
    ) -> Result<Image> {
        self.run_blocking(move |service| {
            Box::pin(async move {
                let result = service.import_blocking(request, &source).await;
                if let Err(error) = stage.close() {
                    tracing::error!(%error, "Could not clean up disk image staging");
                }
                result
            })
        })
        .await
    }

    pub async fn import_path(&self, request: ImportImageRequest) -> Result<Image> {
        self.run_blocking(move |service| {
            Box::pin(async move {
                let source = PathBuf::from(&request.source_path);
                service.import_blocking(request, &source).await
            })
        })
        .await
    }

    pub(crate) async fn preflight_import(&self, name: String) -> Result<()> {
        self.run_blocking(move |service| {
            Box::pin(async move { service.import_destination(&name).map(|_| ()) })
        })
        .await
    }

    fn import_destination(&self, name: &str) -> Result<(String, u64)> {
        validate_zfs_name(name).map_err(|_| ImageImportError::InvalidMetadata)?;
        let parent = self
            .backend
            .image_parent()
            .context(ImageImportError::NoPool)?;
        let destination = format!("{parent}/{name}");
        if self.backend.exists(&destination)? {
            bail!(ImageImportError::Exists);
        }
        let pool = parent.split('/').next().context(ImageImportError::NoPool)?;
        let free = crate::infrastructure::zfs::pool_free_bytes(pool)?;
        const GIB: u64 = 1024 * 1024 * 1024;
        anyhow::ensure!(free >= GIB, ImageImportError::NoSpace);
        Ok((destination, free / GIB))
    }

    async fn import_blocking(&self, request: ImportImageRequest, source: &Path) -> Result<Image> {
        use crate::infrastructure::image::conversion::ImageSourceError;
        use crate::infrastructure::image::{ImageConversionBackend, QemuImgBackend};
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

        let _guard = self.lock_master_mutations().await;
        request
            .os_type
            .parse::<OsType>()
            .map_err(|_| ImageImportError::InvalidMetadata)?;
        let (destination, available_gib) = self.import_destination(&request.name)?;
        let input = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(source)
            .context(ImageSourceError::Invalid)?;
        anyhow::ensure!(input.metadata()?.is_file(), ImageSourceError::Invalid);

        // Pin the inode across probing, conversion and raw copying. The PID
        // makes this descriptor path usable by the existing external tools.
        let pinned = PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            input.as_raw_fd()
        ));
        let source_info = QemuImgBackend::new().info(&pinned)?;
        let size_bytes = source_info.virtual_size;
        anyhow::ensure!(size_bytes != 0, ImageSourceError::Invalid);
        anyhow::ensure!(
            size_bytes.div_ceil(1024 * 1024 * 1024) <= available_gib,
            ImageImportError::NoSpace
        );

        let image_id = Uuid::new_v4().to_string();
        self.repository
            .reserve_image_volume(&destination, &image_id)
            .await?;
        let result = self
            .import_volume(
                &request,
                &pinned,
                source_info.format,
                &destination,
                size_bytes,
                image_id,
            )
            .await;
        if result.is_ok() || matches!(self.backend.exists(&destination), Ok(false)) {
            self.repository.clear_storage_recovery(&destination).await?;
        } else {
            tracing::error!(dataset = %destination, "Image import needs storage recovery; inspect retained volume before removing it");
        }
        result
    }

    async fn import_volume(
        &self,
        request: &ImportImageRequest,
        source: &Path,
        source_format: ImageFormat,
        destination: &str,
        size_bytes: u64,
        image_id: String,
    ) -> Result<Image> {
        let os_type = request.os_type.parse::<OsType>()?;
        self.backend
            .import_recoverable(source, source_format, destination, size_bytes, &image_id)
            .context("failed to import source image")?;

        if let Err(error) = self.backend.set_os_type(destination, &request.os_type) {
            return Err(self.cleanup_volume(
                destination,
                error.context("failed to set imported image OS type"),
            ));
        }

        let image = Image {
            id: image_id,

            name: destination.to_owned(),

            kind: ImageKind::Master,

            os_type,

            size_gb: size_bytes.div_ceil(1024 * 1024 * 1024),

            path: PathBuf::from(format!("/dev/zvol/{}", destination)),

            format: ImageFormat::Raw,

            status: "ready".to_string(),

            description: request.description.clone(),

            parent_id: None,

            checksum: None,

            source_snapshot: None,

            is_default: false,

            created_at: Utc::now(),

            updated_at: Utc::now(),
        };

        if let Err(error) = self.repository.insert(&image).await {
            return Err(self.cleanup_volume(
                destination,
                error.context("failed to persist imported image"),
            ));
        }

        Ok(image)
    }

    pub async fn resize(&self, id: &str, new_size_gb: u64) -> Result<Image> {
        let id = id.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move { service.resize_blocking(&id, new_size_gb).await })
        })
        .await
    }

    async fn resize_blocking(&self, id: &str, new_size_gb: u64) -> Result<Image> {
        let _guard = self.lock_master_mutations().await;
        if new_size_gb == 0 {
            bail!("image size must be greater than zero");
        }

        let mut image = self.get(id).await?;
        let expected = image.updated_at;
        self.ensure_not_super_master(&image.id).await?;
        ensure_public_image(&image)?;

        if new_size_gb < image.size_gb {
            bail!(
                "cannot shrink image from {} GB to {} GB",
                image.size_gb,
                new_size_gb
            );
        }

        if new_size_gb == image.size_gb {
            return Ok(image);
        }

        self.backend.resize(&image.name, new_size_gb)?;

        image.size_gb = new_size_gb;

        image.updated_at = Utc::now();

        self.repository.update(&image, expected).await?;

        Ok(image)
    }

    pub async fn verify(&self, id: &str) -> Result<bool> {
        let id = id.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move { service.verify_blocking(&id).await })
        })
        .await
    }

    async fn verify_blocking(&self, id: &str) -> Result<bool> {
        let image = self.get(id).await?;

        if !self.backend.verify(&image.name)? {
            return Ok(false);
        }

        let expected_size = image
            .size_gb
            .checked_mul(1024 * 1024 * 1024)
            .context("image size exceeds supported capacity")?;
        let actual_size = self.backend.info(&image.name)?.virtual_size;
        Ok(actual_size > 0 && actual_size == expected_size)
    }

    pub async fn get_info(&self, id: &str) -> Result<ImageInfo> {
        let id = id.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move { service.get_info_blocking(&id).await })
        })
        .await
    }

    async fn get_info_blocking(&self, id: &str) -> Result<ImageInfo> {
        let image = self.get(id).await?;

        let info = self.backend.info(&image.name)?;

        Ok(info.into())
    }

    /// Inspect storage and boot metadata without mounting the image.
    pub async fn health(&self, id: &str) -> Result<ImageHealth> {
        let id = id.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move { service.health_blocking(&id).await })
        })
        .await
    }

    async fn health_blocking(&self, id: &str) -> Result<ImageHealth> {
        let image = self.get(id).await?;
        if image.kind == ImageKind::Snapshot {
            bail!("health inspection requires a master image or clone");
        }

        let mut checks = Vec::new();
        let mut boot = BootProbe::default();

        let storage = match self.backend.verify(&image.name) {
            Ok(true) => match self.backend.info(&image.name) {
                Ok(info) => {
                    checks.push(health_check(
                        "storage",
                        "Storage volume",
                        HealthCheckStatus::Pass,
                        format!("{} is present", image.name),
                    ));
                    Some(info)
                }
                Err(error) => {
                    checks.push(health_check(
                        "storage",
                        "Storage volume",
                        HealthCheckStatus::Fail,
                        format!("{error:#}"),
                    ));
                    None
                }
            },
            Ok(false) => {
                checks.push(health_check(
                    "storage",
                    "Storage volume",
                    HealthCheckStatus::Fail,
                    format!("{} is missing from storage", image.name),
                ));
                None
            }
            Err(error) => {
                checks.push(health_check(
                    "storage",
                    "Storage volume",
                    HealthCheckStatus::Fail,
                    format!("{error:#}"),
                ));
                None
            }
        };

        if let Some(info) = &storage {
            match image
                .size_gb
                .checked_mul(1024 * 1024 * 1024)
                .filter(|expected| info.virtual_size > 0 && info.virtual_size == *expected)
            {
                Some(_) => checks.push(health_check(
                    "size",
                    "Volume size",
                    HealthCheckStatus::Pass,
                    format!("{} GB allocated", image.size_gb),
                )),
                None => checks.push(health_check(
                    "size",
                    "Volume size",
                    HealthCheckStatus::Fail,
                    format!(
                        "metadata says {} GB, storage reports {} bytes",
                        image.size_gb, info.virtual_size
                    ),
                )),
            }

            match self.backend.probe_boot(&image.name) {
                Ok(probe) => boot = probe,
                Err(error) => checks.push(health_check(
                    "boot-probe",
                    "Boot metadata",
                    HealthCheckStatus::Warn,
                    format!("could not read partition metadata: {error:#}"),
                )),
            }
        }

        if storage.is_some() {
            checks.push(if boot.partition_table.is_some() {
                health_check(
                    "partition-table",
                    "Partition table",
                    HealthCheckStatus::Pass,
                    boot.partition_table
                        .clone()
                        .unwrap_or_else(|| "detected".to_string()),
                )
            } else {
                health_check(
                    "partition-table",
                    "Partition table",
                    HealthCheckStatus::Warn,
                    "no partition table detected",
                )
            });

            checks.push(if boot.partitions.is_empty() {
                health_check(
                    "partitions",
                    "Partitions",
                    HealthCheckStatus::Warn,
                    "no partitions detected",
                )
            } else {
                health_check(
                    "partitions",
                    "Partitions",
                    HealthCheckStatus::Pass,
                    format!("{} partition(s) detected", boot.partitions.len()),
                )
            });

            let has_efi = boot.partitions.iter().any(|partition| {
                partition
                    .part_type
                    .as_deref()
                    .is_some_and(|kind| kind.to_ascii_lowercase().contains("efi"))
            });
            let has_boot_flag = boot.partitions.iter().any(|partition| {
                partition.part_flags.as_deref().is_some_and(|flags| {
                    let flags = flags.to_ascii_lowercase();
                    flags.contains("0x80") || flags.contains("boot")
                })
            });

            match image.os_type {
                OsType::Windows => {
                    let has_ntfs = boot
                        .filesystem
                        .as_deref()
                        .is_some_and(|filesystem| filesystem.eq_ignore_ascii_case("ntfs"))
                        || boot.partitions.iter().any(|partition| {
                            partition.filesystem.as_deref().is_some_and(|filesystem| {
                                filesystem.eq_ignore_ascii_case("ntfs")
                                    || filesystem.eq_ignore_ascii_case("bitlocker")
                            })
                        });
                    checks.push(if has_ntfs {
                        health_check(
                            "windows-filesystem",
                            "Windows filesystem",
                            HealthCheckStatus::Pass,
                            "NTFS or BitLocker volume found",
                        )
                    } else {
                        health_check(
                            "windows-filesystem",
                            "Windows filesystem",
                            HealthCheckStatus::Fail,
                            "no NTFS or BitLocker volume found",
                        )
                    });
                    checks.push(if has_efi {
                        health_check(
                            "efi-partition",
                            "EFI System Partition",
                            HealthCheckStatus::Pass,
                            "EFI partition found",
                        )
                    } else {
                        health_check(
                            "efi-partition",
                            "EFI System Partition",
                            HealthCheckStatus::Warn,
                            "no EFI partition found; verify BIOS boot before assigning clients",
                        )
                    });
                }
                OsType::Linux => {
                    let has_linux_filesystem =
                        boot.filesystem.as_deref().is_some_and(is_linux_filesystem)
                            || boot.partitions.iter().any(|partition| {
                                partition
                                    .filesystem
                                    .as_deref()
                                    .is_some_and(is_linux_filesystem)
                            });
                    checks.push(if has_linux_filesystem {
                        health_check(
                            "linux-filesystem",
                            "Linux filesystem",
                            HealthCheckStatus::Pass,
                            "ext, XFS, Btrfs, or F2FS volume found",
                        )
                    } else {
                        health_check(
                            "linux-filesystem",
                            "Linux filesystem",
                            HealthCheckStatus::Warn,
                            "no common Linux filesystem found",
                        )
                    });
                    checks.push(if has_efi {
                        health_check(
                            "efi-partition",
                            "EFI System Partition",
                            HealthCheckStatus::Pass,
                            "EFI partition found",
                        )
                    } else if has_boot_flag {
                        health_check(
                            "efi-partition",
                            "Boot partition",
                            HealthCheckStatus::Pass,
                            "BIOS boot flag found",
                        )
                    } else {
                        health_check(
                            "efi-partition",
                            "Boot partition",
                            HealthCheckStatus::Warn,
                            "no EFI or BIOS boot marker found",
                        )
                    });
                }
            }
        }

        if image.os_type == OsType::Windows {
            match self.repository.list_driver_revisions(&image.id).await {
                Ok(revisions) => {
                    let ready = revisions
                        .iter()
                        .filter(|revision| revision.status == DriverRevisionStatus::Ready)
                        .count();
                    let pending = revisions
                        .iter()
                        .filter(|revision| {
                            matches!(
                                revision.status,
                                DriverRevisionStatus::Preparing
                                    | DriverRevisionStatus::AwaitingTest
                            )
                        })
                        .count();
                    let failed = revisions
                        .iter()
                        .filter(|revision| revision.status == DriverRevisionStatus::Failed)
                        .count();
                    let (status, detail) = if ready > 0 {
                        (
                            HealthCheckStatus::Pass,
                            format!("{ready} tested driver revision(s) available"),
                        )
                    } else if pending > 0 {
                        (
                            HealthCheckStatus::Warn,
                            format!("{pending} driver candidate(s) awaiting a boot test"),
                        )
                    } else if failed > 0 {
                        (
                            HealthCheckStatus::Warn,
                            "no tested driver revision; latest candidate failed, base image drivers will be used"
                                .to_string(),
                        )
                    } else {
                        (
                            HealthCheckStatus::Pass,
                            "no driver revision recorded; base image drivers will be used"
                                .to_string(),
                        )
                    };
                    checks.push(health_check(
                        "driver-readiness",
                        "Driver readiness",
                        status,
                        detail,
                    ));
                }
                Err(error) => checks.push(health_check(
                    "driver-readiness",
                    "Driver readiness",
                    HealthCheckStatus::Warn,
                    format!("driver revision lookup failed: {error:#}"),
                )),
            }
        }

        Ok(ImageHealth::from_checks(image.id, checks, boot))
    }

    pub async fn create_snapshot(&self, id: &str, snapshot_name: &str) -> Result<Image> {
        let id = id.to_owned();
        let snapshot_name = snapshot_name.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move {
                service
                    .create_snapshot_blocking(&id, &snapshot_name, false)
                    .await
            })
        })
        .await
    }

    pub async fn create_draft_snapshot(&self, id: &str, snapshot_name: &str) -> Result<Image> {
        let id = id.to_owned();
        let snapshot_name = snapshot_name.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move {
                let source = service.get(&id).await?;
                anyhow::ensure!(
                    source.status == "draft",
                    "snapshot source is not a session draft"
                );
                service
                    .create_snapshot_blocking(&id, &snapshot_name, true)
                    .await
            })
        })
        .await
    }

    pub async fn delete_session_snapshot(
        &self,
        source_id: &str,
        snapshot_name: &str,
    ) -> Result<()> {
        let snapshots = self.repository.list().await?;
        let Some(snapshot) = snapshots.into_iter().find(|image| {
            image.kind == ImageKind::Snapshot
                && image.parent_id.as_deref() == Some(source_id)
                && image.name == snapshot_name
        }) else {
            return Ok(());
        };
        self.delete_session_image(&snapshot.id, "verifying").await
    }

    pub async fn create_verification_candidate(
        &self,
        id: &str,
        snapshot: &str,
        name: &str,
    ) -> Result<Image> {
        let (id, snapshot, name) = (id.to_owned(), snapshot.to_owned(), name.to_owned());
        self.run_blocking(move |service| {
            Box::pin(async move {
                service
                    .create_image_from_snapshot(
                        &id,
                        &snapshot,
                        &name,
                        ImageKind::Clone,
                        "verifying",
                        true,
                    )
                    .await
            })
        })
        .await
    }

    async fn create_snapshot_blocking(
        &self,
        id: &str,
        snapshot_name: &str,
        allow_draft: bool,
    ) -> Result<Image> {
        let _guard = self.lock_master_mutations().await;
        validate_zfs_name(snapshot_name)?;

        let source = self.get(id).await?;
        self.ensure_not_super_master(&source.id).await?;
        if !allow_draft {
            ensure_public_image(&source)?;
        }

        /*
         * Masters and clones are ZFS volumes and may have snapshots.
         *
         * Snapshots themselves cannot have snapshots.
         */
        match source.kind {
            ImageKind::Master | ImageKind::Clone => {}
            ImageKind::Snapshot => {
                bail!("cannot create snapshot from a snapshot");
            }
        }

        /*
         * Prevent duplicate snapshot names for this image.
         */
        let existing_snapshots: Vec<Image> = if allow_draft {
            self.repository
                .list()
                .await?
                .into_iter()
                .filter(|image| {
                    image.kind == ImageKind::Snapshot
                        && image.parent_id.as_deref() == Some(source.id.as_str())
                })
                .collect()
        } else {
            self.snapshots(&source.id).await?
        };

        let snapshot_ref = format!("{}@{snapshot_name}", source.name);
        if let Some(snapshot) = existing_snapshots
            .into_iter()
            .find(|snapshot| snapshot.name == snapshot_name)
        {
            anyhow::ensure!(
                allow_draft
                    && source.status == "draft"
                    && snapshot.status == "verifying"
                    && self.backend.exists(&snapshot_ref)?,
                "snapshot '{}' already exists for '{}'",
                snapshot_name,
                source.name
            );
            return Ok(snapshot);
        }

        if allow_draft && source.status == "draft" && self.backend.exists(&snapshot_ref)? {
            // The save can restart between creating the private snapshot and recording it.
            return self.record_snapshot(&source, snapshot_name, true).await;
        }
        self.backend
            .create_new_snapshot(&source.name, snapshot_name)?;

        match self
            .record_snapshot(&source, snapshot_name, allow_draft)
            .await
        {
            Ok(image) => Ok(image),
            Err(error) => {
                if let Err(cleanup) = self.backend.destroy_snapshot(&source.name, snapshot_name) {
                    return Err(error).context(format!(
                        "failed to remove unrecorded snapshot {}@{}: {cleanup:#}",
                        source.name, snapshot_name
                    ));
                }
                Err(error).context("failed to persist snapshot metadata")
            }
        }
    }

    async fn record_snapshot(
        &self,
        source: &Image,
        snapshot_name: &str,
        allow_draft: bool,
    ) -> Result<Image> {
        let image = Image {
            id: Uuid::new_v4().to_string(),

            name: snapshot_name.to_string(),

            kind: ImageKind::Snapshot,

            os_type: source.os_type,

            size_gb: source.size_gb,

            /*
             * A snapshot doesn't have its own /dev/zvol device.
             * Keep the source path for compatibility with the existing API.
             */
            path: source.path.clone(),

            format: source.format,

            status: if allow_draft { "verifying" } else { "ready" }.to_owned(),

            description: Some(format!("Snapshot of {}", source.name)),

            /*
             * Snapshot belongs to the source image.
             */
            parent_id: Some(source.id.clone()),

            source_snapshot: None,

            checksum: None,

            is_default: false,

            created_at: Utc::now(),

            updated_at: Utc::now(),
        };

        self.repository.insert(&image).await?;
        Ok(image)
    }

    pub(crate) fn ensure_super_checkpoint(&self, dataset: &str, name: &str) -> Result<()> {
        self.backend.create_snapshot(dataset, name)
    }

    pub(crate) fn has_super_checkpoint(&self, dataset: &str, name: &str) -> Result<bool> {
        self.backend.exists(&format!("{dataset}@{name}"))
    }

    pub(crate) fn remove_super_checkpoint(&self, dataset: &str, name: &str) -> Result<()> {
        if self.has_super_checkpoint(dataset, name)? {
            self.backend.destroy_snapshot(dataset, name)?;
        }
        Ok(())
    }

    pub(crate) fn rollback_super_checkpoint(&self, dataset: &str, name: &str) -> Result<()> {
        self.backend.rollback_latest_snapshot(dataset, name)
    }

    pub(crate) fn verify_super_working_volume(&self, working: &str, origin: &str) -> Result<()> {
        anyhow::ensure!(
            self.backend.clone_origin(working)?.as_deref() == Some(origin),
            "Super working volume has an unexpected origin"
        );
        Ok(())
    }

    pub(crate) fn prepare_super_working_volume(
        &self,
        master: &str,
        base: &str,
        working: &str,
    ) -> Result<()> {
        if !self.has_super_checkpoint(master, base)? {
            self.backend.validate_unmounted(master)?;
            self.backend.create_snapshot(master, base)?;
        }
        let origin = format!("{master}@{base}");
        if !self.backend.exists(working)? {
            self.backend.clone_image(&origin, working)?;
        }
        self.verify_super_working_volume(working, &origin)?;
        self.backend.settle_device_changes(&[working])
    }

    pub(crate) fn remove_super_working_volume(
        &self,
        working: &str,
        origin: &str,
        release: Option<&str>,
    ) -> Result<()> {
        if self.backend.exists(working)? {
            self.verify_super_working_volume(working, origin)?;
            self.backend.validate_unmounted(working)?;
            if let Some(name) = release {
                self.remove_super_checkpoint(working, name)?;
            }
            self.backend.destroy(working)?;
        }
        Ok(())
    }

    /// Publish only the session's delta. Prior release snapshots and their
    /// dependent client clones keep their original names and identities.
    pub(crate) async fn publish_super_working_volume(
        &self,
        image: &Image,
        base: &str,
        working: &str,
        name: &str,
    ) -> Result<()> {
        let origin = format!("{}@{base}", image.name);
        let release = format!("{}@{name}", image.name);
        let staged = format!("{working}@{name}");
        self.backend
            .finish_interrupted_release(&origin, &staged, &release, None)?;
        if !self.backend.exists(&release)? {
            self.backend.validate_unmounted(&image.name)?;
            self.verify_super_working_volume(working, &origin)?;
            self.backend.validate_unmounted(working)?;
            if !self.has_super_checkpoint(working, name)? {
                self.backend.create_snapshot(working, name)?;
            }
            self.backend
                .adopt_clone_release(&origin, &staged, &release, None)?;
            self.backend.settle_device_changes(&[&image.name])?;
            anyhow::ensure!(
                self.backend.exists(&release)?,
                "published release snapshot is missing"
            );
        }
        if !self
            .snapshots(&image.id)
            .await?
            .iter()
            .any(|snapshot| snapshot.name == name)
        {
            self.record_snapshot(image, name, false).await?;
        }
        self.remove_super_working_volume(working, &origin, Some(name))?;
        self.remove_super_checkpoint(&image.name, base)
    }

    /// Delete a client's disposable disk. The caller proves it is unused.
    pub(crate) fn destroy_client_disk(&self, dataset: &str) -> Result<()> {
        self.backend.destroy(dataset)
    }

    /// Refuse to start a build whose result could not be added to image `id` as
    /// snapshot `release`. ZFS only accepts changes made on top of an image's
    /// newest snapshot.
    pub async fn ensure_publishable(&self, id: &str, origin: &str, release: &str) -> Result<()> {
        let image = self.get(id).await?;
        self.ensure_not_super_master(&image.id).await?;
        anyhow::ensure!(
            crate::validation::validate_snapshot_name(release).is_ok()
                && !release.starts_with("pre-super-")
                && !release.starts_with("super-"),
            "'{release}' is not a valid snapshot name"
        );
        anyhow::ensure!(
            !self
                .snapshots(&image.id)
                .await?
                .iter()
                .any(|snapshot| snapshot.name == release)
                && !self.backend.exists(&format!("{}@{release}", image.name))?,
            "{} already has a snapshot named '{release}'",
            image.name
        );
        anyhow::ensure!(
            self.backend
                .is_latest_snapshot(&format!("{}@{origin}", image.name))?,
            "only the newest snapshot of {} can be built upon. To build from '{origin}', \
             first apply it as a new image",
            image.name
        );
        Ok(())
    }

    /// Add the changes made to `clone`, a clone of `image@origin`, to the image
    /// as snapshot `release`. Earlier snapshots and the clients on them are
    /// untouched. Safe to retry; the clone is left to the caller.
    pub async fn publish_into_source(
        &self,
        id: &str,
        origin: &str,
        clone: &str,
        release: &str,
    ) -> Result<Publication> {
        self.publish_replacing(id, origin, clone, release, None)
            .await
    }

    /// As [`Self::publish_into_source`], but the replaced volume is destroyed
    /// only if its identity is `retired_guid`.
    pub(crate) async fn publish_replacing(
        &self,
        id: &str,
        origin: &str,
        clone: &str,
        release: &str,
        retired_guid: Option<&str>,
    ) -> Result<Publication> {
        let (id, origin, clone, release, retired_guid) = (
            id.to_owned(),
            origin.to_owned(),
            clone.to_owned(),
            release.to_owned(),
            retired_guid.map(str::to_owned),
        );
        // Sending the changes can take minutes, and must finish once started.
        self.run_blocking(move |service| {
            Box::pin(async move {
                service
                    .publish_into_source_blocking(
                        &id,
                        &origin,
                        &clone,
                        &release,
                        retired_guid.as_deref(),
                    )
                    .await
            })
        })
        .await
    }

    /// Remove the snapshot [`Self::publish_into_source`] left on a working copy,
    /// so the copy itself can be deleted.
    pub async fn remove_staged_snapshot(&self, clone: &str, release: &str) -> Result<()> {
        let (clone, release) = (clone.to_owned(), release.to_owned());
        self.run_blocking(move |service| {
            Box::pin(async move { service.remove_super_checkpoint(&clone, &release) })
        })
        .await
    }

    async fn publish_into_source_blocking(
        &self,
        id: &str,
        origin: &str,
        clone: &str,
        release: &str,
        retired_guid: Option<&str>,
    ) -> Result<Publication> {
        let _guard = self.lock_master_mutations().await;
        let image = self.get(id).await?;
        if let Some(guid) = retired_guid {
            let retired = self.backend.retired_volume(&image.name, release)?;
            self.retired_volume_remains_blocking(&retired, guid)?;
        }
        let base = format!("{}@{origin}", image.name);
        let target = format!("{}@{release}", image.name);
        let staged = format!("{clone}@{release}");
        self.backend
            .finish_interrupted_release(&base, &staged, &target, retired_guid)?;
        if self.backend.exists(&target)? {
            // Ours from an earlier attempt, or a name taken in the meantime.
            // Publishing consumes the working copy, so without one it is ours.
            if self.backend.exists(clone)?
                && !(self.backend.exists(&staged)?
                    && self.backend.is_same_snapshot(&staged, &target)?)
            {
                self.remove_super_checkpoint(clone, release)?;
                return Ok(Publication::Refused(format!("{target} already exists")));
            }
        } else {
            let held = self
                .repository
                .has_super_master_reservation(&image.id)
                .await?;
            if held || !self.backend.is_latest_snapshot(&base)? {
                self.remove_super_checkpoint(clone, release)?;
                return Ok(Publication::Refused(format!(
                    "{} is in Super mode or has a snapshot newer than '{origin}'",
                    image.name
                )));
            }
            anyhow::ensure!(
                self.backend.clone_origin(clone)?.as_deref() == Some(base.as_str()),
                "{clone} is not a clone of {base}"
            );
            self.backend.validate_unmounted(&image.name)?;
            self.backend.validate_unmounted(clone)?;
            if !self.backend.exists(&staged)? {
                self.backend.create_snapshot(clone, release)?;
            }
            // A refused receive leaves the image as it was.
            if let Err(error) =
                self.backend
                    .adopt_clone_release(&base, &staged, &target, retired_guid)
            {
                self.remove_super_checkpoint(clone, release)?;
                return Ok(Publication::Refused(format!("{error:#}")));
            }
            self.backend.settle_device_changes(&[&image.name])?;
            anyhow::ensure!(
                self.backend.exists(&target)?,
                "published snapshot is missing"
            );
        }
        let recorded = self.repository.list().await?.iter().any(|snapshot| {
            snapshot.kind == ImageKind::Snapshot
                && snapshot.parent_id.as_deref() == Some(image.id.as_str())
                && snapshot.name == release
        });
        if !recorded {
            // A private draft keeps its snapshot private until it is published.
            self.record_snapshot(&image, release, image.status == "draft")
                .await?;
        }
        Ok(Publication::Added)
    }

    /// Check offline that a verified first boot left a disk that can be published.
    pub(crate) async fn verify_first_boot(&self, volume: &str) -> Result<()> {
        let volume = volume.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move { service.backend.verify_first_boot(&volume) })
        })
        .await
    }

    /// The name and storage identity `image` will have once `release` replaced it.
    pub(crate) async fn plan_retirement(
        &self,
        image: &str,
        release: &str,
    ) -> Result<(String, String)> {
        let (image, release) = (image.to_owned(), release.to_owned());
        self.run_blocking(move |service| {
            Box::pin(async move {
                let retired = service.backend.retired_volume(&image, &release)?;
                anyhow::ensure!(
                    !service.backend.exists(&retired)?,
                    "'{retired}' already exists and does not belong to this installation"
                );
                Ok((retired, service.backend.volume_guid(&image)?))
            })
        })
        .await
    }

    /// Whether the replaced volume is still there. Fails if another volume has
    /// taken its name.
    pub(crate) async fn retired_volume_remains(&self, retired: &str, guid: &str) -> Result<bool> {
        let (retired, guid) = (retired.to_owned(), guid.to_owned());
        self.run_blocking(move |service| {
            Box::pin(async move { service.retired_volume_remains_blocking(&retired, &guid) })
        })
        .await
    }

    fn retired_volume_remains_blocking(&self, retired: &str, guid: &str) -> Result<bool> {
        if !self.backend.exists(retired)? {
            return Ok(false);
        }
        anyhow::ensure!(
            self.backend.volume_guid(retired)? == guid,
            "'{retired}' is not the volume this installation replaced"
        );
        Ok(true)
    }

    /// Whether `clone` is still an unused working copy of `origin`, so that a
    /// refused publication changed nothing.
    pub(crate) async fn is_clone_of(&self, clone: &str, origin: &str) -> Result<bool> {
        let (clone, origin) = (clone.to_owned(), origin.to_owned());
        self.run_blocking(move |service| {
            Box::pin(async move {
                Ok(service.backend.clone_origin(&clone)?.as_deref() == Some(origin.as_str()))
            })
        })
        .await
    }

    /// Destroy the volume `image` replaced and the snapshot both came from, and
    /// confirm that neither is left. Safe to retry.
    pub(crate) async fn discard_replaced_draft(
        &self,
        image: &Image,
        origin: &str,
        retired: &str,
        guid: &str,
    ) -> Result<()> {
        let (name, volume, guid) = (image.name.clone(), retired.to_owned(), guid.to_owned());
        self.run_blocking(move |service| {
            Box::pin(async move {
                let _guard = service.lock_master_mutations().await;
                if service.retired_volume_remains_blocking(&volume, &guid)? {
                    service
                        .backend
                        .discard_retired_volume(&name, &volume, &guid)?;
                }
                Ok(())
            })
        })
        .await?;
        self.delete_session_snapshot(&image.id, origin).await?;
        let gone = [retired.to_owned(), format!("{}@{origin}", image.name)];
        self.run_blocking(move |service| {
            Box::pin(async move {
                for name in &gone {
                    anyhow::ensure!(!service.backend.exists(name)?, "'{name}' is still there");
                }
                Ok(())
            })
        })
        .await
    }

    /// See [`ImageRepository::publish_first_boot`].
    pub(crate) async fn publish_first_boot(
        &self,
        session_id: &str,
        draft_id: &str,
        snapshot: &str,
    ) -> Result<()> {
        self.repository
            .publish_first_boot(session_id, draft_id, snapshot)
            .await
    }

    /// Publish an in-place Super save as a new release snapshot.
    ///
    /// The release is snapshotted from the live dataset *before* the pre-super
    /// checkpoint is removed, so a failed snapshot leaves the rollback point
    /// intact. Safe to retry: an already-created release is reused and only the
    /// checkpoint cleanup is retried.
    pub(crate) async fn publish_super_release(
        &self,
        image: &Image,
        dataset: &str,
        checkpoint: &str,
        name: &str,
    ) -> Result<()> {
        anyhow::ensure!(
            dataset == image.name,
            "Super release dataset does not match the image"
        );
        let release = format!("{dataset}@{name}");
        let checkpoint_ref = format!("{dataset}@{checkpoint}");
        if !self.backend.exists(&release)? {
            anyhow::ensure!(
                self.backend.exists(&checkpoint_ref)?,
                "Super checkpoint is missing; cannot publish the release snapshot"
            );
            self.backend.create_snapshot(dataset, name)?;
        }
        anyhow::ensure!(
            self.backend.exists(&release)?,
            "Super release snapshot was not created"
        );
        if !self
            .snapshots(&image.id)
            .await?
            .iter()
            .any(|snapshot| snapshot.name == name)
        {
            self.record_snapshot(image, name, false).await?;
        }
        if self.backend.exists(&checkpoint_ref)? {
            self.backend.destroy_snapshot(dataset, checkpoint)?;
        }
        Ok(())
    }

    /// Older Super saves left an internal snapshot on the image they published.
    fn remove_promoted_super_snapshot(&self, dataset: &str, suffix: &str) -> Result<()> {
        let snapshot = format!("super-save-{suffix}");
        if self.backend.exists(&format!("{dataset}@{snapshot}"))? {
            self.backend
                .destroy_snapshot(dataset, &snapshot)
                .context("failed to remove the internal Super save snapshot")?;
        }
        Ok(())
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move { service.delete_blocking(&id).await })
        })
        .await
    }

    async fn delete_blocking(&self, id: &str) -> Result<()> {
        let _guard = self.lock_master_mutations().await;
        let image = self.get(id).await?;
        ensure_public_image(&image)?;
        self.ensure_not_super_master(image.parent_id.as_deref().unwrap_or(&image.id))
            .await?;

        if image.is_default && self.backend.exists(&image.name)? {
            bail!("cannot delete the default image");
        }

        let storage_name = match image.kind {
            ImageKind::Snapshot => {
                let parent_id = image.parent_id.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("snapshot '{}' has no parent image", image.name)
                })?;
                let parent = self.get(parent_id).await?;
                format!("{}@{}", parent.name, image.name)
            }
            ImageKind::Master | ImageKind::Clone => image.name.clone(),
        };
        let storage_missing = !self.backend.exists(&storage_name)?;

        // A live dependent still protects its parent. When the parent's storage
        // is already gone, only metadata can remain; prune dependants whose own
        // storage is gone too so a failed servicing attempt cannot block cleanup.
        let mut stale_children = Vec::new();
        if image.kind != ImageKind::Snapshot {
            for child in self
                .repository
                .list()
                .await?
                .into_iter()
                .filter(|candidate| candidate.parent_id.as_deref() == Some(&image.id))
            {
                if !storage_missing {
                    bail!(
                        "cannot delete image '{}' while dependent snapshots or clones exist",
                        image.name
                    );
                }
                let child_storage = match child.kind {
                    ImageKind::Snapshot => format!("{}@{}", image.name, child.name),
                    ImageKind::Master | ImageKind::Clone => child.name.clone(),
                };
                if self.backend.exists(&child_storage)? {
                    bail!(
                        "cannot delete image '{}' while dependent snapshots or clones exist",
                        image.name
                    );
                }
                stale_children.push(child.id);
            }
        }

        // An image whose storage already vanished can never be used again, so
        // its revision references must not keep the record alive, and there is
        // nothing left to destroy (ZFS fails on a snapshot that is already gone).
        let (mut transaction, _) = self
            .repository
            .begin_delete(&image.id, storage_missing, &stale_children)
            .await?;
        if !storage_missing {
            match image.kind {
                ImageKind::Snapshot => {
                    let (parent, snapshot) = storage_name
                        .rsplit_once('@')
                        .context("snapshot storage name has no parent")?;
                    self.backend.destroy_snapshot(parent, snapshot)
                }
                ImageKind::Master | ImageKind::Clone => {
                    self.cleanup_legacy_super_snapshot(&storage_name, &mut transaction)
                        .await?;
                    self.backend.destroy(&storage_name)
                }
            }
            .with_context(|| format!("failed to delete image '{}'", storage_name))?;
        }
        transaction
            .commit()
            .await
            .context("failed to remove image metadata after storage deletion")?;

        Ok(())
    }

    async fn cleanup_legacy_super_snapshot(
        &self,
        dataset: &str,
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    ) -> Result<()> {
        let Some((parent, name)) = dataset.rsplit_once('/') else {
            return Ok(());
        };
        let Some(suffix) = name.strip_prefix("super-revision-") else {
            return Ok(());
        };
        if !self
            .backend
            .exists(&format!("{dataset}@super-save-{suffix}"))?
        {
            return Ok(());
        }
        let working: Option<String> = sqlx::query_scalar(
            "SELECT working_clone FROM super_sessions WHERE state = 'completed' AND replace(id, '-', '') = ?",
        )
        .bind(suffix)
        .fetch_optional(&mut **transaction)
        .await?;
        let Some(working) = working.filter(|working| {
            working
                .rsplit_once('/')
                .is_some_and(|(working_parent, _)| working_parent == parent)
        }) else {
            return Ok(());
        };
        let assigned: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM clients WHERE master = ? OR writeback = ?)",
        )
        .bind(dataset)
        .bind(dataset)
        .fetch_one(&mut **transaction)
        .await?;
        anyhow::ensure!(
            !assigned,
            "cannot delete image '{dataset}' while clients are assigned to it"
        );
        anyhow::ensure!(
            !self.backend.exists(&working)?,
            "cannot delete image '{dataset}' while dependent snapshots or clones exist"
        );
        self.remove_promoted_super_snapshot(dataset, suffix)
    }

    pub async fn set_default(&self, id_or_name: &str) -> Result<Image> {
        let _guard = self.lock_master_mutations().await;
        let image = self.get(id_or_name).await?;
        ensure_public_image(&image)?;

        if image.kind == ImageKind::Snapshot {
            bail!("a snapshot cannot be the default image");
        }

        self.repository.set_default(&image.id).await?;

        self.get(&image.id).await
    }

    pub async fn snapshots(&self, id: &str) -> Result<Vec<Image>> {
        let parent = self.get(id).await?;
        ensure_public_image(&parent)?;
        let images = self.repository.list().await?;

        Ok(images
            .into_iter()
            .filter(|image| {
                image.kind == ImageKind::Snapshot && image.parent_id.as_deref() == Some(id)
            })
            .collect())
    }

    /// Scan the ZFS pool for image ZVOLs (and their snapshots) that live
    /// under the configured `image-disk` parent but are not yet registered in
    /// the database, and register them so they show up in the UI.
    ///
    /// Existing database rows are left untouched; this never deletes or
    /// overwrites anything. A row that cannot be inserted (for example a
    /// duplicate snapshot name) is skipped with a warning rather than aborting
    /// the whole scan.
    pub async fn import_existing_images(&self) -> Result<ImportScanResult> {
        self.run_blocking(|service| {
            Box::pin(async move { service.import_existing_images_blocking().await })
        })
        .await
    }

    async fn import_existing_images_blocking(&self) -> Result<ImportScanResult> {
        let _guard = self.lock_master_mutations().await;
        use crate::infrastructure::zfs::{ZfsCommand, ZfsDatasetOperations, ZfsSnapshotOperations};

        let parent = self.backend.image_parent()?;

        let zpool = parent
            .split_once('/')
            .map(|(pool, _)| pool.to_string())
            .unwrap_or_else(|| parent.clone());

        let datasets = ZfsDatasetOperations::new(ZfsCommand::new());
        let snapshots = ZfsSnapshotOperations::new(ZfsCommand::new());

        let volumes = datasets.list_datasets(&zpool)?;
        let listed = snapshots.list(&zpool)?;

        let tracked = self.repository.list().await?;

        let mut imported_masters = 0;
        let mut imported_snapshots = 0;

        let pending = self.repository.image_storage_recovery().await?;
        let retired = self.repository.retired_volumes().await?;
        for volume in &volumes {
            // A replaced draft still holds an answer file with a password.
            if retired.contains(&volume.name) {
                continue;
            }
            // Writable Super volumes belong to their session journal.
            if volume
                .name
                .rsplit('/')
                .next()
                .is_some_and(|name| name.starts_with("super-work-"))
            {
                continue;
            }
            if pending.iter().any(|row| {
                row.dataset == volume.name
                    || row.old_dataset.as_deref() == Some(volume.name.as_str())
            }) {
                continue;
            }
            let is_volume = volume.dataset_type == "volume";

            // Only consider ZVOLs under the image parent (e.g. "pool/image-disk/..").
            // Client disks and other datasets live elsewhere and are not images.
            if !is_volume || !volume.name.starts_with(&format!("{}/", parent)) {
                continue;
            }

            if let Some(image) = tracked.iter().find(|image| image.name == volume.name) {
                if self
                    .repository
                    .has_super_master_reservation(&image.id)
                    .await?
                {
                    continue;
                }
            }

            let parent_children = listed
                .iter()
                .filter(|snap| snap.dataset == volume.name)
                .collect::<Vec<_>>();

            let size_gb = volume.used.as_deref().and_then(parse_size_gb).unwrap_or(0);

            let os_type = datasets
                .get_property("org.diskless:os", &volume.name)?
                .and_then(|value| value.parse::<OsType>().ok())
                .unwrap_or(OsType::Linux);

            if let Some(master) = tracked
                .iter()
                .find(|img| img.kind == ImageKind::Master && img.name == volume.name)
            {
                // Master already tracked: still register any snapshots that are
                // missing, then move on.
                for snap in &parent_children {
                    let already = tracked.iter().any(|img| {
                        img.kind == ImageKind::Snapshot
                            && img.parent_id.as_deref() == Some(master.id.as_str())
                            && img.name == snap.snapshot
                    });
                    if already {
                        continue;
                    }
                    match self
                        .repository
                        .insert(&snapshot_record(master, snap, &volume.name))
                        .await
                    {
                        Ok(_) => imported_snapshots += 1,
                        Err(error) => {
                            log::warn!(
                                "import_existing: skipping snapshot '{}' of '{}': {}",
                                snap.snapshot,
                                volume.name,
                                error
                            );
                        }
                    }
                }
                continue;
            }

            let image = Image {
                id: Uuid::new_v4().to_string(),
                name: volume.name.clone(),
                kind: ImageKind::Master,
                os_type,
                size_gb,
                path: PathBuf::from(format!("/dev/zvol/{}", volume.name)),
                format: ImageFormat::Raw,
                status: "ready".to_string(),
                description: None,
                parent_id: None,
                source_snapshot: None,
                checksum: None,
                is_default: false,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };

            if let Err(error) = self.repository.insert(&image).await {
                log::warn!("import_existing: skipping '{}': {}", volume.name, error);
                continue;
            }
            imported_masters += 1;

            for snap in &parent_children {
                match self
                    .repository
                    .insert(&snapshot_record(&image, snap, &volume.name))
                    .await
                {
                    Ok(_) => imported_snapshots += 1,
                    Err(error) => {
                        log::warn!(
                            "import_existing: skipping snapshot '{}' of '{}': {}",
                            snap.snapshot,
                            volume.name,
                            error
                        );
                    }
                }
            }
        }

        Ok(ImportScanResult {
            imported_masters,
            imported_snapshots,
        })
    }
}

/// Build the database record for a snapshot child of `master`.
///
/// Matches the semantics used by `create_snapshot`: the stored `name` is the
/// raw snapshot name (the part after `@`), while the actual ZFS object is
/// `master.name@image.name`.
fn snapshot_record(
    master: &Image,
    snap: &crate::infrastructure::zfs::provider::ZfsSnapshotInfo,
    volume_name: &str,
) -> Image {
    Image {
        id: Uuid::new_v4().to_string(),
        name: snap.snapshot.clone(),
        kind: ImageKind::Snapshot,
        os_type: master.os_type,
        size_gb: master.size_gb,
        path: PathBuf::from(format!("/dev/zvol/{}", volume_name)),
        format: master.format,
        status: "ready".to_string(),
        description: Some(format!("Snapshot of {}", master.name)),
        parent_id: Some(master.id.clone()),
        source_snapshot: None,
        checksum: None,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

/// Result of a ZFS scan-and-import operation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ImportScanResult {
    pub imported_masters: usize,
    pub imported_snapshots: usize,
}

fn parse_size_gb(value: &str) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() || value == "-" {
        return Some(0);
    }
    let number: f64 = value
        .trim_end_matches(['K', 'M', 'G', 'T', 'P'])
        .trim()
        .parse()
        .ok()?;
    let multiplier: u64 = if value.ends_with('K') {
        1024
    } else if value.ends_with('M') {
        1024 * 1024
    } else if value.ends_with('G') {
        1024 * 1024 * 1024
    } else if value.ends_with('T') {
        1024 * 1024 * 1024 * 1024
    } else if value.ends_with('P') {
        1024 * 1024 * 1024 * 1024 * 1024
    } else {
        1
    };
    Some(
        (number as u64)
            .saturating_mul(multiplier)
            .div_ceil(1024 * 1024 * 1024),
    )
}

fn ensure_public_image(image: &Image) -> Result<()> {
    anyhow::ensure!(
        !matches!(image.status.as_str(), "draft" | "verifying"),
        "image is owned by an active installation session"
    );
    Ok(())
}

fn validate_create_request(request: &CreateImageRequest) -> Result<()> {
    if request.name.trim().is_empty() {
        bail!("image name cannot be empty");
    }

    if request.size_gb == 0 {
        bail!("image size must be greater than zero");
    }

    validate_zfs_name(&request.name)?;

    Ok(())
}

fn parent_dataset(zfs_name: &str) -> Result<String> {
    zfs_name
        .rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .ok_or_else(|| anyhow::anyhow!("invalid ZFS image name '{}'", zfs_name))
}

#[cfg(test)]
pub(crate) mod publication_tests;
#[cfg(test)]
mod storage_presence_tests;
