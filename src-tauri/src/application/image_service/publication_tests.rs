//! Adding a working copy's changes to its source image as a new snapshot.

use super::*;
use crate::infrastructure::image::ImageBackendInfo;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
};

/// Datasets with their origins, and snapshots in creation order with the
/// identity that send and receive preserve.
#[derive(Default)]
pub(crate) struct FakeZfs {
    datasets: Mutex<HashMap<String, Option<String>>>,
    snapshots: Mutex<Vec<(String, usize)>>,
    identities: AtomicUsize,
    receives: AtomicUsize,
    fail_receive: AtomicBool,
    /// Storage identity of each volume, kept when it is renamed.
    guids: Mutex<HashMap<String, usize>>,
    /// Leave replaced volumes behind, as a busy device does.
    pub(crate) keep_retired: AtomicBool,
    /// Another volume takes the retired name just before it is destroyed.
    pub(crate) swap_retired: AtomicBool,
    /// Why the disk of a first boot may not be published.
    pub(crate) unclean_first_boot: AtomicBool,
}

impl FakeZfs {
    fn identity(&self, snapshot: &str) -> Option<usize> {
        let snapshots = self.snapshots.lock().unwrap();
        let found = snapshots.iter().find(|(name, _)| name == snapshot);
        found.map(|(_, identity)| *identity)
    }

    fn guid(&self, volume: &str) -> usize {
        let mut guids = self.guids.lock().unwrap();
        *guids
            .entry(volume.into())
            .or_insert_with(|| self.identities.fetch_add(1, Ordering::SeqCst))
    }

    fn discard(&self, retired: &str, guid: Option<&str>) -> Result<()> {
        anyhow::ensure!(!self.keep_retired.load(Ordering::SeqCst), "dataset is busy");
        if self.swap_retired.swap(false, Ordering::SeqCst) {
            self.guids.lock().unwrap().remove(retired);
        }
        anyhow::ensure!(
            guid.map_or(true, |guid| guid == self.guid(retired).to_string()),
            "not the replaced volume"
        );
        self.destroy(retired)
    }

    pub(crate) fn receives(&self) -> usize {
        self.receives.load(Ordering::SeqCst)
    }
}

