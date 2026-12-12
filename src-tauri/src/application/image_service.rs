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

#[derive(Debug, thiserror::Error)]
#[error("Master image is reserved for Super Client. Select a snapshot to boot this image.")]
pub(crate) struct SuperMasterAssignmentReserved;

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
        images.retain(|image| !matches!(image.status.as_str(), "draft" | "verifying"));
        images.retain(|image| {
            image
                .parent_id
                .as_ref()
                .map_or(true, |parent| !hidden.contains(parent))
        });
        if images.is_empty() {
            return Ok(images);
        }
        let names: Vec<String> = images
            .iter()
            .map(|image| {
                if image.kind == ImageKind::Snapshot {
                    let parent = images
                        .iter()
                        .find(|parent| Some(&parent.id) == image.parent_id.as_ref())
                        .ok_or_else(|| {
                            anyhow::anyhow!("snapshot '{}' has no parent image", image.name)
                        })?;
                    Ok(format!("{}@{}", parent.name, image.name))
                } else {
                    Ok(image.name.clone())
                }
            })
            .collect::<Result<_>>()?;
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
                let expected = image.updated_at;
                anyhow::ensure!(
                    image.status == "draft",
                    "only a draft image can be published"
                );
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
        session_id: &str,
        image_id: &str,
        target_iqn: &str,
        attempt: i64,
    ) -> Result<()> {
        self.repository
            .publish_verified_draft(session_id, image_id, target_iqn, attempt)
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
            Box::pin(async move { service.delete_private_blocking(&id, &status).await })
        })
        .await
    }

    async fn delete_private_blocking(&self, id: &str, status: &str) -> Result<()> {
        let image = self.get(id).await?;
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
        let (transaction, _) = self
            .repository
            .begin_delete(&image.id, missing, &[])
            .await?;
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
        let source_id = source_id.to_owned();
        let snapshot_name = snapshot_name.to_owned();
        let new_name = new_name.to_owned();
        self.run_blocking(move |service| {
            Box::pin(async move {
                service
                    .clone_image_blocking(&source_id, &snapshot_name, &new_name)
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
    ) -> Result<Image> {
        self.create_image_from_snapshot(
            source_id,
            snapshot_name,
            new_name,
            ImageKind::Clone,
            "ready",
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

        if self.backend.exists(&destination)? {
            bail!("image '{}' already exists", destination);
        }

        /*
         * ZFS clone MUST use a snapshot as its source.
         */
        self.backend
            .clone_image(&snapshot_source, &destination)
            .context("failed to clone ZFS snapshot")?;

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
            return Err(self.cleanup_volume(
                &destination,
                error.context("failed to persist image from snapshot"),
            ));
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

    /// Remove the source dependency from a serviced clone before deleting its temporary origin.
    /// Repeated calls are safe after a successful promotion.
    pub async fn promote_clone(&self, name: &str) -> Result<()> {
        let backend = self.backend.clone();
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || {
            if backend.clone_origin(&name)?.is_some() {
                backend.promote_clone(&name)?;
            }
            Ok(())
        })
        .await
        .context("image worker failed")?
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

        let newer_snapshots: Vec<&Image> = snapshots
            .iter()
            .filter(|snapshot| snapshot.created_at > target.created_at)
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

        let transaction = self.repository.begin_delete_snapshots(&newer_ids).await?;
        self.backend.rollback_snapshot(&master.name, &target.name)?;
        transaction.commit().await?;

        Ok(newer_ids.len())
    }

    pub async fn import(&self, request: ImportImageRequest) -> Result<Image> {
        self.run_blocking(move |service| {
            Box::pin(async move { service.import_blocking(request).await })
        })
        .await
    }

    async fn import_blocking(&self, request: ImportImageRequest) -> Result<Image> {
        let _guard = self.lock_master_mutations().await;
        use crate::infrastructure::image::{ImageConversionBackend, QemuImgBackend};

        validate_zfs_name(&request.name)?;

        let source = std::path::Path::new(&request.source_path);

        if !source.exists() {
            bail!("source image '{}' does not exist", request.source_path);
        }

        request.os_type.parse::<OsType>()?;

        let converter = QemuImgBackend::new();

        let source_info = converter.info(source)?;

        let parent = self.backend.image_parent()?;

        let destination = format!("{}/{}", parent, request.name);

        if self.backend.exists(&destination)? {
            bail!("image '{}' already exists", destination);
        }

        let size_bytes = source_info.virtual_size;

        if size_bytes == 0 {
            bail!("source image has zero virtual size");
        }

        let image_id = Uuid::new_v4().to_string();
        self.repository
            .reserve_image_volume(&destination, &image_id)
            .await?;
        let result = self
            .import_volume(
                &request,
                source,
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

        if existing_snapshots
            .iter()
            .any(|snapshot| snapshot.name == snapshot_name)
        {
            bail!(
                "snapshot '{}' already exists for '{}'",
                snapshot_name,
                source.name
            );
        }

        self.backend.create_snapshot(&source.name, snapshot_name)?;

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
        self.backend.settle_device_changes()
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
        if !self.backend.exists(&release)? {
            self.backend.validate_unmounted(&image.name)?;
            self.verify_super_working_volume(working, &origin)?;
            self.backend.validate_unmounted(working)?;
            if !self.has_super_checkpoint(working, name)? {
                self.backend.create_snapshot(working, name)?;
            }
            self.backend
                .receive_clone_release(&origin, &format!("{working}@{name}"), &release)?;
            self.backend.settle_device_changes()?;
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

    /// ZFS promotion moves the internal save snapshot to the published dataset.
    pub(crate) fn remove_promoted_super_snapshot(&self, dataset: &str, suffix: &str) -> Result<()> {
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
        for volume in &volumes {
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
mod storage_presence_tests {
    use super::*;
    use crate::infrastructure::image::ImageBackendInfo;
    use std::collections::HashSet;
    use std::path::Path;

    struct FakeStorage {
        present: HashSet<String>,
        virtual_size: u64,
        fail: bool,
        fail_rollback: bool,
        snapshots: Vec<String>,
        boot_probe: BootProbe,
        promoted: Arc<std::sync::atomic::AtomicBool>,
        imports: Arc<std::sync::Mutex<Vec<String>>>,
        log: Arc<std::sync::Mutex<Vec<String>>>,
        allow_destroy: bool,
    }
    impl ImageBackend for FakeStorage {
        fn validate_unmounted(&self, _: &str) -> Result<()> {
            Ok(())
        }

        fn clone_origin(&self, _: &str) -> Result<Option<String>> {
            Ok((!self.promoted.load(std::sync::atomic::Ordering::SeqCst))
                .then(|| "pool/origin@snapshot".to_owned()))
        }
        fn promote_clone(&self, _: &str) -> Result<()> {
            self.promoted
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        fn owns_pending_import(&self, _: &str, image_id: &str) -> Result<bool> {
            Ok(image_id == "owned-test-import")
        }

        fn exists(&self, name: &str) -> Result<bool> {
            if self.fail {
                bail!("storage query failed");
            }
            Ok(self.present.contains(name))
        }
        fn destroy(&self, name: &str) -> Result<()> {
            if !self.allow_destroy {
                bail!("unexpected destroy");
            }
            self.log.lock().unwrap().push(format!("destroy:{name}"));
            Ok(())
        }
        fn destroy_snapshot(&self, _: &str, _: &str) -> Result<()> {
            bail!("unexpected snapshot destroy")
        }
        fn create_volume(&self, name: &str, _: u64) -> Result<()> {
            self.log.lock().unwrap().push(format!("create:{name}"));
            Ok(())
        }
        fn rename(&self, from: &str, to: &str) -> Result<()> {
            self.log.lock().unwrap().push(format!("rename:{from}:{to}"));
            Ok(())
        }
        fn clone_image(&self, source: &str, destination: &str) -> Result<()> {
            self.log
                .lock()
                .unwrap()
                .push(format!("clone:{source}:{destination}"));
            Ok(())
        }
        fn create_snapshot(&self, source: &str, snapshot: &str) -> Result<()> {
            self.log
                .lock()
                .unwrap()
                .push(format!("snapshot:{source}@{snapshot}"));
            Ok(())
        }
        fn rollback_snapshot(&self, _: &str, _: &str) -> Result<()> {
            if self.fail_rollback {
                bail!("rollback failed");
            }
            Ok(())
        }
        fn resize(&self, _: &str, _: u64) -> Result<()> {
            unreachable!()
        }
        fn import_raw(&self, source: &Path, destination: &str, size_bytes: u64) -> Result<()> {
            self.imports.lock().unwrap().push(format!(
                "raw:{}:{destination}:{size_bytes}",
                source.display()
            ));
            Ok(())
        }
        fn import_converted(
            &self,
            source: &Path,
            destination: &str,
            size_bytes: u64,
        ) -> Result<()> {
            self.imports.lock().unwrap().push(format!(
                "converted:{}:{destination}:{size_bytes}",
                source.display()
            ));
            Ok(())
        }
        fn verify(&self, name: &str) -> Result<bool> {
            Ok(self.present.contains(name))
        }
        fn info(&self, _: &str) -> Result<ImageBackendInfo> {
            Ok(ImageBackendInfo {
                virtual_size: self.virtual_size,
                actual_size: 0,
                format: ImageFormat::Raw,
                backing_file: None,
                snapshots: self.snapshots.clone(),
            })
        }
        fn probe_boot(&self, _: &str) -> Result<BootProbe> {
            Ok(self.boot_probe.clone())
        }
        fn set_os_type(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn image_parent(&self) -> Result<String> {
            Ok("pool/images".into())
        }
    }
    async fn service(present: &[&str], fail: bool) -> ImageService {
        service_with_virtual_size(present, fail, 50 * 1024 * 1024 * 1024).await
    }

    async fn service_with_virtual_size(
        present: &[&str],
        fail: bool,
        virtual_size: u64,
    ) -> ImageService {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        ImageService::with_backend(
            ImageRepository::new(pool),
            Arc::new(FakeStorage {
                present: present.iter().map(|name| name.to_string()).collect(),
                virtual_size,
                fail,
                fail_rollback: false,
                boot_probe: BootProbe::default(),
                snapshots: Vec::new(),
                promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                imports: Arc::new(std::sync::Mutex::new(Vec::new())),
                allow_destroy: false,
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
            }),
        )
    }
    async fn service_with_log(
        present: &[&str],
        log: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> ImageService {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        ImageService::with_backend(
            ImageRepository::new(pool),
            Arc::new(FakeStorage {
                present: present.iter().map(|name| name.to_string()).collect(),
                virtual_size: 50 * 1024 * 1024 * 1024,
                fail: false,
                fail_rollback: false,
                boot_probe: BootProbe::default(),
                snapshots: Vec::new(),
                promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                imports: Arc::new(std::sync::Mutex::new(Vec::new())),
                log,
                allow_destroy: true,
            }),
        )
    }

    fn image(id: &str, name: &str, parent: Option<&str>) -> Image {
        Image {
            id: id.into(),
            name: name.into(),
            kind: if parent.is_some() {
                ImageKind::Snapshot
            } else {
                ImageKind::Master
            },
            os_type: OsType::Linux,
            size_gb: 50,
            path: PathBuf::from("/dev/zvol/pool/image"),
            format: ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: parent.map(str::to_owned),
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn edit_rejects_missing_storage_and_invalid_os_before_rename() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/base"], log.clone()).await;
        for name in ["pool/base", "pool/missing"] {
            service
                .repository
                .insert(&image(name, name, None))
                .await
                .unwrap();
        }
        let request = UpdateImageRequest {
            name: Some("new".into()),
            os_type: Some("invalid".into()),
            description: None,
            status: None,
        };
        assert!(service.update("pool/base", request).await.is_err());
        assert!(log.lock().unwrap().is_empty());
        assert!(service.rename("pool/missing", "other").await.is_err());
        assert_eq!(
            service.get("pool/missing").await.unwrap().name,
            "pool/missing"
        );
    }

    #[tokio::test]
    async fn edit_and_default_selection_preserve_each_other() {
        let service = service(&["pool/base"], false).await;
        service
            .repository
            .insert(&image("id", "pool/base", None))
            .await
            .unwrap();
        let request = UpdateImageRequest {
            name: None,
            os_type: None,
            description: Some("edited".into()),
            status: None,
        };
        let (edit, selection) =
            tokio::join!(service.update("id", request), service.set_default("id"));
        edit.unwrap();
        selection.unwrap();
        let saved = service.get("id").await.unwrap();
        assert!(saved.is_default);
        assert_eq!(saved.description.as_deref(), Some("edited"));
    }

    #[tokio::test]
    async fn edit_restores_dataset_on_database_failure() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/base"], log.clone()).await;
        service
            .repository
            .insert(&image("id", "pool/base", None))
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER reject_edit BEFORE UPDATE ON images BEGIN SELECT RAISE(ABORT,'write failed'); END")
            .execute(service.repository.test_pool()).await.unwrap();
        assert!(service.rename("id", "new").await.is_err());
        assert_eq!(
            *log.lock().unwrap(),
            ["rename:pool/base:pool/new", "rename:pool/new:pool/base"]
        );
        assert_eq!(service.get("id").await.unwrap().name, "pool/base");
    }

    #[tokio::test]
    async fn rename_refuses_an_image_with_a_saved_client_assignment() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/base"], log.clone()).await;
        service
            .repository
            .insert(&image("base", "pool/base", None))
            .await
            .unwrap();
        sqlx::query("INSERT INTO clients(id,name,mac,ip,master,snapshot,created_at,updated_at) VALUES ('pc','pc','02:00:00:00:00:01','192.0.2.2','pool/base','pool/base@v1','','')")
            .execute(service.repository.test_pool()).await.unwrap();
        assert!(service.rename("base", "new").await.is_err());
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(service.get("base").await.unwrap().name, "pool/base");
    }

    #[tokio::test]
    async fn interrupted_rename_restores_the_dataset_from_the_saved_intent() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/new"], log.clone()).await;
        let image = image("base", "pool/base", None);
        service.repository.insert(&image).await.unwrap();
        service
            .repository
            .reserve_rename(&image, "pool/new", false)
            .await
            .unwrap();
        service.recover_image_storage().await.unwrap();
        assert_eq!(*log.lock().unwrap(), ["rename:pool/new:pool/base"]);
        assert!(service
            .repository
            .image_storage_recovery()
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn interrupted_import_retains_the_unpublished_volume_and_intent() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/import"], log.clone()).await;
        service
            .repository
            .reserve_image_volume("pool/import", "intended")
            .await
            .unwrap();
        service.recover_image_storage().await.unwrap();
        assert_eq!(
            service.repository.image_storage_recovery().await.unwrap()[0].dataset,
            "pool/import"
        );
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn interrupted_import_removes_a_volume_with_matching_ownership() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/import"], log.clone()).await;
        service
            .repository
            .reserve_image_volume("pool/import", "owned-test-import")
            .await
            .unwrap();
        service.recover_image_storage().await.unwrap();
        assert_eq!(*log.lock().unwrap(), ["destroy:pool/import"]);
        assert!(service
            .repository
            .image_storage_recovery()
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn stale_image_metadata_write_is_rejected() {
        let service = service(&["pool/base"], false).await;
        let stale = image("base", "pool/base", None);
        service.repository.insert(&stale).await.unwrap();
        service
            .update(
                "base",
                UpdateImageRequest {
                    name: None,
                    os_type: None,
                    description: Some("new description".into()),
                    status: None,
                },
            )
            .await
            .unwrap();
        assert!(service
            .repository
            .update(&stale, stale.updated_at)
            .await
            .is_err());
        assert_eq!(
            service.get("base").await.unwrap().description.as_deref(),
            Some("new description")
        );
    }

    #[tokio::test]
    async fn edit_reports_orphan_when_cleanup_fails() {
        let service = service(&[], false).await;
        sqlx::query("CREATE TRIGGER reject_create BEFORE INSERT ON images BEGIN SELECT RAISE(ABORT,'write failed'); END")
            .execute(service.repository.test_pool()).await.unwrap();
        let err = service
            .create(CreateImageRequest {
                name: "base".into(),
                os_type: "linux".into(),
                size_gb: 1,
                format: None,
                description: None,
            })
            .await
            .unwrap_err();
        let message = format!("{err:#}");
        for part in ["write failed", "pool/images/base", "unexpected destroy"] {
            assert!(message.contains(part), "{message}");
        }
    }

    #[tokio::test]
    async fn factory_drafts_are_hidden_from_public_image_lists() {
        let service = service(&[], false).await;
        let draft = service
            .create_draft(CreateImageRequest {
                name: "factory-draft".into(),
                os_type: "linux".into(),
                size_gb: 20,
                format: None,
                description: None,
            })
            .await
            .unwrap();
        assert_eq!(draft.status, "draft");
        assert!(service.list().await.unwrap().is_empty());
        assert!(service.rename(&draft.id, "renamed").await.is_err());
        assert!(service.resize(&draft.id, 30).await.is_err());
        assert!(service.create_snapshot(&draft.id, "unsafe").await.is_err());
        assert!(service.delete(&draft.id).await.is_err());
        let published = service
            .publish_draft(&draft.id, "verified factory image".into())
            .await
            .unwrap();
        assert_eq!(published.status, "ready");
        assert_eq!(
            published.description.as_deref(),
            Some("verified factory image")
        );
    }

    #[tokio::test]
    async fn verification_candidates_and_draft_snapshots_remain_private() {
        let service = service(&[], false).await;
        let draft = service
            .create_draft(CreateImageRequest {
                name: "factory-private".into(),
                os_type: "linux".into(),
                size_gb: 20,
                format: None,
                description: None,
            })
            .await
            .unwrap();
        let snapshot = service
            .create_draft_snapshot(&draft.id, "verified")
            .await
            .unwrap();
        let candidate = service
            .create_verification_candidate(&draft.id, &snapshot.name, "verify-private")
            .await
            .unwrap();
        assert_eq!(candidate.status, "verifying");
        assert!(service.list().await.unwrap().is_empty());
        assert!(service.rename(&candidate.id, "public-name").await.is_err());
        assert!(service.delete(&candidate.id).await.is_err());
    }

    #[tokio::test]
    async fn verify_rejects_a_zvol_whose_capacity_differs_from_image_metadata() {
        let service =
            service_with_virtual_size(&["pool/image"], false, 49 * 1024 * 1024 * 1024).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();

        assert!(!service.verify("master").await.unwrap());

        let matching =
            service_with_virtual_size(&["pool/image"], false, 50 * 1024 * 1024 * 1024).await;
        matching
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();
        assert!(matching.verify("master").await.unwrap());
    }

    #[tokio::test]
    async fn verify_returns_false_when_the_zvol_is_missing() {
        let service = service(&[], false).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();

        assert!(!service.verify("master").await.unwrap());
    }

    #[tokio::test]
    async fn health_fails_when_storage_is_missing() {
        let service = service(&[], false).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();

        let health = service.health("master").await.unwrap();

        assert_eq!(health.status, HealthCheckStatus::Fail);
        assert!(health
            .checks
            .iter()
            .any(|check| check.id == "storage" && check.status == HealthCheckStatus::Fail));
    }

    #[tokio::test]
    async fn health_accepts_a_windows_image_with_ntfs_and_an_efi_partition() {
        let virtual_size = 50 * 1024 * 1024 * 1024;
        let mut service = service_with_virtual_size(&["pool/image"], false, virtual_size).await;
        service.backend = Arc::new(FakeStorage {
            present: HashSet::from(["pool/image".to_owned()]),
            virtual_size,
            fail: false,
            fail_rollback: false,
            boot_probe: BootProbe {
                partition_table: Some("gpt".into()),
                filesystem: None,
                partitions: vec![
                    crate::core::image::BootPartition {
                        name: "zd0p1".into(),
                        size: 100 * 1024 * 1024,
                        filesystem: Some("vfat".into()),
                        part_type: Some("EFI System".into()),
                        part_flags: Some("boot".into()),
                    },
                    crate::core::image::BootPartition {
                        name: "zd0p2".into(),
                        size: virtual_size - 100 * 1024 * 1024,
                        filesystem: Some("ntfs".into()),
                        part_type: Some("Microsoft basic data".into()),
                        part_flags: None,
                    },
                ],
            },
            snapshots: Vec::new(),
            promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            imports: Arc::new(std::sync::Mutex::new(Vec::new())),
            allow_destroy: false,
            log: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let mut master = image("master", "pool/image", None);
        master.os_type = OsType::Windows;
        service.repository.insert(&master).await.unwrap();

        let health = service.health("master").await.unwrap();

        assert_eq!(health.status, HealthCheckStatus::Pass);
        assert_eq!(health.boot.partitions.len(), 2);
        assert!(health.checks.iter().any(|check| {
            check.id == "windows-filesystem" && check.status == HealthCheckStatus::Pass
        }));
        assert!(health.checks.iter().any(|check| {
            check.id == "efi-partition" && check.status == HealthCheckStatus::Pass
        }));
    }

    #[test]
    fn imports_raw_files_directly_and_converts_other_formats_at_the_destination() {
        let imports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let backend = FakeStorage {
            present: HashSet::new(),
            virtual_size: 0,
            fail: false,
            fail_rollback: false,
            boot_probe: BootProbe::default(),
            snapshots: Vec::new(),
            promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            imports: Arc::clone(&imports),
            allow_destroy: false,
            log: Arc::new(std::sync::Mutex::new(Vec::new())),
        };

        backend
            .import_recoverable(
                Path::new("/images/source.raw"),
                ImageFormat::Raw,
                "pool/image-disk/test",
                1024,
                "test-import",
            )
            .unwrap();
        backend
            .import_recoverable(
                Path::new("/images/source.qcow2"),
                ImageFormat::Qcow2,
                "pool/image-disk/test-2",
                2048,
                "test-import",
            )
            .unwrap();

        assert_eq!(
            *imports.lock().unwrap(),
            [
                "raw:/images/source.raw:pool/image-disk/test:1024",
                "converted:/images/source.qcow2:pool/image-disk/test-2:2048"
            ]
        );
    }
    #[tokio::test]
    async fn listing_checks_volumes_and_snapshot_names_without_removing_records() {
        let service = service(&["pool/image", "pool/image@present"], false).await;
        for record in [
            image("master", "pool/image", None),
            image("present", "present", Some("master")),
            image("gone", "gone", Some("master")),
            image("missing", "pool/missing", None),
        ] {
            service.repository.insert(&record).await.unwrap();
        }
        let images = service.list().await.unwrap();
        assert_eq!(
            images.iter().find(|i| i.id == "gone").unwrap().status,
            "missing"
        );
        assert_eq!(
            images.iter().find(|i| i.id == "missing").unwrap().status,
            "missing"
        );
        assert_eq!(
            images.iter().find(|i| i.id == "present").unwrap().status,
            "ready"
        );
        assert_eq!(service.repository.list().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn rollback_requires_approval_before_pruning_newer_snapshots() {
        let service = service(&[], false).await;
        let now = Utc::now();
        let mut master = image("master", "pool/image", None);
        master.created_at = now;
        let mut old = image("old", "old", Some("master"));
        old.created_at = now - chrono::Duration::minutes(1);
        let mut newer = image("newer", "newer", Some("master"));
        newer.created_at = now + chrono::Duration::minutes(1);
        for record in [&master, &old, &newer] {
            service.repository.insert(record).await.unwrap();
        }

        let result = service.rollback_snapshot("master", "old", false, &[]).await;

        assert!(result
            .unwrap_err()
            .to_string()
            .contains("explicit prune approval"));
        let images = service.repository.list().await.unwrap();
        assert!(images.iter().any(|record| record.id == "newer"));
    }

    #[tokio::test]
    async fn rollback_rejects_a_stale_prune_approval() {
        let service = service(&[], false).await;
        let now = Utc::now();
        let master = image("master", "pool/image", None);
        let mut old = image("old", "old", Some("master"));
        old.created_at = now - chrono::Duration::minutes(1);
        let mut newer = image("newer", "newer", Some("master"));
        newer.created_at = now + chrono::Duration::minutes(1);
        for record in [&master, &old, &newer] {
            service.repository.insert(record).await.unwrap();
        }

        let error = service
            .rollback_snapshot("master", "old", true, &[])
            .await
            .unwrap_err();

        assert!(error.to_string().contains("changed since confirmation"));
        assert!(service.repository.get("newer").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn rollback_prunes_newer_snapshot_metadata_only_after_storage_succeeds() {
        let service = service(&[], false).await;
        let now = Utc::now();
        let master = image("master", "pool/image", None);
        let mut old = image("old", "old", Some("master"));
        old.created_at = now - chrono::Duration::minutes(1);
        let mut newer = image("newer", "newer", Some("master"));
        newer.created_at = now + chrono::Duration::minutes(1);
        for record in [&master, &old, &newer] {
            service.repository.insert(record).await.unwrap();
        }

        assert_eq!(
            service
                .rollback_snapshot("master", "old", true, &["newer".to_string()])
                .await
                .unwrap(),
            1
        );
        let images = service.repository.list().await.unwrap();
        assert!(!images.iter().any(|record| record.id == "newer"));
        assert!(images.iter().any(|record| record.id == "old"));
    }

    #[tokio::test]
    async fn rollback_failure_keeps_newer_snapshot_metadata() {
        let mut service = service(&[], false).await;
        service.backend = Arc::new(FakeStorage {
            present: HashSet::new(),
            virtual_size: 0,
            fail: false,
            fail_rollback: true,
            boot_probe: BootProbe::default(),
            snapshots: Vec::new(),
            promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            imports: Arc::new(std::sync::Mutex::new(Vec::new())),
            allow_destroy: false,
            log: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let master = image("master", "pool/image", None);
        let mut old = image("old", "old", Some("master"));
        old.created_at = Utc::now() - chrono::Duration::minutes(1);
        let mut newer = image("newer", "newer", Some("master"));
        newer.created_at = Utc::now() + chrono::Duration::minutes(1);
        for record in [&master, &old, &newer] {
            service.repository.insert(record).await.unwrap();
        }

        assert!(service
            .rollback_snapshot("master", "old", true, &["newer".to_string()])
            .await
            .is_err());
        assert!(service
            .repository
            .list()
            .await
            .unwrap()
            .iter()
            .any(|record| record.id == "newer"));
    }

    #[tokio::test]
    async fn rollback_refuses_images_with_dependent_clones() {
        let service = service(&[], false).await;
        let master = image("master", "pool/image", None);
        let mut snapshot = image("snapshot", "stable", Some("master"));
        snapshot.created_at = Utc::now() - chrono::Duration::minutes(1);
        let mut clone = image("clone", "pool/clone", Some("master"));
        clone.kind = ImageKind::Clone;
        for record in [&master, &snapshot, &clone] {
            service.repository.insert(record).await.unwrap();
        }

        let error = service
            .rollback_snapshot("master", "stable", true, &[])
            .await
            .unwrap_err();

        assert!(error.to_string().contains("dependent clones"));
        assert!(service.repository.get("snapshot").await.unwrap().is_some());
    }
    #[tokio::test]
    async fn rollback_refuses_clients_assigned_to_a_newer_snapshot() {
        let service = service(&[], false).await;
        let now = Utc::now();
        let master = image("master", "pool/image", None);
        let mut old = image("old", "old", Some("master"));
        old.created_at = now - chrono::Duration::minutes(1);
        let mut newer = image("newer", "newer", Some("master"));
        newer.created_at = now + chrono::Duration::minutes(1);
        for record in [&master, &old, &newer] {
            service.repository.insert(record).await.unwrap();
        }
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, snapshot, created_at, updated_at) VALUES ('client', 'PC-01', '02:00:00:00:00:01', '192.0.2.10', 'pool/image', 'pool/image@newer', '2026-10-12', '2026-10-12')")
            .execute(service.repository.test_pool())
            .await
            .unwrap();

        let error = service
            .rollback_snapshot("master", "old", true, &["newer".to_string()])
            .await
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("clients are assigned to newer snapshots"));
        assert!(service.repository.get("newer").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn rollback_refuses_untracked_zfs_snapshots() {
        let mut service = service(&[], false).await;
        service.backend = Arc::new(FakeStorage {
            present: HashSet::new(),
            virtual_size: 0,
            fail: false,
            fail_rollback: false,
            boot_probe: BootProbe::default(),
            snapshots: vec!["manual-backup".into()],
            promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            imports: Arc::new(std::sync::Mutex::new(Vec::new())),
            allow_destroy: false,
            log: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        let now = Utc::now();
        let master = image("master", "pool/image", None);
        let mut old = image("old", "old", Some("master"));
        old.created_at = now - chrono::Duration::minutes(1);
        for record in [&master, &old] {
            service.repository.insert(record).await.unwrap();
        }

        let error = service
            .rollback_snapshot("master", "old", true, &[])
            .await
            .unwrap_err();

        assert!(error.to_string().contains("untracked ZFS snapshots"));
        assert!(error.to_string().contains("manual-backup"));
    }

    #[tokio::test]
    async fn missing_snapshot_then_missing_default_can_be_removed() {
        let service = service(&[], false).await;
        let mut master = image("master", "pool/image", None);
        master.is_default = true;
        service.repository.insert(&master).await.unwrap();
        service
            .repository
            .insert(&image("snap", "gone", Some("master")))
            .await
            .unwrap();
        service.delete("snap").await.unwrap();
        service.delete("master").await.unwrap();
        assert!(service.repository.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn promoting_serviced_clone_severs_its_origin_and_is_retry_safe() {
        let service = service(&["pool/clone"], false).await;
        service.promote_clone("pool/clone").await.unwrap();
        service.promote_clone("pool/clone").await.unwrap();
        assert_eq!(service.backend.clone_origin("pool/clone").unwrap(), None);
    }
    #[tokio::test]
    async fn failed_query_never_allows_metadata_deletion() {
        let service = service(&[], true).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();
        assert!(service.delete("master").await.is_err());
        assert!(service.repository.get("master").await.unwrap().is_some());
        assert!(service.list().await.is_err());
    }

    #[tokio::test]
    async fn awaiting_windows_revision_can_replace_the_default() {
        let service = service(&[], false).await;
        let mut current = image("current", "pool/current", None);
        current.is_default = true;
        service.repository.insert(&current).await.unwrap();
        let candidate = image("candidate", "pool/candidate", None);
        service.repository.insert(&candidate).await.unwrap();
        service
            .repository
            .insert_driver_revision(&crate::core::image::ImageDriverRevision {
                id: "revision".into(),
                source_image_id: "current".into(),
                source_snapshot: "pool/current@snap".into(),
                revision_image_id: Some("candidate".into()),
                driver_package_ids: vec![],
                driver_set_hash: "hash".into(),
                status: crate::core::image::DriverRevisionStatus::AwaitingTest,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();

        assert!(service.set_default("candidate").await.unwrap().is_default);
        assert!(
            !service
                .repository
                .get("current")
                .await
                .unwrap()
                .unwrap()
                .is_default
        );
        assert!(
            service
                .repository
                .get("candidate")
                .await
                .unwrap()
                .unwrap()
                .is_default
        );

        assert!(!service.repository.set_default("missing").await.unwrap());
        assert!(
            service
                .repository
                .get("candidate")
                .await
                .unwrap()
                .unwrap()
                .is_default
        );
    }

    #[tokio::test]
    async fn revision_can_be_default_without_a_matching_test_for_every_recorded_nic() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let service = ImageService::with_backend(
            ImageRepository::new(pool.clone()),
            Arc::new(FakeStorage {
                present: HashSet::new(),
                virtual_size: 0,
                fail: false,
                fail_rollback: false,
                boot_probe: BootProbe::default(),
                snapshots: Vec::new(),
                promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                imports: Arc::new(std::sync::Mutex::new(Vec::new())),
                allow_destroy: false,
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
            }),
        );
        let mut current = image("current", "pool/current", None);
        current.is_default = true;
        service.repository.insert(&current).await.unwrap();
        service
            .repository
            .insert(&image("candidate", "pool/candidate", None))
            .await
            .unwrap();
        sqlx::query("INSERT INTO clients(id, name, mac, ip, master, created_at, updated_at) VALUES ('test-client', 'test-client', '02:00:00:00:00:01', '192.0.2.10', 'pool/candidate', '2026-10-12T00:00:00Z', '2026-10-12T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        service
            .repository
            .insert_driver_revision(&crate::core::image::ImageDriverRevision {
                id: "revision".into(),
                source_image_id: "current".into(),
                source_snapshot: "pool/current@snap".into(),
                revision_image_id: Some("candidate".into()),
                driver_package_ids: vec!["nic-b".into()],
                driver_set_hash: "hash".into(),
                status: crate::core::image::DriverRevisionStatus::Ready,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
        sqlx::query("INSERT INTO windows_nic_inventory (mac, boot_nic_ids, observed_at) VALUES ('02:00:00:00:00:01', '[\"PCI\\\\VEN_10EC&DEV_8168\"]', '2026-10-12T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO windows_revision_boot_tests (id, revision_id, test_client_id, expected_nic_id, candidate_image_id, candidate_snapshot, status, reported_revision, reported_nic_id, result_at, created_at) VALUES ('test', 'revision', 'test-client', 'PCI\\VEN_8086&DEV_15F3', 'candidate', '', 'passed', 'revision', 'PCI\\VEN_8086&DEV_15F3', '2026-10-12T00:00:00Z', '2026-10-12T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();

        assert!(service.set_default("candidate").await.unwrap().is_default);
        assert!(
            !service
                .repository
                .get("current")
                .await
                .unwrap()
                .unwrap()
                .is_default
        );
    }

    #[tokio::test]
    async fn deleting_boot_test_candidate_preserves_history() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let mut service = service(&[], false).await;
        service.repository = ImageRepository::new(pool.clone());
        for id in ["source", "candidate"] {
            service
                .repository
                .insert(&image(id, &format!("pool/{id}"), None))
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO windows_image_driver_revisions (id, source_image_id, source_snapshot, driver_set_hash, status, created_at, updated_at) VALUES ('revision', 'source', 'pool/source@snap', 'hash', 'ready', '2026-10-12', '2026-10-12')")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO windows_revision_boot_tests (id, revision_id, test_client_id, expected_nic_id, candidate_image_id, candidate_snapshot, status, created_at) VALUES ('test', 'revision', 'client', 'nic', 'candidate', 'pool/candidate@snap', 'passed', '2026-10-12')")
            .execute(&pool).await.unwrap();

        service.backend = Arc::new(FakeStorage {
            present: HashSet::from(["pool/candidate".to_owned()]),
            virtual_size: 50 * 1024 * 1024 * 1024,
            fail: false,
            fail_rollback: false,
            boot_probe: BootProbe::default(),
            snapshots: Vec::new(),
            promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            imports: Arc::new(std::sync::Mutex::new(Vec::new())),
            allow_destroy: false,
            log: Arc::new(std::sync::Mutex::new(Vec::new())),
        });
        assert!(service
            .delete("candidate")
            .await
            .unwrap_err()
            .to_string()
            .contains("failed to delete image"));
        assert!(service.get_optional("candidate").await.unwrap().is_some());
        let candidate: Option<String> = sqlx::query_scalar(
            "SELECT candidate_image_id FROM windows_revision_boot_tests WHERE id = 'test'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(candidate.as_deref(), Some("candidate"));
        service.backend = Arc::new(FakeStorage {
            present: HashSet::new(),
            virtual_size: 0,
            fail: false,
            fail_rollback: false,
            boot_probe: BootProbe::default(),
            snapshots: Vec::new(),
            promoted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            imports: Arc::new(std::sync::Mutex::new(Vec::new())),
            allow_destroy: false,
            log: Arc::new(std::sync::Mutex::new(Vec::new())),
        });

        service.delete("candidate").await.unwrap();
        assert!(service.get_optional("candidate").await.unwrap().is_none());
        let history: (Option<String>, String, String) = sqlx::query_as("SELECT candidate_image_id, candidate_snapshot, status FROM windows_revision_boot_tests WHERE id = 'test'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(
            history,
            (None, "pool/candidate@snap".into(), "passed".into())
        );
    }

    #[tokio::test]
    async fn referenced_source_is_rejected_before_destroying_storage() {
        let service = service(&["pool/source"], false).await;
        service
            .repository
            .insert(&image("source", "pool/source", None))
            .await
            .unwrap();
        service
            .repository
            .insert_driver_revision(&crate::core::image::ImageDriverRevision {
                id: "revision".into(),
                source_image_id: "source".into(),
                source_snapshot: "pool/source@snap".into(),
                revision_image_id: None,
                driver_package_ids: vec![],
                driver_set_hash: "hash".into(),
                status: crate::core::image::DriverRevisionStatus::Ready,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
        let error = service.delete("source").await.unwrap_err();
        assert!(
            format!("{error:#}").contains("required by driver revisions or super sessions"),
            "{error:#}"
        );
        assert!(service.get_optional("source").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn existing_default_and_dependent_records_remain_protected() {
        let service = service(&["pool/image"], false).await;
        let mut master = image("master", "pool/image", None);
        master.is_default = true;
        service.repository.insert(&master).await.unwrap();
        assert!(service
            .delete("master")
            .await
            .unwrap_err()
            .to_string()
            .contains("default"));
        sqlx::query("UPDATE images SET is_default = 0 WHERE id = 'master'")
            .execute(service.repository.test_pool())
            .await
            .unwrap();
        service
            .repository
            .insert(&image("snap", "gone", Some("master")))
            .await
            .unwrap();
        assert!(service
            .delete("master")
            .await
            .unwrap_err()
            .to_string()
            .contains("dependent"));
        assert_eq!(service.repository.list().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn missing_parent_storage_prunes_stale_dependent_metadata() {
        let service = service(&[], false).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();
        let mut clone = image("clone", "pool/clone", Some("master"));
        clone.kind = ImageKind::Clone;
        service.repository.insert(&clone).await.unwrap();

        service.delete("master").await.unwrap();

        assert!(service.repository.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_parent_storage_still_blocks_a_live_dependent_clone() {
        let service = service(&["pool/clone"], false).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();
        let mut clone = image("clone", "pool/clone", Some("master"));
        clone.kind = ImageKind::Clone;
        service.repository.insert(&clone).await.unwrap();

        let error = service.delete("master").await.unwrap_err();

        assert!(error.to_string().contains("dependent"), "{error:#}");
        assert_eq!(service.repository.list().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn applying_a_snapshot_creates_an_assignable_master_and_preserves_the_source() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/image"], log.clone()).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();
        service
            .repository
            .insert(&image("snap", "stable", Some("master")))
            .await
            .unwrap();

        let applied = service
            .apply_snapshot("master", "stable", "image-restored")
            .await
            .unwrap();

        assert_eq!(applied.name, "pool/image-restored");
        assert_eq!(applied.kind, ImageKind::Master);
        assert_eq!(applied.parent_id, None);
        assert_eq!(applied.source_snapshot, None);
        assert_eq!(applied.status, "ready");
        assert_eq!(
            applied.description.as_deref(),
            Some("Restore point of pool/image@stable")
        );

        let source_snapshots = service.snapshots("master").await.unwrap();
        assert_eq!(source_snapshots.len(), 1);
        assert_eq!(source_snapshots[0].id, "snap");
        assert_eq!(
            log.lock().unwrap().as_slice(),
            ["clone:pool/image@stable:pool/image-restored"]
        );
    }

    #[tokio::test]
    async fn adaptation_clones_a_private_master_without_changing_source_lineage() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/image"], log.clone()).await;
        let mut source = image("master", "pool/image", None);
        source.os_type = OsType::Windows;
        let snapshot = image("snap", "stable", Some("master"));
        service.repository.insert(&source).await.unwrap();
        service.repository.insert(&snapshot).await.unwrap();
        let draft = service
            .create_adaptation_draft("master", "stable", "adapted")
            .await
            .unwrap();
        assert_eq!(draft.kind, ImageKind::Master);
        assert_eq!(draft.status, "draft");
        assert_eq!(draft.os_type, OsType::Windows);
        assert_eq!(draft.size_gb, source.size_gb);
        assert!(draft.parent_id.is_none());
        assert!(service
            .list()
            .await
            .unwrap()
            .iter()
            .all(|image| image.id != draft.id));
        assert_eq!(service.get("master").await.unwrap().status, "ready");
        assert_eq!(
            service.snapshots("master").await.unwrap()[0].id,
            snapshot.id
        );
        assert_eq!(
            log.lock().unwrap().as_slice(),
            ["clone:pool/image@stable:pool/adapted"]
        );
    }

    #[tokio::test]
    async fn adaptation_rejects_unsafe_sources_before_storage_mutation() {
        for scenario in [
            "linux",
            "draft",
            "clone",
            "snapshot",
            "unready_snapshot",
            "wrong_parent",
            "missing",
        ] {
            let log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let service = service_with_log(&["pool/image"], log.clone()).await;
            let mut source = image("master", "pool/image", None);
            source.os_type = OsType::Windows;
            let mut snapshot = image("snap", "stable", Some("master"));
            match scenario {
                "linux" => source.os_type = OsType::Linux,
                "draft" => source.status = "draft".into(),
                "clone" => source.kind = ImageKind::Clone,
                "snapshot" => source.kind = ImageKind::Snapshot,
                "unready_snapshot" => snapshot.status = "verifying".into(),
                "wrong_parent" => snapshot.parent_id = Some("other".into()),
                _ => {}
            }
            service.repository.insert(&source).await.unwrap();
            service.repository.insert(&snapshot).await.unwrap();
            let selected = if scenario == "missing" {
                "missing"
            } else {
                "stable"
            };
            assert!(
                service
                    .create_adaptation_draft("master", selected, "adapted")
                    .await
                    .is_err(),
                "{scenario}"
            );
            assert!(log.lock().unwrap().is_empty(), "{scenario}");
            assert_eq!(service.repository.list().await.unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn cloning_a_snapshot_still_records_a_dependent_clone() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/image"], log.clone()).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();
        service
            .repository
            .insert(&image("snap", "stable", Some("master")))
            .await
            .unwrap();

        let clone = service
            .clone_image("master", "stable", "image-clone")
            .await
            .unwrap();

        assert_eq!(clone.kind, ImageKind::Clone);
        assert_eq!(clone.parent_id.as_deref(), Some("master"));
        assert_eq!(clone.source_snapshot.as_deref(), Some("stable"));
        assert_eq!(
            log.lock().unwrap().as_slice(),
            ["clone:pool/image@stable:pool/image-clone"]
        );
    }

    #[tokio::test]
    async fn applying_a_missing_snapshot_fails_without_creating_an_image() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/image"], log.clone()).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();

        let error = service
            .apply_snapshot("master", "missing", "image-restored")
            .await
            .unwrap_err();

        assert!(error.to_string().contains("snapshot 'missing' not found"));
        assert!(log.lock().unwrap().is_empty());
        assert!(service.snapshots("master").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn applying_from_a_snapshot_record_is_rejected() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/image"], log.clone()).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();
        service
            .repository
            .insert(&image("snap", "stable", Some("master")))
            .await
            .unwrap();

        let error = service
            .apply_snapshot("snap", "stable", "image-restored")
            .await
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("cannot create an image from a snapshot record directly"));
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn applying_to_an_existing_dataset_is_rejected() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/image", "pool/existing"], log.clone()).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();
        service
            .repository
            .insert(&image("snap", "stable", Some("master")))
            .await
            .unwrap();

        let error = service
            .apply_snapshot("master", "stable", "existing")
            .await
            .unwrap_err();

        assert!(error.to_string().contains("already exists"));
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn applying_destroys_the_clone_when_metadata_insertion_fails() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = service_with_log(&["pool/image"], log.clone()).await;
        service
            .repository
            .insert(&image("master", "pool/image", None))
            .await
            .unwrap();
        service
            .repository
            .insert(&image("snap", "stable", Some("master")))
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_apply_insert BEFORE INSERT ON images \
             BEGIN SELECT RAISE(ABORT, 'forced insert failure'); END",
        )
        .execute(service.repository.test_pool())
        .await
        .unwrap();

        let error = service
            .apply_snapshot("master", "stable", "image-restored")
            .await
            .unwrap_err();

        assert!(format!("{error:#}").contains("failed to persist image from snapshot"));
        assert_eq!(
            log.lock().unwrap().as_slice(),
            [
                "clone:pool/image@stable:pool/image-restored",
                "destroy:pool/image-restored"
            ]
        );
        assert_eq!(service.snapshots("master").await.unwrap().len(), 1);
    }
}
