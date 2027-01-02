use anyhow::Result;
use std::path::Path;

use crate::core::image::{BootProbe, ImageFormat, ImageInfo};

#[derive(Debug, Clone)]
pub struct ImageBackendInfo {
    pub virtual_size: u64,
    pub actual_size: u64,
    pub format: ImageFormat,
    pub backing_file: Option<String>,
    pub snapshots: Vec<String>,
}

impl From<ImageBackendInfo> for ImageInfo {
    fn from(info: ImageBackendInfo) -> Self {
        Self {
            virtual_size: info.virtual_size,

            actual_size: info.actual_size,

            format: info.format.to_string(),

            backing_file: info.backing_file,

            snapshots: info.snapshots,
        }
    }
}

pub trait ImageBackend: Send + Sync {
    /// Reject a volume whose local mounts prevent an exclusive iSCSI export.
    ///
    /// `name` identifies the volume, including any mounted partitions or mappings.
    /// Returns an error when mount inspection is unavailable or a mount is found.
    fn validate_unmounted(&self, _name: &str) -> Result<()> {
        anyhow::bail!("volume mount inspection is unavailable")
    }

    /// Wait until the device names of `volumes` reflect completed storage changes.
    ///
    /// A listed name may have no volume, such as after a rename; the wait then
    /// ensures that its old device name is gone. Other devices are not waited for.
    fn settle_device_changes(&self, _volumes: &[&str]) -> Result<()> {
        anyhow::bail!("device settling is unavailable")
    }
    /// Authoritative immutable origin; unknown backends cannot auto-reset safely.
    fn clone_origin(&self, _name: &str) -> Result<Option<String>> {
        anyhow::bail!("clone origin inspection is unavailable")
    }
    /// List dataset origins in one storage query for the image catalog.
    fn clone_origins(&self) -> Result<std::collections::HashMap<String, String>> {
        anyhow::bail!("clone origin inventory is unavailable")
    }

    fn exists(&self, name: &str) -> Result<bool>;

    /// Check storage presence without treating query failures as missing objects.
    fn check_presence(&self, names: &[String]) -> Result<Vec<bool>> {
        names.iter().map(|name| self.exists(name)).collect()
    }

    /// Stable storage identity that survives a dataset rename.
    fn volume_guid(&self, _name: &str) -> Result<String> {
        anyhow::bail!("volume identity inspection is unavailable")
    }

    /// Commit every write the volume has accepted to the pool.
    fn flush(&self, _name: &str) -> Result<()> {
        anyhow::bail!("volume flush is unavailable")
    }

    /// Committed bytes that `name` holds beyond its newest snapshot or origin.
    fn written(&self, _name: &str) -> Result<u64> {
        anyhow::bail!("written size inspection is unavailable")
    }

    /// Whether `name` has snapshots of its own, not counting its origin.
    fn has_snapshots(&self, _name: &str) -> Result<bool> {
        anyhow::bail!("snapshot inspection is unavailable")
    }

    fn create_volume(&self, name: &str, size_gb: u64) -> Result<()>;

    fn destroy(&self, name: &str) -> Result<()>;

    fn rename(&self, old_name: &str, new_name: &str) -> Result<()>;

    /// Clone a ZFS/image snapshot into a writable client image.
    ///
    /// `source` must identify an immutable snapshot.
    /// `destination` must identify the new writable image.
    fn clone_image(&self, source: &str, destination: &str) -> Result<()>;
    /// Whether `snapshot` is the newest one of its dataset.
    fn is_latest_snapshot(&self, _snapshot: &str) -> Result<bool> {
        anyhow::bail!("snapshot order inspection is unavailable")
    }
    /// Whether two names hold the same snapshot, as send and receive keep it.
    fn is_same_snapshot(&self, _first: &str, _second: &str) -> Result<bool> {
        anyhow::bail!("snapshot identity inspection is unavailable")
    }
    fn create_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()>;
    /// Create a new snapshot, rejecting a destination that already exists.
    fn create_new_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        anyhow::ensure!(
            !self.exists(&format!("{dataset}@{snapshot}"))?,
            "snapshot already exists"
        );
        self.create_snapshot(dataset, snapshot)
    }

    /// Add a clone's snapshot to its origin image as a release. The clone may
    /// no longer exist afterwards.
    ///
    /// With `retired_guid`, the replaced volume is destroyed only if it still has
    /// this identity right before that.
    fn adopt_clone_release(
        &self,
        _origin: &str,
        _source: &str,
        _destination: &str,
        _retired_guid: Option<&str>,
    ) -> Result<()> {
        anyhow::bail!("incremental clone publication is unavailable")
    }

    /// Complete an [`Self::adopt_clone_release`] that stopped part of the way.
    fn finish_interrupted_release(
        &self,
        _origin: &str,
        _source: &str,
        _destination: &str,
        _retired_guid: Option<&str>,
    ) -> Result<()> {
        Ok(())
    }

    /// The name [`Self::adopt_clone_release`] gives the volume it replaces. It
    /// destroys that volume at the end, but only logs a failure to do so.
    fn retired_volume(&self, _image: &str, _release: &str) -> Result<String> {
        anyhow::bail!("incremental clone publication is unavailable")
    }

    /// Destroy a replaced volume that is still there, if its identity is `guid`.
    fn discard_retired_volume(&self, _image: &str, _retired: &str, _guid: &str) -> Result<()> {
        anyhow::bail!("incremental clone publication is unavailable")
    }

    /// Fail unless `volume` holds a fully shut down Windows without its answer
    /// file in any known place.
    fn verify_first_boot(&self, _volume: &str) -> Result<()> {
        anyhow::bail!("first boot inspection is unavailable")
    }

    fn destroy_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()>;

    fn rollback_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()>;

    /// Roll back only if no newer snapshots need to be removed.
    fn rollback_latest_snapshot(&self, _dataset: &str, _snapshot: &str) -> Result<()> {
        anyhow::bail!("non-pruning snapshot rollback is unavailable")
    }

    fn resize(&self, name: &str, size_gb: u64) -> Result<()>;

    fn import_raw(&self, source: &Path, destination: &str, size_bytes: u64) -> Result<()>;

    /// Convert a non-raw source directly into the destination image volume.
    fn import_converted(&self, _source: &Path, _destination: &str, _size_bytes: u64) -> Result<()> {
        anyhow::bail!("converted image import is unavailable")
    }

    /// Import with a durable operation identity when supported by the backend.
    fn import_recoverable(
        &self,
        source: &Path,
        format: ImageFormat,
        destination: &str,
        size_bytes: u64,
        _image_id: &str,
    ) -> Result<()> {
        if format == ImageFormat::Raw {
            self.import_raw(source, destination, size_bytes)
        } else {
            self.import_converted(source, destination, size_bytes)
        }
    }

    fn owns_pending_import(&self, _destination: &str, _image_id: &str) -> Result<bool> {
        Ok(false)
    }

    fn verify(&self, name: &str) -> Result<bool>;

    fn info(&self, name: &str) -> Result<ImageBackendInfo>;

    /// Read-only block-device metadata for image health inspection.
    ///
    /// The default is an empty probe so backends used only for metadata
    /// operations do not need to implement device inspection.
    fn probe_boot(&self, _name: &str) -> Result<BootProbe> {
        Ok(BootProbe::default())
    }

    fn set_os_type(&self, name: &str, os_type: &str) -> Result<()>;

    fn image_parent(&self) -> Result<String>;
}