impl ImageBackend for FakeZfs {
    fn validate_unmounted(&self, _: &str) -> Result<()> {
        Ok(())
    }
    fn settle_device_changes(&self, _volumes: &[&str]) -> Result<()> {
        Ok(())
    }
    fn clone_origin(&self, name: &str) -> Result<Option<String>> {
        Ok(self.datasets.lock().unwrap().get(name).cloned().flatten())
    }
    fn exists(&self, name: &str) -> Result<bool> {
        Ok(self.datasets.lock().unwrap().contains_key(name) || self.identity(name).is_some())
    }
    fn create_volume(&self, name: &str, _: u64) -> Result<()> {
        self.datasets.lock().unwrap().insert(name.into(), None);
        Ok(())
    }
    fn destroy(&self, name: &str) -> Result<()> {
        let prefix = format!("{name}@");
        let snapshots = self.snapshots.lock().unwrap();
        anyhow::ensure!(
            !snapshots.iter().any(|(s, _)| s.starts_with(&prefix)),
            "volume has snapshots"
        );
        self.datasets.lock().unwrap().remove(name);
        self.guids.lock().unwrap().remove(name);
        Ok(())
    }
    fn volume_guid(&self, name: &str) -> Result<String> {
        anyhow::ensure!(self.exists(name)?, "no such volume");
        Ok(self.guid(name).to_string())
    }
    fn rename(&self, _: &str, _: &str) -> Result<()> {
        unimplemented!()
    }
    fn clone_image(&self, source: &str, destination: &str) -> Result<()> {
        self.datasets
            .lock()
            .unwrap()
            .insert(destination.into(), Some(source.into()));
        Ok(())
    }
    fn create_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        let identity = self.identities.fetch_add(1, Ordering::SeqCst);
        self.snapshots
            .lock()
            .unwrap()
            .push((format!("{dataset}@{snapshot}"), identity));
        Ok(())
    }
    fn is_latest_snapshot(&self, snapshot: &str) -> Result<bool> {
        let (dataset, _) = snapshot.split_once('@').context("no dataset")?;
        let prefix = format!("{dataset}@");
        let snapshots = self.snapshots.lock().unwrap();
        let latest = snapshots.iter().rev().find(|(s, _)| s.starts_with(&prefix));
        Ok(latest.is_some_and(|(name, _)| name == snapshot))
    }
    fn is_same_snapshot(&self, first: &str, second: &str) -> Result<bool> {
        let identity = self.identity(first);
        Ok(identity.is_some() && identity == self.identity(second))
    }
    fn adopt_clone_release(
        &self,
        origin: &str,
        source: &str,
        destination: &str,
        retired_guid: Option<&str>,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.fail_receive.load(Ordering::SeqCst),
            "destination has been modified"
        );
        anyhow::ensure!(self.is_latest_snapshot(origin)?, "origin is not current");
        let identity = self.identity(source).context("source is missing")?;
        self.snapshots
            .lock()
            .unwrap()
            .push((destination.into(), identity));
        // As with ZFS, the working copy becomes the image and is gone.
        let working = source.split_once('@').context("no dataset")?.0;
        self.datasets.lock().unwrap().remove(working);
        self.snapshots.lock().unwrap().retain(|(s, _)| s != source);
        self.receives.fetch_add(1, Ordering::SeqCst);
        let (image, release) = destination.split_once('@').context("no dataset")?;
        let retired = self.retired_volume(image, release)?;
        let (old, new) = (self.guid(image), self.guid(working));
        self.guids
            .lock()
            .unwrap()
            .extend([(retired.clone(), old), (image.to_owned(), new)]);
        self.clone_image(origin, &retired)?;
        // Like the real adapter, a volume that stays behind is no error.
        self.discard(&retired, retired_guid).ok();
        Ok(())
    }
    fn finish_interrupted_release(
        &self,
        origin: &str,
        source: &str,
        _: &str,
        retired_guid: Option<&str>,
    ) -> Result<()> {
        let image = origin.split_once('@').context("no dataset")?.0;
        let (clone, release) = source.split_once('@').context("no dataset")?;
        let retired = self.retired_volume(image, release)?;
        if !self.exists(clone)? && self.exists(&retired)? {
            self.discard(&retired, retired_guid).ok();
        }
        Ok(())
    }
    fn retired_volume(&self, image: &str, release: &str) -> Result<String> {
        Ok(format!("{image}-retired-{release}"))
    }
    fn discard_retired_volume(&self, _: &str, retired: &str, guid: &str) -> Result<()> {
        self.discard(retired, Some(guid))
    }
    fn verify_first_boot(&self, _: &str) -> Result<()> {
        anyhow::ensure!(
            !self.unclean_first_boot.load(Ordering::SeqCst),
            "the answer file is still present"
        );
        Ok(())
    }
    fn destroy_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        let name = format!("{dataset}@{snapshot}");
        let datasets = self.datasets.lock().unwrap();
        anyhow::ensure!(
            !datasets.iter().any(
                |(clone, origin)| clone.contains("-retired-") && origin.as_ref() == Some(&name)
            ),
            "snapshot has dependent clones"
        );
        self.snapshots.lock().unwrap().retain(|(s, _)| *s != name);
        Ok(())
    }
    fn rollback_snapshot(&self, _: &str, _: &str) -> Result<()> {
        unimplemented!()
    }
    fn resize(&self, _: &str, _: u64) -> Result<()> {
        unimplemented!()
    }
    fn import_raw(&self, _: &Path, _: &str, _: u64) -> Result<()> {
        unimplemented!()
    }
    fn verify(&self, name: &str) -> Result<bool> {
        self.exists(name)
    }
    fn info(&self, _: &str) -> Result<ImageBackendInfo> {
        Ok(ImageBackendInfo {
            virtual_size: 20 << 30,
            actual_size: 20 << 30,
            format: ImageFormat::Raw,
            backing_file: None,
            snapshots: Vec::new(),
        })
    }
    fn set_os_type(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    fn image_parent(&self) -> Result<String> {
        Ok("pool".into())
    }
}

