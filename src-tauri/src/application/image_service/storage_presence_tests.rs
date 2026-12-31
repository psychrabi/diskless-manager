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
    imports: Arc<std::sync::Mutex<Vec<String>>>,
    log: Arc<std::sync::Mutex<Vec<String>>>,
    allow_destroy: bool,
}
impl ImageBackend for FakeStorage {
    fn validate_unmounted(&self, _: &str) -> Result<()> {
        Ok(())
    }

    fn clone_origin(&self, name: &str) -> Result<Option<String>> {
        if name == "pool/images/verify-private" && self.present.contains(name) {
            return Ok(Some("pool/images/origin@snapshot".into()));
        }
        Ok(Some("pool/origin@snapshot".to_owned()))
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
        self.log.lock().unwrap().push("rollback-prune".into());
        Ok(())
    }
    fn rollback_latest_snapshot(&self, _: &str, _: &str) -> Result<()> {
        self.log.lock().unwrap().push("rollback-latest".into());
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
    fn import_converted(&self, source: &Path, destination: &str, size_bytes: u64) -> Result<()> {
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
    let pool = crate::test_support::migrated_memory_pool().await;
    ImageService::with_backend(
        ImageRepository::new(pool),
        Arc::new(FakeStorage {
            present: present.iter().map(|name| name.to_string()).collect(),
            virtual_size,
            fail,
            fail_rollback: false,
            boot_probe: BootProbe::default(),
            snapshots: Vec::new(),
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
    let pool = crate::test_support::migrated_memory_pool().await;
    ImageService::with_backend(
        ImageRepository::new(pool),
        Arc::new(FakeStorage {
            present: present.iter().map(|name| name.to_string()).collect(),
            virtual_size: 50 * 1024 * 1024 * 1024,
            fail: false,
            fail_rollback: false,
            boot_probe: BootProbe::default(),
            snapshots: Vec::new(),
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
    let (edit, selection) = tokio::join!(service.update("id", request), service.set_default("id"));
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
async fn publish_draft_retry_on_an_already_ready_image_is_idempotent() {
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
    let published = service
        .publish_draft(&draft.id, "first".into())
        .await
        .unwrap();
    assert_eq!(published.status, "ready");
    let retry = service
        .publish_draft(&draft.id, "second".into())
        .await
        .unwrap();
    assert_eq!(retry.id, published.id);
    assert_eq!(retry.status, "ready");
    assert_eq!(
        retry.description.as_deref(),
        Some("first"),
        "a retry must not rewrite the published description"
    );
}

#[tokio::test]
async fn delete_published_cleanup_image_treats_a_missing_image_as_already_deleted() {
    let service = service(&[], false).await;
    service
        .delete_published_cleanup_image("session-missing", "image-missing", "draft")
        .await
        .unwrap();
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
async fn verification_reclaims_storage_created_before_the_catalog_write() {
    let service = service(
        &["pool/images/origin@snapshot", "pool/images/verify-private"],
        false,
    )
    .await;
    let draft = service
        .create_draft(CreateImageRequest {
            name: "origin".into(),
            os_type: "windows".into(),
            size_gb: 20,
            format: None,
            description: None,
        })
        .await
        .unwrap();
    let frozen = service
        .create_draft_snapshot(&draft.id, "snapshot")
        .await
        .unwrap();
    let candidate = service
        .create_verification_candidate(&draft.id, &frozen.name, "verify-private")
        .await
        .unwrap();
    let reloaded = service
        .create_verification_candidate(&draft.id, &frozen.name, "verify-private")
        .await
        .unwrap();
    assert_eq!(candidate.id, reloaded.id);
    assert_eq!(reloaded.source_snapshot.as_deref(), Some("snapshot"));
}

#[tokio::test]
async fn verify_rejects_a_zvol_whose_capacity_differs_from_image_metadata() {
    let service = service_with_virtual_size(&["pool/image"], false, 49 * 1024 * 1024 * 1024).await;
    service
        .repository
        .insert(&image("master", "pool/image", None))
        .await
        .unwrap();

    assert!(!service.verify("master").await.unwrap());

    let matching = service_with_virtual_size(&["pool/image"], false, 50 * 1024 * 1024 * 1024).await;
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
    assert!(health
        .checks
        .iter()
        .any(|check| { check.id == "efi-partition" && check.status == HealthCheckStatus::Pass }));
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
async fn listing_checks_identically_named_snapshots_against_their_own_parents() {
    let service = service(&["pool/first", "pool/second", "pool/second@stable"], false).await;
    for record in [
        image("first", "pool/first", None),
        image("second", "pool/second", None),
        image("first-stable", "stable", Some("first")),
        image("second-stable", "stable", Some("second")),
    ] {
        service.repository.insert(&record).await.unwrap();
    }
    let by_id: HashMap<_, _> = service
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|image| (image.id, image.status))
        .collect();
    assert_eq!(by_id["first-stable"], "missing");
    assert_eq!(by_id["second-stable"], "ready");
    assert_eq!(service.get("first-stable").await.unwrap().status, "ready");
}

#[tokio::test]
async fn snapshot_creation_rejects_an_existing_untracked_snapshot() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let service = service_with_log(&["pool/image", "pool/image@operator"], log.clone()).await;
    service
        .repository
        .insert(&image("master", "pool/image", None))
        .await
        .unwrap();
    assert!(service
        .create_snapshot("master", "operator")
        .await
        .unwrap_err()
        .to_string()
        .contains("already exists"));
    assert!(log.lock().unwrap().is_empty());
    assert!(service.snapshots("master").await.unwrap().is_empty());
}

async fn rollback_service(
    snapshots: &[&str],
) -> (ImageService, Arc<std::sync::Mutex<Vec<String>>>) {
    let mut service = service(&[], false).await;
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    service.backend = Arc::new(FakeStorage {
        present: HashSet::new(),
        virtual_size: 0,
        fail: false,
        fail_rollback: false,
        boot_probe: BootProbe::default(),
        snapshots: snapshots.iter().map(|name| (*name).to_owned()).collect(),
        imports: Arc::default(),
        allow_destroy: false,
        log: log.clone(),
    });
    (service, log)
}

#[tokio::test]
async fn rollback_requires_approval_before_pruning_newer_snapshots() {
    let (service, _) = rollback_service(&["old", "newer"]).await;
    let now = Utc::now();
    let mut master = image("master", "pool/image", None);
    master.created_at = now;
    let mut old = image("old", "old", Some("master"));
    old.created_at = now + chrono::Duration::minutes(1);
    let mut newer = image("newer", "newer", Some("master"));
    newer.created_at = now - chrono::Duration::minutes(1);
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
async fn rollback_to_latest_uses_the_non_pruning_command() {
    let (service, log) = rollback_service(&["old", "newer"]).await;
    let master = image("master", "pool/image", None);
    let old = image("old", "old", Some("master"));
    let newer = image("newer", "newer", Some("master"));
    for record in [&master, &old, &newer] {
        service.repository.insert(record).await.unwrap();
    }

    assert_eq!(
        service
            .rollback_snapshot("master", "newer", false, &[])
            .await
            .unwrap(),
        0
    );
    assert_eq!(*log.lock().unwrap(), ["rollback-latest"]);
    assert!(service.repository.get("old").await.unwrap().is_some());
}

#[tokio::test]
async fn rollback_rejects_a_stale_prune_approval() {
    let (service, _) = rollback_service(&["old", "newer"]).await;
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
    let (service, _) = rollback_service(&["old", "newer"]).await;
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
        snapshots: vec!["old".into(), "newer".into()],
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
    let (service, _) = rollback_service(&["stable"]).await;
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
    let (service, _) = rollback_service(&["old", "newer"]).await;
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
        snapshots: vec!["old".into(), "manual-backup".into()],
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
    let pool = crate::test_support::migrated_memory_pool().await;
    let service = ImageService::with_backend(
        ImageRepository::new(pool.clone()),
        Arc::new(FakeStorage {
            present: HashSet::new(),
            virtual_size: 0,
            fail: false,
            fail_rollback: false,
            boot_probe: BootProbe::default(),
            snapshots: Vec::new(),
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
    let pool = crate::test_support::migrated_memory_pool().await;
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