/// Image `pool/windows` (id `source`) with snapshot `installed`, and a working
/// copy of that snapshot, `pool/draft` (id `draft`).
pub(crate) async fn fixture(pool: sqlx::SqlitePool) -> (ImageService, Arc<FakeZfs>) {
    let zfs = Arc::new(FakeZfs::default());
    zfs.create_volume("pool/windows", 20).unwrap();
    zfs.create_snapshot("pool/windows", "installed").unwrap();
    zfs.clone_image("pool/windows@installed", "pool/draft")
        .unwrap();
    let repository = ImageRepository::new(pool);
    let now = Utc::now();
    let source = Image {
        id: "source".into(),
        name: "pool/windows".into(),
        kind: ImageKind::Master,
        os_type: OsType::Windows,
        size_gb: 20,
        path: "/dev/zvol/pool/windows".into(),
        format: ImageFormat::Raw,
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
    for image in [
        Image {
            id: "installed".into(),
            name: "installed".into(),
            kind: ImageKind::Snapshot,
            parent_id: Some("source".into()),
            ..source.clone()
        },
        Image {
            id: "draft".into(),
            name: "pool/draft".into(),
            path: "/dev/zvol/pool/draft".into(),
            status: "draft".into(),
            ..source.clone()
        },
    ] {
        repository.insert(&image).await.unwrap();
    }
    (ImageService::with_backend(repository, zfs.clone()), zfs)
}

async fn publish(images: &ImageService) -> Publication {
    images
        .publish_into_source("source", "installed", "pool/draft", "update")
        .await
        .unwrap()
}

#[tokio::test]
async fn adds_the_changes_as_a_snapshot_once() {
    let (images, zfs) = fixture(crate::test_support::migrated_memory_pool().await).await;
    images
        .ensure_publishable("source", "installed", "update")
        .await
        .unwrap();

    assert!(matches!(publish(&images).await, Publication::Added));
    assert!(matches!(publish(&images).await, Publication::Added));

    assert_eq!(zfs.receives.load(Ordering::SeqCst), 1);
    assert!(zfs.exists("pool/windows@installed").unwrap());
    assert!(zfs.exists("pool/windows@update").unwrap());
    let names: Vec<String> = images
        .snapshots("source")
        .await
        .unwrap()
        .into_iter()
        .map(|snapshot| snapshot.name)
        .collect();
    assert_eq!(names.iter().filter(|name| *name == "update").count(), 1);
}

#[tokio::test]
async fn refuses_without_changing_an_image_that_moved_on() {
    for case in ["newer snapshot", "name taken", "receive fails"] {
        let (images, zfs) = fixture(crate::test_support::migrated_memory_pool().await).await;
        match case {
            "newer snapshot" => zfs.create_snapshot("pool/windows", "later").unwrap(),
            "name taken" => zfs.create_snapshot("pool/windows", "update").unwrap(),
            _ => zfs.fail_receive.store(true, Ordering::SeqCst),
        }
        let before = zfs.identity("pool/windows@update");

        let outcome = publish(&images).await;

        assert!(matches!(outcome, Publication::Refused(_)), "{case}");
        assert_eq!(zfs.identity("pool/windows@update"), before, "{case}");
        assert!(!zfs.exists("pool/draft@update").unwrap(), "{case}");
        assert_eq!(images.snapshots("source").await.unwrap().len(), 1, "{case}");
    }
}

#[tokio::test]
async fn only_the_newest_snapshot_can_be_built_upon_under_a_free_name() {
    let (images, zfs) = fixture(crate::test_support::migrated_memory_pool().await).await;
    let refusal = |origin: &'static str, release: &'static str| {
        let images = images.clone();
        async move {
            let error = images
                .ensure_publishable("source", origin, release)
                .await
                .unwrap_err();
            format!("{error:#}")
        }
    };
    assert!(refusal("installed", "installed")
        .await
        .contains("already has a snapshot"));
    assert!(refusal("installed", "super-mine")
        .await
        .contains("not a valid snapshot name"));
    zfs.create_snapshot("pool/windows", "later").unwrap();
    assert!(refusal("installed", "update")
        .await
        .contains("only the newest snapshot"));
}
