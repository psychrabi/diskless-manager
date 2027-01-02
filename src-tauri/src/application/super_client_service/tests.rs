use super::*;
use crate::{
    core::image::{Image, ImageFormat, OsType},
    domain::client::{CreateClient, MacAddress, PxeMode},
    infrastructure::{
        image::{ImageBackend, ImageBackendInfo},
        iscsi::{IscsiLunBacking, IscsiLunState, IscsiTargetSpec, IscsiTargetState},
    },
    persistence::{
        repositories::{
            image::ImageRepository, InstallerMedia, InstallerMediaType, StructuralValidationState,
        },
        SuperSessionState,
    },
};
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

#[derive(Default)]
struct FakeImages {
    datasets: Mutex<HashSet<String>>,
    snapshots: Mutex<HashSet<String>>,
    origins: Mutex<HashMap<String, String>>,
    mounted: AtomicBool,
    rolled_back: Mutex<Vec<String>>,
    newer_snapshot: AtomicBool,
    fail_receive: AtomicBool,
    fail_create_snapshot: AtomicBool,
}

impl ImageBackend for FakeImages {
    fn validate_unmounted(&self, _: &str) -> Result<()> {
        if self.mounted.load(Ordering::SeqCst) {
            anyhow::bail!("injected mounted client volume")
        }
        Ok(())
    }
    fn settle_device_changes(&self, _volumes: &[&str]) -> Result<()> {
        Ok(())
    }
    fn clone_origin(&self, name: &str) -> Result<Option<String>> {
        Ok(self.origins.lock().unwrap().get(name).cloned())
    }
    fn exists(&self, name: &str) -> Result<bool> {
        Ok(self.datasets.lock().unwrap().contains(name)
            || self.snapshots.lock().unwrap().contains(name))
    }
    fn create_volume(&self, name: &str, _: u64) -> Result<()> {
        self.datasets.lock().unwrap().insert(name.to_owned());
        Ok(())
    }
    fn destroy(&self, name: &str) -> Result<()> {
        self.datasets.lock().unwrap().remove(name);
        self.origins.lock().unwrap().remove(name);
        Ok(())
    }
    fn rename(&self, old: &str, new: &str) -> Result<()> {
        let mut snapshots = self.snapshots.lock().unwrap();
        if snapshots.remove(old) {
            snapshots.insert(new.into());
        } else {
            let mut datasets = self.datasets.lock().unwrap();
            if datasets.remove(old) {
                datasets.insert(new.into());
            }
        }
        Ok(())
    }
    fn clone_image(&self, source: &str, destination: &str) -> Result<()> {
        self.datasets.lock().unwrap().insert(destination.into());
        self.origins
            .lock()
            .unwrap()
            .insert(destination.into(), source.into());
        Ok(())
    }
    fn create_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        if self.fail_create_snapshot.swap(false, Ordering::SeqCst) {
            anyhow::bail!("injected snapshot creation failure");
        }
        self.snapshots
            .lock()
            .unwrap()
            .insert(format!("{dataset}@{snapshot}"));
        Ok(())
    }
    fn adopt_clone_release(
        &self,
        origin: &str,
        source: &str,
        destination: &str,
        _: Option<&str>,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.fail_receive.swap(false, Ordering::SeqCst),
            "injected incremental receive failure"
        );
        let (working, _) = source.rsplit_once('@').unwrap();
        anyhow::ensure!(self.clone_origin(working)?.as_deref() == Some(origin));
        anyhow::ensure!(self.exists(source)? && self.exists(origin)?);
        anyhow::ensure!(self.snapshots.lock().unwrap().insert(destination.into()));
        Ok(())
    }
    fn destroy_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        self.snapshots
            .lock()
            .unwrap()
            .remove(&format!("{dataset}@{snapshot}"));
        Ok(())
    }
    fn rollback_snapshot(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    fn rollback_latest_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        let name = format!("{dataset}@{snapshot}");
        anyhow::ensure!(self.exists(&name)?, "checkpoint does not exist");
        anyhow::ensure!(
            !self.newer_snapshot.load(Ordering::SeqCst),
            "newer snapshot exists"
        );
        self.rolled_back.lock().unwrap().push(name);
        Ok(())
    }
    fn resize(&self, _: &str, _: u64) -> Result<()> {
        Ok(())
    }
    fn import_raw(&self, _: &Path, _: &str, _: u64) -> Result<()> {
        Ok(())
    }
    fn verify(&self, name: &str) -> Result<bool> {
        self.exists(name)
    }
    fn info(&self, _: &str) -> Result<ImageBackendInfo> {
        Ok(ImageBackendInfo {
            virtual_size: 50,
            actual_size: 50,
            format: ImageFormat::Raw,
            backing_file: None,
            snapshots: Vec::new(),
        })
    }
    fn set_os_type(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    fn image_parent(&self) -> Result<String> {
        Ok("pool/images".into())
    }
}

#[derive(Default)]
struct FakeIscsi {
    access_updates: Mutex<Vec<&'static str>>,
    target: Mutex<Option<IscsiTargetSpec>>,
    /// Backstores and their devices. As in LIO, they outlive their target.
    backstores: Mutex<HashMap<String, std::path::PathBuf>>,
    fail_create_once: AtomicBool,
    extra_after_create: AtomicBool,
    active_session: AtomicBool,
    require_target_for_session_lookup: AtomicBool,
    seen_lun_counts: Mutex<Vec<usize>>,
}
impl IscsiProvisioner for FakeIscsi {
    fn active_session_peer_ips(&self, target: &str, _: &str) -> Result<Vec<std::net::IpAddr>> {
        anyhow::ensure!(
            !self
                .require_target_for_session_lookup
                .load(Ordering::SeqCst)
                || self.target_exists(target)?,
            "named iSCSI ACL session state unavailable"
        );
        Ok(if self.active_session.load(Ordering::SeqCst) {
            vec!["192.0.2.99".parse().unwrap()]
        } else {
            vec![]
        })
    }
    fn create_target(&self, spec: &IscsiTargetSpec) -> Result<()> {
        if self.fail_create_once.swap(false, Ordering::SeqCst) {
            anyhow::bail!("injected target create failure");
        }
        {
            let mut backstores = self.backstores.lock().unwrap();
            for lun in &spec.luns {
                let device = backstores
                    .entry(lun.backstore.clone())
                    .or_insert_with(|| lun.block_device.clone());
                anyhow::ensure!(
                    *device == lun.block_device,
                    "existing iSCSI backstore '{}' has a different device or readonly state",
                    lun.backstore
                );
            }
        }
        self.seen_lun_counts.lock().unwrap().push(spec.luns.len());
        let mut created = spec.clone();
        if self.extra_after_create.swap(false, Ordering::SeqCst) {
            let mut extra = created.luns[1].clone();
            extra.lun = 2;
            extra.backstore = "stale_game_lun".into();
            created.luns.push(extra);
        }
        *self.target.lock().unwrap() = Some(created);
        Ok(())
    }
    fn create_target_transaction(
        &self,
        spec: &IscsiTargetSpec,
    ) -> Result<crate::infrastructure::iscsi::IscsiProvisionResult> {
        let mut created = crate::infrastructure::iscsi::IscsiProvisionResult::new();
        created.target_created = self.target.lock().unwrap().is_none();
        self.create_target(spec)?;
        Ok(created)
    }
    fn ensure_initiator_acl(&self, _: &IscsiTargetSpec) -> Result<()> {
        self.access_updates.lock().unwrap().push("acl");
        Ok(())
    }
    fn remove_target(&self, _: &str) -> Result<()> {
        *self.target.lock().unwrap() = None;
        Ok(())
    }
    fn remove_target_with_backstores(&self, _: &str, owned: &[String]) -> Result<()> {
        self.backstores
            .lock()
            .unwrap()
            .retain(|name, _| !owned.contains(name));
        *self.target.lock().unwrap() = None;
        Ok(())
    }
    fn target_exists(&self, _: &str) -> Result<bool> {
        Ok(self.target.lock().unwrap().is_some())
    }
    fn set_chap_auth(&self, _: &str, _: Option<&ChapCredentials>) -> Result<()> {
        self.access_updates.lock().unwrap().push("chap");
        Ok(())
    }
    fn list_target_luns(&self, _: &str) -> Result<Vec<IscsiLunState>> {
        Ok(self
            .target
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| {
                s.luns
                    .iter()
                    .map(|l| IscsiLunState {
                        lun: l.lun,
                        backstore: l.backstore.clone(),
                        exists: true,
                        backstore_exists: true,
                        block_device_matches: true,
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
    fn inspect_target(&self, spec: &IscsiTargetSpec) -> Result<IscsiTargetState> {
        let ready = self.target.lock().unwrap().as_ref().is_some_and(|current| {
            spec.luns.iter().all(|wanted| {
                current
                    .luns
                    .iter()
                    .any(|actual| actual.lun == wanted.lun && actual.backstore == wanted.backstore)
            })
        });
        Ok(IscsiTargetState::from_luns(
            spec.target_iqn.clone(),
            ready,
            spec.luns
                .iter()
                .map(|lun| IscsiLunState {
                    lun: lun.lun,
                    backstore: lun.backstore.clone(),
                    exists: ready,
                    backstore_exists: ready,
                    block_device_matches: ready,
                })
                .collect(),
            ready,
        ))
    }
    fn verify_named_file_lun_mappings(&self, spec: &IscsiTargetSpec) -> Result<()> {
        if spec
            .luns
            .iter()
            .any(|lun| lun.backing == IscsiLunBacking::File)
        {
            anyhow::ensure!(
                spec.initiator_iqn.is_some(),
                "named file LUN mapping is missing"
            );
            let target = self.target.lock().unwrap();
            let actual = target.as_ref().context("target missing")?;
            anyhow::ensure!(
                actual.initiator_iqn == spec.initiator_iqn,
                "named file LUN mapping is missing"
            );
        }
        Ok(())
    }
    fn reconcile(&self, spec: &IscsiTargetSpec) -> Result<()> {
        self.create_target(spec)
    }
}

async fn fixture() -> (
    SuperClientService,
    ClientRepository,
    SuperSessionRepository,
    Arc<FakeImages>,
    Arc<FakeIscsi>,
    Client,
    tempfile::TempDir,
) {
    let pool = crate::test_support::migrated_memory_pool().await;
    let clients = ClientRepository::new(pool.clone());
    let media = InstallerMediaRepository::new(pool.clone());
    let sessions = SuperSessionRepository::new(pool.clone());
    let images_backend = Arc::new(FakeImages::default());
    images_backend
        .datasets
        .lock()
        .unwrap()
        .insert("pool/master".into());
    images_backend
        .datasets
        .lock()
        .unwrap()
        .insert("pool/client-writeback".into());
    images_backend
        .origins
        .lock()
        .unwrap()
        .insert("pool/client-writeback".into(), "pool/master@v1".into());
    images_backend
        .snapshots
        .lock()
        .unwrap()
        .insert("pool/master@v1".into());
    let image_repo = ImageRepository::new(pool.clone());
    let images = ImageService::with_backend(image_repo.clone(), images_backend.clone());
    let master = Image {
        id: "master-id".into(),
        name: "pool/master".into(),
        kind: ImageKind::Master,
        os_type: OsType::Linux,
        size_gb: 50,
        path: PathBuf::from("/dev/zvol/pool/master"),
        format: ImageFormat::Raw,
        status: "ready".into(),
        description: None,
        parent_id: None,
        source_snapshot: None,
        checksum: None,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    image_repo.insert(&master).await.unwrap();
    let snapshot = Image {
        id: "snap-id".into(),
        name: "v1".into(),
        kind: ImageKind::Snapshot,
        os_type: OsType::Linux,
        size_gb: 50,
        path: PathBuf::from("/dev/zvol/pool/master"),
        format: ImageFormat::Raw,
        status: "ready".into(),
        description: None,
        parent_id: Some(master.id.clone()),
        source_snapshot: None,
        checksum: None,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    image_repo.insert(&snapshot).await.unwrap();
    let working = Image {
        id: "working-id".into(),
        name: "pool/super-working-session1".into(),
        kind: ImageKind::Clone,
        os_type: OsType::Linux,
        size_gb: 50,
        path: PathBuf::from("/dev/zvol/pool/super-working-session1"),
        format: ImageFormat::Raw,
        status: "ready".into(),
        description: None,
        parent_id: Some(master.id.clone()),
        source_snapshot: Some("v1".into()),
        checksum: None,
        is_default: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    image_repo.insert(&working).await.unwrap();
    images_backend
        .datasets
        .lock()
        .unwrap()
        .insert(working.name.clone());
    images_backend
        .origins
        .lock()
        .unwrap()
        .insert(working.name.clone(), "pool/master@v1".into());
    let mut client = Client::create(CreateClient {
        installer_media_id: None,
        enabled: None,
        name: "client-a".into(),
        mac: "02:00:00:00:00:01".into(),
        ip: "192.0.2.1".into(),
        master: "pool/master".into(),
        snapshot: Some("pool/master@v1".into()),
        block_store: Some("block_client_a".into()),
        block_device: Some("/dev/zvol/pool/client-writeback".into()),
        target_iqn: Some("iqn.test:client-a".into()),
        pxe_mode: PxeMode::default(),
        keep_writeback: true,
        use_game_disk: false,
        game_disks: vec![],
        chap_enabled: false,
    })
    .unwrap();
    client.status = ClientStatus::Offline;
    client.writeback = Some("pool/client-writeback".into());
    clients.insert(&client).await.unwrap();
    let now = Utc::now();
    let media_root = tempfile::tempdir().unwrap();
    let media_dir = media_root.path().join("installer-media");
    tokio::fs::create_dir_all(&media_dir).await.unwrap();
    let iso_bytes = b"synthetic installer media";
    let media_path = media_dir.join("media-1.iso");
    tokio::fs::write(&media_path, iso_bytes).await.unwrap();
    let iso = InstallerMedia {
        id: "media-1".into(),
        display_name: "Installer ISO".into(),
        media_type: InstallerMediaType::WindowsIso,
        managed_path: media_path,
        byte_size: iso_bytes.len() as u64,
        checksum: format!("{:x}", Sha256::digest(iso_bytes)),
        validation_state: StructuralValidationState::Valid,
        is_default: true,
        created_at: now,
        updated_at: now,
    };
    media.insert(&iso).await.unwrap();
    let iscsi = Arc::new(FakeIscsi::default());
    *iscsi.target.lock().unwrap() = Some(IscsiTargetSpec::new(
        "iqn.test:client-a",
        "block_client_a",
        "/dev/zvol/pool/client-writeback",
        0,
    ));
    let storage = Arc::new(
        StorageService::new(images_backend.clone(), iscsi.clone()).with_test_game_masters(vec![
            crate::application::storage_service::GameMaster {
                dataset: "pool/game-games".into(),
                disk_type: "game".into(),
                size_bytes: Some(50 * 1024 * 1024 * 1024),
            },
        ]),
    );
    let media_service =
        InstallerMediaService::new(media_root.path(), 1_000_000, media, sessions.clone());
    let runtime_config = RuntimeConfig::default();
    crate::config::set_config(
        &runtime_config,
        &crate::types::AppConfig {
            settings: serde_json::json!({"zpool_name": "pool"}),
            ..crate::types::AppConfig::default()
        },
    );
    let mut settings = Settings::default();
    settings.http.root_dir = media_root.path().to_string_lossy().into_owned();
    let service = SuperClientService::new(SuperClientServiceDeps {
        clients: clients.clone(),
        media: InstallerMediaRepository::new(pool),
        sessions: sessions.clone(),
        images,
        storage,
        iscsi: iscsi.clone(),
        config: runtime_config,
        settings,
        media_service,
        mutation_locks: ClientMutationLocks::default(),
    });
    (
        service,
        clients,
        sessions,
        images_backend,
        iscsi,
        client,
        media_root,
    )
}

#[test]
fn working_clone_paths_are_normalized_and_confined_to_the_source_dataset_parent() {
    assert_eq!(
        super::session_working_clone_path("pool/images/windows", "super-session-1").unwrap(),
        (
            "pool/images/super-session-1".into(),
            "super-session-1".into()
        )
    );
    assert!(
        super::session_working_clone_path("pool/images/windows", "pool/other/super-session-1")
            .is_err()
    );
}

fn active_session(client: &Client, state: SuperSessionState) -> SuperSession {
    let now = Utc::now();
    SuperSession {
        id: "session-1".into(),
        client_id: client.id.to_string(),
        prior_image_id: "master-id".into(),
        prior_snapshot: client.snapshot.clone(),
        working_origin_snapshot: Some("pool/master@v1".into()),
        working_clone: "pool/super-working-session1".into(),
        installer_media_id: Some("media-1".into()),
        verification_only: false,
        state,
        resume_state: None,
        created_at: now,
        updated_at: now,
    }
}

fn restarted_service(service: &SuperClientService) -> SuperClientService {
    SuperClientService::new(SuperClientServiceDeps {
        clients: service.clients.clone(),
        media: service.media.clone(),
        sessions: service.sessions.clone(),
        images: service.images.clone(),
        storage: service.storage.clone(),
        iscsi: service.iscsi.clone(),
        config: service.config.clone(),
        settings: service.settings.clone(),
        media_service: service.media_service.clone(),
        mutation_locks: service.mutation_locks.clone(),
    })
}

#[tokio::test]
async fn entry_refuses_to_replace_a_client_target_with_unowned_luns() {
    let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
    let mut existing = iscsi.target.lock().unwrap().clone().unwrap();
    existing
        .luns
        .push(crate::infrastructure::iscsi::IscsiLunSpec::new(
            1,
            "foreign_backstore",
            "/dev/zvol/foreign-volume",
        ));
    *iscsi.target.lock().unwrap() = Some(existing.clone());

    let result = service.enter(client.id.as_str(), true, true).await;

    assert!(result.is_err());
    assert_eq!(*iscsi.target.lock().unwrap(), Some(existing));
    assert!(iscsi.seen_lun_counts.lock().unwrap().is_empty());
    assert!(sessions
        .get_for_client(client.id.as_str())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn entry_refuses_storage_identifiers_shared_with_another_client() {
    let (service, clients, sessions, _, iscsi, client, _media_root) = fixture().await;
    let other = Client::create(CreateClient {
        installer_media_id: None,
        enabled: None,
        name: "client-b".into(),
        mac: "02:00:00:00:00:02".into(),
        ip: "192.0.2.2".into(),
        master: "pool/master".into(),
        snapshot: Some("pool/master@v1".into()),
        block_store: Some(client.block_store.clone().unwrap()),
        block_device: Some("/dev/zvol/pool/other-writeback".into()),
        target_iqn: client.target_iqn.clone(),
        pxe_mode: PxeMode::default(),
        keep_writeback: true,
        use_game_disk: false,
        game_disks: vec![],
        chap_enabled: false,
    })
    .unwrap();
    clients.insert(&other).await.unwrap();
    let target_before = iscsi.target.lock().unwrap().clone();

    let result = service.enter(client.id.as_str(), true, true).await;

    assert!(result.is_err());
    assert_eq!(*iscsi.target.lock().unwrap(), target_before);
    assert!(iscsi.seen_lun_counts.lock().unwrap().is_empty());
    assert!(sessions
        .get_for_client(client.id.as_str())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn completed_session_keeps_custom_menu_across_restart() {
    let (service, clients, _, _, _, client, media_root) = fixture().await;
    let relative = crate::infrastructure::pxe::client_mac_script_path(client.mac.as_str());
    let menu = media_root.path().join(relative);
    tokio::fs::create_dir_all(menu.parent().unwrap())
        .await
        .unwrap();
    let original = "#!ipxe\necho diagnostic recovery menu\n";
    tokio::fs::write(&menu, original).await.unwrap();

    service.enter(client.id.as_str(), true, true).await.unwrap();
    assert_eq!(tokio::fs::read_to_string(&menu).await.unwrap(), original);
    service
        .finish_locked(client.id.as_str(), false, None)
        .await
        .unwrap();
    restarted_service(&service)
        .recover_incomplete()
        .await
        .unwrap();

    assert_eq!(tokio::fs::read_to_string(&menu).await.unwrap(), original);
    assert!(clients
        .boot_menu_backup(client.id.as_str())
        .await
        .unwrap()
        .is_none());
}

#[test]
fn completed_session_cannot_resume_storage_mutation() {
    assert!(!SuperSessionState::Completed.allows(SuperSessionState::Active));
    assert!(SuperSessionState::Active.allows(SuperSessionState::Saving));
}

#[tokio::test]
async fn verification_session_requires_explicit_confirmation_before_storage_changes() {
    let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;

    assert!(service
        .enter(client.id.as_str(), true, false)
        .await
        .is_err());
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
    assert_eq!(
        iscsi.seen_lun_counts.lock().unwrap().len(),
        0,
        "unconfirmed verification must not create a target"
    );
}

#[tokio::test]
async fn legacy_exit_failure_is_recovered_after_service_restart() {
    let (service, clients, sessions, _disks, iscsi, mut client, _media_root) = fixture().await;
    client.mode = BootMode::Super;
    client.snapshot = None;
    client.writeback = None;
    clients.update(&client).await.unwrap();
    *iscsi.target.lock().unwrap() = Some(IscsiTargetSpec::new(
        "iqn.test:client-a",
        "block_client_a",
        "/dev/zvol/pool/master",
        0,
    ));
    iscsi.fail_create_once.store(true, Ordering::SeqCst);

    assert!(service
        .exit_legacy(client.id.as_str(), "pool/master@v1")
        .await
        .is_err());
    let recovery_state: String =
        sqlx::query_scalar("SELECT state FROM legacy_super_exits WHERE client_id = ?")
            .bind(client.id.as_str())
            .fetch_one(sessions.pool())
            .await
            .unwrap();
    assert_eq!(recovery_state, "recovery_required");

    restarted_service(&service)
        .recover_incomplete()
        .await
        .unwrap();
    let recovered = clients.find_by_id(&client.id).await.unwrap().unwrap();
    assert_eq!(recovered.mode, BootMode::Normal);
    assert_eq!(recovered.snapshot.as_deref(), Some("pool/master@v1"));
    let assigned_dataset = service.normal_spec(&recovered).await.unwrap().dataset;
    assert_eq!(
        recovered.writeback.as_deref(),
        Some(assigned_dataset.as_str())
    );
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM legacy_super_exits")
        .fetch_one(sessions.pool())
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn legacy_exit_accepts_ready_saved_status_when_client_is_offline() {
    let (service, clients, _sessions, _disks, iscsi, mut client, _media_root) = fixture().await;
    client.mode = BootMode::Super;
    client.snapshot = None;
    client.writeback = None;
    client.status = ClientStatus::Ready;
    clients.update(&client).await.unwrap();
    *iscsi.target.lock().unwrap() = Some(IscsiTargetSpec::new(
        "iqn.test:client-a",
        "block_client_a",
        "/dev/zvol/pool/master",
        0,
    ));

    let exited = service
        .exit_legacy(client.id.as_str(), "pool/master@v1")
        .await
        .expect("offline Ready client should be allowed to exit legacy Super mode");

    assert_eq!(exited.mode, BootMode::Normal);
    assert_eq!(exited.snapshot.as_deref(), Some("pool/master@v1"));
}

#[tokio::test]
async fn legacy_exit_recovery_repairs_a_missing_target_after_assignment_commit() {
    let (service, clients, sessions, _disks, iscsi, client, _media_root) = fixture().await;
    *iscsi.target.lock().unwrap() = None;
    sqlx::query("INSERT INTO legacy_super_exits(client_id, prior_master, prior_snapshot, selected_snapshot, state, created_at, updated_at) VALUES (?, ?, ?, ?, 'pending', ?, ?)")
        .bind(client.id.as_str())
        .bind(&client.master)
        .bind(&client.snapshot)
        .bind("pool/master@v1")
        .bind(Utc::now().to_rfc3339())
        .bind(Utc::now().to_rfc3339())
        .execute(sessions.pool())
        .await
        .unwrap();

    service.recover_incomplete().await.unwrap();

    let state = service
        .storage
        .reconcile_client_storage(&service.normal_spec(&client).await.unwrap())
        .unwrap();
    assert!(state.zfs_present && state.iscsi_present);
    assert!(iscsi.target.lock().unwrap().is_some());
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM legacy_super_exits")
        .fetch_one(sessions.pool())
        .await
        .unwrap();
    assert_eq!(remaining, 0);
    assert_eq!(
        clients.find_by_id(&client.id).await.unwrap().unwrap().mode,
        BootMode::Normal
    );
}

#[tokio::test]
async fn legacy_exit_refuses_active_session_and_pending_storage_recovery_before_journaling() {
    let (service, clients, sessions, disks, iscsi, mut client, _media_root) = fixture().await;
    client.mode = BootMode::Super;
    client.snapshot = None;
    client.writeback = None;
    clients.update(&client).await.unwrap();
    *iscsi.target.lock().unwrap() = Some(IscsiTargetSpec::new(
        "iqn.test:client-a",
        "block_client_a",
        "/dev/zvol/pool/master",
        0,
    ));
    iscsi.active_session.store(true, Ordering::SeqCst);

    assert!(service
        .exit_legacy(client.id.as_str(), "pool/master@v1")
        .await
        .unwrap_err()
        .to_string()
        .contains("active iSCSI"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM legacy_super_exits")
            .fetch_one(sessions.pool())
            .await
            .unwrap(),
        0
    );
    assert!(disks.exists("pool/client-writeback").unwrap());
    assert!(iscsi.target.lock().unwrap().is_some());

    iscsi.active_session.store(false, Ordering::SeqCst);
    sqlx::query(
        "INSERT INTO client_offline_resets(client_id, fingerprint, operation) VALUES (?, '', '{}')",
    )
    .bind(client.id.as_str())
    .execute(sessions.pool())
    .await
    .unwrap();
    assert!(service
        .exit_legacy(client.id.as_str(), "pool/master@v1")
        .await
        .unwrap_err()
        .to_string()
        .contains("storage recovery is pending"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM legacy_super_exits")
            .fetch_one(sessions.pool())
            .await
            .unwrap(),
        0
    );
    assert!(disks.exists("pool/client-writeback").unwrap());
    assert!(iscsi.target.lock().unwrap().is_some());
}

#[tokio::test]
async fn preparing_recovery_checks_for_active_iscsi_before_reusing_storage() {
    let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
    iscsi.active_session.store(true, Ordering::SeqCst);
    sessions
        .insert(&active_session(&client, SuperSessionState::Preparing))
        .await
        .unwrap();

    let error = service.recover_incomplete().await.unwrap_err().to_string();
    assert!(error.contains("active iSCSI session"), "{error}");
    let recovery = sessions
        .get_for_client(client.id.as_str())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovery.state, SuperSessionState::RecoveryRequired);
}

#[tokio::test]
async fn preparing_recovery_reuses_existing_working_clone_by_dataset_name() {
    let (service, _, sessions, backend, iscsi, client, _media_root) = fixture().await;
    let mut session = active_session(&client, SuperSessionState::Preparing);
    session.working_clone = "super-working-session1".into();
    sessions.insert(&session).await.unwrap();
    assert!(service
        .images
        .get_optional("pool/super-working-session1")
        .await
        .unwrap()
        .is_some());
    assert!(backend
        .datasets
        .lock()
        .unwrap()
        .contains("pool/super-working-session1"));

    service.recover_incomplete().await.unwrap();

    let recovered = sessions
        .get_for_client(client.id.as_str())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.state, SuperSessionState::Active);
    assert_eq!(recovered.working_clone, "pool/super-working-session1");
    let target = iscsi.target.lock().unwrap().clone().unwrap();
    assert_eq!(target.luns.len(), 2);
    assert!(target.luns[0].backstore.contains("super-working-session1"));
}

#[tokio::test]
async fn preparing_recovery_checks_prior_volume_is_unmounted() {
    let (service, _, sessions, backend, _, client, _media_root) = fixture().await;
    backend.mounted.store(true, Ordering::SeqCst);
    sessions
        .insert(&active_session(&client, SuperSessionState::Preparing))
        .await
        .unwrap();

    let error = service.recover_incomplete().await.unwrap_err().to_string();
    assert!(
        error.contains("assigned client storage must be unmounted"),
        "{error}"
    );
}

#[tokio::test]
async fn preparing_recovery_refuses_to_replace_a_target_with_unowned_luns() {
    let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
    let mut target = iscsi.target.lock().unwrap().clone().unwrap();
    target
        .luns
        .push(crate::infrastructure::iscsi::IscsiLunSpec::new(
            1,
            "foreign_backstore",
            "/dev/zvol/foreign-volume",
        ));
    *iscsi.target.lock().unwrap() = Some(target.clone());
    sessions
        .insert(&active_session(&client, SuperSessionState::Preparing))
        .await
        .unwrap();

    let error = service.recover_incomplete().await.unwrap_err().to_string();

    assert!(
        error.contains("unexpected or missing LUN mappings"),
        "{error}"
    );
    assert_eq!(*iscsi.target.lock().unwrap(), Some(target));
    assert!(iscsi.seen_lun_counts.lock().unwrap().is_empty());
    assert_eq!(
        sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap()
            .state,
        SuperSessionState::RecoveryRequired
    );
}

#[tokio::test]
async fn preparing_recovery_refuses_storage_shared_with_another_client() {
    let (service, clients, sessions, _, iscsi, client, _media_root) = fixture().await;
    let other = Client::create(CreateClient {
        installer_media_id: None,
        enabled: None,
        name: "client-b".into(),
        mac: "02:00:00:00:00:02".into(),
        ip: "192.0.2.2".into(),
        master: "pool/master".into(),
        snapshot: Some("pool/master@v1".into()),
        block_store: client.block_store.clone(),
        block_device: Some("/dev/zvol/pool/other-writeback".into()),
        target_iqn: client.target_iqn.clone(),
        pxe_mode: PxeMode::default(),
        keep_writeback: true,
        use_game_disk: false,
        game_disks: vec![],
        chap_enabled: false,
    })
    .unwrap();
    clients.insert(&other).await.unwrap();
    let target = iscsi.target.lock().unwrap().clone();
    sessions
        .insert(&active_session(&client, SuperSessionState::Preparing))
        .await
        .unwrap();

    let error = service.recover_incomplete().await.unwrap_err().to_string();

    assert!(error.contains("shared with another client"), "{error}");
    assert_eq!(*iscsi.target.lock().unwrap(), target);
    assert!(iscsi.seen_lun_counts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn preparing_recovery_replaces_its_own_partial_super_target() {
    let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
    let session = active_session(&client, SuperSessionState::Preparing);
    let mut spec = service.normal_spec(&client).await.unwrap();
    spec.dataset = session.working_clone.clone();
    spec.source = StorageSource::ExistingVolume(session.working_clone.clone());
    spec.backstore = StorageService::super_session_working_backstore(&session.working_clone);
    spec.use_game_disk = false;
    spec.game_disks.clear();
    let media = service.media.get("media-1").await.unwrap().unwrap();
    let mut partial =
        StorageService::build_super_session_iscsi_spec(&spec, Some(media.managed_path)).unwrap();
    partial.luns.pop();
    *iscsi.target.lock().unwrap() = Some(partial);
    sessions.insert(&session).await.unwrap();

    service.recover_incomplete().await.unwrap();

    assert_eq!(
        sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap()
            .state,
        SuperSessionState::Active
    );
    assert_eq!(iscsi.target.lock().unwrap().as_ref().unwrap().luns.len(), 2);
    assert_eq!(iscsi.seen_lun_counts.lock().unwrap().as_slice(), &[2]);
}

#[tokio::test]
async fn disabled_completed_client_stays_denied_until_reenabled() {
    let (service, clients, _, _, _, client, media_root) = fixture().await;
    let menu = media_root
        .path()
        .join(crate::infrastructure::pxe::client_mac_script_path(
            client.mac.as_str(),
        ));
    tokio::fs::create_dir_all(menu.parent().unwrap())
        .await
        .unwrap();
    let original = "#!ipxe\necho original client menu\n";
    tokio::fs::write(&menu, original).await.unwrap();

    service.enter(client.id.as_str(), true, true).await.unwrap();
    service
        .finish_locked(client.id.as_str(), false, None)
        .await
        .unwrap();
    let mut disabled = clients.find_by_id(&client.id).await.unwrap().unwrap();
    disabled.enabled = false;
    clients.update(&disabled).await.unwrap();
    service
        .restore_custom_menu_backup(client.id.as_str())
        .await
        .unwrap();

    assert_eq!(tokio::fs::read_to_string(&menu).await.unwrap(), original);
    assert!(clients
        .boot_menu_backup(client.id.as_str())
        .await
        .unwrap()
        .is_none());

    disabled.enabled = true;
    clients.update(&disabled).await.unwrap();
    service
        .restore_custom_menu_backup(client.id.as_str())
        .await
        .unwrap();

    assert_eq!(tokio::fs::read_to_string(menu).await.unwrap(), original);
    assert!(clients
        .boot_menu_backup(client.id.as_str())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn normal_entry_does_not_require_a_boot_verification_record() {
    let (service, clients, sessions, _, iscsi, client, media_root) = fixture().await;

    let menu = media_root
        .path()
        .join(crate::infrastructure::pxe::client_mac_script_path(
            &client.mac.to_string(),
        ));
    tokio::fs::create_dir_all(menu.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(
        &menu,
        crate::infrastructure::pxe::render_client_script(
            &client.name,
            client.target_iqn.as_deref().unwrap(),
            80,
        ),
    )
    .await
    .unwrap();

    let normal_menu = tokio::fs::read_to_string(&menu).await.unwrap();
    let session = service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    let updated = clients.find_by_id(&client.id).await.unwrap().unwrap();
    let target = iscsi.target.lock().unwrap().clone().unwrap();
    assert_eq!(session.state, SuperSessionState::Active);
    assert_eq!(
        session.working_clone,
        format!("pool/super-work-{}", session.id.replace('-', ""))
    );
    assert_eq!(tokio::fs::read_to_string(&menu).await.unwrap(), normal_menu);
    assert_eq!(updated.mode, BootMode::Super);
    assert!(session.installer_media_id.is_none());
    assert_eq!(target.luns.len(), 1);
    assert_eq!(target.luns[0].lun, 0);
    assert_eq!(
        target.luns[0].block_device,
        PathBuf::from(format!("/dev/zvol/{}", session.working_clone))
    );
    assert_eq!(
        target.luns[0].backstore,
        format!("super_super-work-{}", session.id.replace('-', ""))
    );
    assert!(session.isolated_base().is_some());
    assert_eq!(
        sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap()
            .state,
        SuperSessionState::Active
    );

    // The shared dispatcher reads the active Super-session state per boot.
    tokio::fs::write(
        &menu,
        crate::infrastructure::pxe::render_client_script(
            &client.name,
            client.target_iqn.as_deref().unwrap(),
            80,
        ),
    )
    .await
    .unwrap();
    service
        .restore_custom_menu_backup(client.id.as_str())
        .await
        .unwrap();
    assert_eq!(tokio::fs::read_to_string(&menu).await.unwrap(), normal_menu);

    // Disabling a client during an active session must fail closed.
    let mut disabled = updated;
    disabled.enabled = false;
    clients.update(&disabled).await.unwrap();
    service
        .restore_custom_menu_backup(client.id.as_str())
        .await
        .unwrap();
    assert_eq!(tokio::fs::read_to_string(menu).await.unwrap(), normal_menu);
}

#[tokio::test]
async fn writable_session_exports_an_uncataloged_clone_and_discard_leaves_master_alone() {
    let (service, _, sessions, backend, iscsi, client, _root) = fixture().await;
    let image_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM images")
        .fetch_one(sessions.pool())
        .await
        .unwrap();
    let session = service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    let working = &session.working_clone;
    let origin = session.working_origin_snapshot.as_deref().unwrap();
    assert_eq!(
        backend.clone_origin(working).unwrap().as_deref(),
        Some(origin)
    );
    assert_eq!(
        iscsi.target.lock().unwrap().as_ref().unwrap().luns[0].block_device,
        PathBuf::from(format!("/dev/zvol/{working}"))
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM images")
            .fetch_one(sessions.pool())
            .await
            .unwrap(),
        image_count
    );

    service.discard(client.id.as_str()).await.unwrap();
    assert!(!backend.exists(working).unwrap());
    assert!(!backend.exists(origin).unwrap());
    assert!(backend.exists("pool/master@v1").unwrap());
    assert!(backend.rolled_back.lock().unwrap().is_empty());
}

#[tokio::test]
async fn non_persistent_client_can_enter_super_after_offline_cleanup() {
    let (service, clients, _, backend, iscsi, mut client, _root) = fixture().await;
    client.keep_writeback = false;
    clients.update(&client).await.unwrap();
    iscsi
        .remove_target(client.target_iqn.as_deref().unwrap())
        .unwrap();
    backend
        .destroy(client.writeback.as_deref().unwrap())
        .unwrap();
    iscsi
        .require_target_for_session_lookup
        .store(true, Ordering::SeqCst);

    let session = service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    assert_eq!(session.state, SuperSessionState::Active);
    assert_eq!(
        session.working_origin_snapshot,
        Some(format!(
            "pool/master@super-base-{}",
            session.id.replace('-', "")
        ))
    );
    assert!(!backend
        .exists(client.writeback.as_deref().unwrap())
        .unwrap());
}

#[tokio::test]
async fn offline_provisioning_and_ready_clients_can_enter_and_discard_super() {
    for status in [ClientStatus::Provisioning, ClientStatus::Ready] {
        let (service, clients, sessions, _, iscsi, mut client, _root) = fixture().await;
        client.status = status;
        clients.update(&client).await.unwrap();

        iscsi.active_session.store(true, Ordering::SeqCst);
        let error = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("active iSCSI session"));
        iscsi.active_session.store(false, Ordering::SeqCst);

        sqlx::query("INSERT INTO client_offline_resets(client_id, fingerprint, operation) VALUES (?, '', '{}')")
            .bind(client.id.as_str())
            .execute(sessions.pool())
            .await
            .unwrap();
        let error = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("storage recovery is pending"));
        sqlx::query("DELETE FROM client_offline_resets WHERE client_id = ?")
            .bind(client.id.as_str())
            .execute(sessions.pool())
            .await
            .unwrap();

        let session = service
            .enter(client.id.as_str(), false, false)
            .await
            .unwrap();
        assert_eq!(session.state, SuperSessionState::Active);
        service.discard(client.id.as_str()).await.unwrap();
        let updated = clients.find_by_id(&client.id).await.unwrap().unwrap();
        assert_eq!(updated.mode, BootMode::Normal);
    }
}

#[tokio::test]
async fn winpe_handoff_detaches_and_restores_the_same_super_disk() {
    let (mut service, _, _, backend, iscsi, client, _root) = fixture().await;
    service.volume_safety = Some(volume_guard(false));
    let session = service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    service.detach_for_winpe(&session).await.unwrap();
    assert!(iscsi.target.lock().unwrap().is_none());
    assert!(backend.exists(&session.working_clone).unwrap());

    service
        .resume_after_winpe(client.id.as_str(), &session.id)
        .await
        .unwrap();
    let target = iscsi.target.lock().unwrap();
    assert_eq!(
        target.as_ref().unwrap().luns[0].block_device,
        PathBuf::from(format!("/dev/zvol/{}", session.working_clone))
    );
}

#[tokio::test]
async fn isolated_save_publishes_release_then_removes_working_storage() {
    let (service, clients, _, backend, iscsi, mut client, _root) = fixture().await;
    client.snapshot = None;
    client.writeback = None;
    client.block_device = Some("/dev/zvol/pool/master".into());
    clients.update(&client).await.unwrap();

    let session = service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    let (master, checkpoint) = session.isolated_base().unwrap();
    let original = format!("{master}@{checkpoint}");
    assert!(backend.exists(&original).unwrap());
    assert!(service
        .images
        .create_snapshot("master-id", "during-super")
        .await
        .is_err());

    assert!(backend.exists(&session.working_clone).unwrap());
    assert_eq!(
        iscsi.target.lock().unwrap().as_ref().unwrap().luns[0].block_device,
        PathBuf::from(format!("/dev/zvol/{}", session.working_clone))
    );
    assert!(service.save(client.id.as_str(), None).await.is_err());
    service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .unwrap();

    assert!(!backend.exists(&session.working_clone).unwrap());
    assert!(backend.exists("pool/master@v1").unwrap());
    assert!(backend.exists("pool/master@release-2").unwrap());
    assert!(!backend.exists(&original).unwrap());
    assert!(backend.rolled_back.lock().unwrap().is_empty());
    assert_eq!(
        backend
            .origins
            .lock()
            .unwrap()
            .get("pool/CLIENT-A-disk")
            .cloned(),
        Some("pool/master@release-2".into())
    );

    let updated = clients.find_by_id(&client.id).await.unwrap().unwrap();
    assert_eq!(updated.master, "pool/master");
    assert_eq!(updated.snapshot.as_deref(), Some("pool/master@release-2"));
    assert_eq!(updated.writeback.as_deref(), Some("pool/CLIENT-A-disk"));
    assert_eq!(updated.mode, BootMode::Normal);
    let snapshots = service.images.snapshots("master-id").await.unwrap();
    assert!(snapshots
        .iter()
        .any(|snapshot| snapshot.name == "release-2"));
}

#[tokio::test]
async fn super_save_preserves_an_existing_writeback_from_the_previous_snapshot() {
    let (service, clients, _, backend, iscsi, mut client, _root) = fixture().await;
    let dataset = "pool/CLIENT-A-disk";
    backend.clone_image("pool/master@v1", dataset).unwrap();
    client.writeback = Some(dataset.into());
    client.block_device = Some(format!("/dev/zvol/{dataset}"));
    clients.update(&client).await.unwrap();
    // An offline client can have its writeback on disk with no target.
    service
        .iscsi
        .remove_target(client.target_iqn.as_deref().unwrap())
        .unwrap();
    let session = service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    iscsi.fail_create_once.store(true, Ordering::SeqCst);
    assert!(service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .is_err());
    service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .unwrap();

    let saved = clients.find_by_id(&client.id).await.unwrap().unwrap();
    assert_eq!(saved.master, client.master);
    assert_eq!(saved.snapshot.as_deref(), Some("pool/master@release-2"));
    assert_ne!(saved.writeback.as_deref(), Some(dataset));
    assert!(service
        .images
        .get_optional(saved.writeback.as_deref().unwrap())
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        backend.clone_origin(dataset).unwrap().as_deref(),
        Some("pool/master@v1")
    );
    assert_eq!(
        backend
            .clone_origin(saved.writeback.as_deref().unwrap())
            .unwrap()
            .as_deref(),
        saved.snapshot.as_deref()
    );
    assert!(!backend.exists(&session.working_clone).unwrap());
}

/// Entering Super removes the client's target but LIO keeps the backstore of its
/// persistent disk. The release writeback must not collide with it.
#[tokio::test]
async fn super_save_replaces_the_backstore_left_by_an_exported_persistent_disk() {
    let (service, clients, sessions, backend, iscsi, mut client, _root) = fixture().await;
    let dataset = "pool/CLIENT-A-disk";
    backend.clone_image("pool/master@v1", dataset).unwrap();
    client.writeback = Some(dataset.into());
    client.block_device = Some(format!("/dev/zvol/{dataset}"));
    clients.update(&client).await.unwrap();
    let old = service.normal_spec(&client).await.unwrap();
    // Export the disk for real; the fixture only pretends a target exists.
    service.iscsi.remove_target(&old.target_iqn).unwrap();
    service
        .storage
        .ensure_client_storage_for_boot(&old)
        .unwrap();
    assert_eq!(
        iscsi.backstores.lock().unwrap().get(&old.backstore),
        Some(&old.block_device())
    );
    service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();

    service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .unwrap();

    let saved = clients.find_by_id(&client.id).await.unwrap().unwrap();
    let writeback = saved.writeback.as_deref().unwrap();
    assert_ne!(writeback, dataset);
    assert!(backend.exists(dataset).unwrap());
    assert_eq!(
        iscsi.backstores.lock().unwrap().get(&old.backstore),
        Some(&std::path::PathBuf::from(format!("/dev/zvol/{writeback}")))
    );
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
}

/// Creating a target sets its ACL and CHAP; repeating that slows every cold boot.
/// A target that already existed must still get the current ones.
#[tokio::test]
async fn boot_updates_access_only_on_a_target_that_already_existed() {
    let (service, _, _, _, iscsi, client, _root) = fixture().await;
    let spec = service.normal_spec(&client).await.unwrap();
    service.iscsi.remove_target(&spec.target_iqn).unwrap();
    iscsi.access_updates.lock().unwrap().clear();

    let ensure = || service.storage.ensure_client_storage_for_boot(&spec);
    ensure().unwrap();
    assert!(iscsi.access_updates.lock().unwrap().is_empty());
    assert_eq!(
        iscsi.target.lock().unwrap().as_ref().unwrap().chap,
        spec.chap
    );

    ensure().unwrap();
    assert_eq!(*iscsi.access_updates.lock().unwrap(), ["acl", "chap"]);
}

#[tokio::test]
async fn windows_snapshot_supplies_two_isolated_normal_boot_disks() {
    let (service, clients, sessions, backend, first_target, first, _root) = fixture().await;
    sqlx::query("UPDATE images SET os_type = 'windows' WHERE id IN ('master-id', 'snap-id')")
        .execute(sessions.pool())
        .await
        .unwrap();
    let mut second = first.clone();
    second.id = ClientId::new();
    second.name = "client-b".into();
    second.mac = MacAddress::parse("02:00:00:00:00:02").unwrap();
    second.ip = "192.0.2.2".parse().unwrap();
    second.target_iqn = Some("iqn.test:client-b".into());
    second.block_store = Some("block_client_b".into());
    second.writeback = Some("pool/CLIENT-B-disk".into());
    second.block_device = Some("/dev/zvol/pool/CLIENT-B-disk".into());
    clients.insert(&second).await.unwrap();

    let first_spec = crate::core::reconciliation::storage_spec_for_client(
        &service.config,
        &service.storage,
        sessions.pool(),
        &first,
    )
    .await
    .unwrap()
    .unwrap();
    let second_spec = crate::core::reconciliation::storage_spec_for_client(
        &service.config,
        &service.storage,
        sessions.pool(),
        &second,
    )
    .await
    .unwrap()
    .unwrap();
    let second_target = Arc::new(FakeIscsi::default());
    let second_storage = StorageService::new(backend.clone(), second_target.clone());
    service
        .storage
        .ensure_client_storage_for_boot(&first_spec)
        .unwrap();
    second_storage
        .ensure_client_storage_for_boot(&second_spec)
        .unwrap();

    let first = first_target.target.lock().unwrap().clone().unwrap();
    let second = second_target.target.lock().unwrap().clone().unwrap();
    assert_ne!(first.target_iqn, second.target_iqn);
    assert_ne!(first.luns[0].backstore, second.luns[0].backstore);
    assert_ne!(first.luns[0].block_device, second.luns[0].block_device);
    for spec in [first_spec, second_spec] {
        assert_eq!(
            backend.clone_origin(&spec.dataset).unwrap().as_deref(),
            Some("pool/master@v1")
        );
    }
}

#[tokio::test]
async fn preparing_recovery_reuses_a_checkpoint_created_before_target_publication() {
    let (service, _, sessions, backend, iscsi, client, _root) = fixture().await;
    let mut session = active_session(&client, SuperSessionState::Preparing);
    session.installer_media_id = None;
    let checkpoint = format!("pre-super-{}", session.id.replace('-', ""));
    session.working_origin_snapshot = Some(format!("pool/master@{checkpoint}"));
    sessions.insert(&session).await.unwrap();
    backend.create_snapshot("pool/master", &checkpoint).unwrap();
    iscsi
        .remove_target(client.target_iqn.as_deref().unwrap())
        .unwrap();
    // A second create would fail just as it does on ZFS when the name exists.
    backend.fail_create_snapshot.store(true, Ordering::SeqCst);
    service.recover_incomplete().await.unwrap();
    assert_eq!(
        sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap()
            .state,
        SuperSessionState::Active
    );
    assert!(backend
        .exists(&format!("pool/master@{checkpoint}"))
        .unwrap());
}

#[tokio::test]
async fn isolated_save_keeps_overlay_when_incremental_receive_fails() {
    let (service, clients, _, backend, _, mut client, _root) = fixture().await;
    client.snapshot = None;
    client.writeback = None;
    client.block_device = Some("/dev/zvol/pool/master".into());
    clients.update(&client).await.unwrap();

    let session = service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    let checkpoint = session.working_origin_snapshot.unwrap();
    backend.fail_receive.store(true, Ordering::SeqCst);

    assert!(service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .is_err());

    // Retain the unpublished changes and base for a retry.
    assert!(backend.exists(&session.working_clone).unwrap());
    assert!(backend.exists(&checkpoint).unwrap());
    assert!(!backend.exists("pool/master@release-2").unwrap());

    service.save(client.id.as_str(), None).await.unwrap();
    assert!(backend.exists("pool/master@release-2").unwrap());
    assert!(!backend.exists(&checkpoint).unwrap());
    let updated = clients.find_by_id(&client.id).await.unwrap().unwrap();
    assert_eq!(updated.snapshot.as_deref(), Some("pool/master@release-2"));
}

#[tokio::test]
async fn legacy_direct_discard_retains_checkpoint_when_rollback_is_unsafe() {
    let (service, clients, sessions, backend, _, client, _root) = fixture().await;
    let mut session = active_session(&client, SuperSessionState::Preparing);
    session.installer_media_id = None;
    session.working_origin_snapshot = Some(format!(
        "pool/master@pre-super-{}",
        session.id.replace('-', "")
    ));
    sessions.insert(&session).await.unwrap();
    service.recover_incomplete().await.unwrap();
    let checkpoint = session.working_origin_snapshot.unwrap();

    backend.newer_snapshot.store(true, Ordering::SeqCst);
    assert!(service.discard(client.id.as_str()).await.is_err());
    assert!(backend.exists(&checkpoint).unwrap());
    assert!(backend.rolled_back.lock().unwrap().is_empty());

    backend.newer_snapshot.store(false, Ordering::SeqCst);
    restarted_service(&service)
        .discard(client.id.as_str())
        .await
        .unwrap();
    assert!(!backend.exists(&checkpoint).unwrap());
    assert_eq!(*backend.rolled_back.lock().unwrap(), [checkpoint]);
    assert_eq!(
        clients.find_by_id(&client.id).await.unwrap().unwrap().mode,
        BootMode::Normal
    );
}

#[tokio::test]
async fn isolated_super_reserves_master_but_allows_snapshot_assignments() {
    let (service, clients, _, _, _, mut client, _root) = fixture().await;
    client.snapshot = None;
    client.writeback = None;
    client.block_device = Some("/dev/zvol/pool/master".into());
    clients.update(&client).await.unwrap();
    let mut other = client.clone();
    other.id = ClientId::new();
    other.name = "client-b".into();
    other.mac = MacAddress::parse("02:00:00:00:00:02").unwrap();
    other.ip = "192.0.2.2".parse().unwrap();
    other.target_iqn = Some("iqn.test:client-b".into());
    other.block_store = Some("block_client_b".into());
    clients.insert(&other).await.unwrap();
    let error = service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap_err();
    assert!(error.is::<crate::persistence::repositories::installer_media::SuperMasterShared>());
    other.snapshot = Some("pool/master@v1".into());
    clients.update(&other).await.unwrap();
    service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    clients.update(&other).await.unwrap();
    other.snapshot = None;
    assert!(clients.update(&other).await.is_err());
    service.discard(client.id.as_str()).await.unwrap();
    clients.update(&other).await.unwrap();
}

#[tokio::test]
async fn image_reservation_blocks_other_clients_until_completion() {
    let (_, clients, sessions, _, _, client, _root) = fixture().await;
    let mut other = client.clone();
    other.id = ClientId::new();
    other.name = "client-b".into();
    other.mac = MacAddress::parse("02:00:00:00:00:02").unwrap();
    other.ip = "192.0.2.2".parse().unwrap();
    other.target_iqn = Some("iqn.test:client-b".into());
    clients.insert(&other).await.unwrap();

    let first = active_session(&client, SuperSessionState::Preparing);
    let mut second = active_session(&other, SuperSessionState::Preparing);
    second.id = "session2".into();
    second.working_clone = "pool/super-working-session2".into();
    second.prior_snapshot = Some("pool/master@v2".into());
    second.working_origin_snapshot = second.prior_snapshot.clone();
    let (first_result, second_result) =
        tokio::join!(sessions.insert(&first), sessions.insert(&second));
    let first_reserved = first_result.is_ok();
    assert_ne!(first_reserved, second_result.is_ok());
    let (winner, loser, conflict) = if first_reserved {
        (&first, &second, second_result.unwrap_err())
    } else {
        (&second, &first, first_result.unwrap_err())
    };
    assert!(conflict.is::<crate::persistence::repositories::installer_media::SuperImageReserved>());
    assert!(sessions
        .transition_state(
            &winner.id,
            SuperSessionState::Preparing,
            SuperSessionState::Completed
        )
        .await
        .unwrap());
    sessions.insert(loser).await.unwrap();
}

#[tokio::test]
async fn normal_entry_does_not_require_installer_media() {
    let (service, _, _, _, iscsi, client, _media_root) = fixture().await;
    sqlx::query("UPDATE installer_media SET is_default = 0")
        .execute(service.sessions.pool())
        .await
        .unwrap();

    let session = service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();

    assert!(session.installer_media_id.is_none());
    let target = iscsi.target.lock().unwrap().clone().unwrap();
    assert_eq!(target.luns.len(), 1);
    assert_eq!(target.luns[0].lun, 0);
}

#[tokio::test]
async fn clone_only_active_session_is_left_in_place_on_recovery() {
    let (service, clients, sessions, _, iscsi, mut client, _media_root) = fixture().await;
    client.mode = BootMode::Super;
    client.status = ClientStatus::Online;
    clients.update(&client).await.unwrap();
    let mut session = active_session(&client, SuperSessionState::Active);
    session.installer_media_id = None;
    let mut spec = service.normal_spec(&client).await.unwrap();
    spec.dataset = session.working_clone.clone();
    spec.source = StorageSource::ExistingVolume(session.working_clone.clone());
    spec.backstore = StorageService::super_session_working_backstore(&session.working_clone);
    spec.use_game_disk = false;
    spec.game_disks.clear();
    *iscsi.target.lock().unwrap() =
        Some(StorageService::build_super_session_iscsi_spec(&spec, None).unwrap());
    iscsi.active_session.store(true, Ordering::SeqCst);
    sessions.insert(&session).await.unwrap();

    service.recover_incomplete().await.unwrap();

    assert_eq!(iscsi.seen_lun_counts.lock().unwrap().len(), 0);
    assert_eq!(
        sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap()
            .state,
        SuperSessionState::Active
    );
    assert_eq!(iscsi.target.lock().unwrap().as_ref().unwrap().luns.len(), 1);
}

#[tokio::test]
async fn active_recovery_rejects_installer_lun_on_clone_only_session() {
    let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
    let mut session = active_session(&client, SuperSessionState::Active);
    session.installer_media_id = None;
    let mut spec = service.normal_spec(&client).await.unwrap();
    spec.dataset = session.working_clone.clone();
    spec.source = StorageSource::ExistingVolume(session.working_clone.clone());
    spec.backstore = StorageService::super_session_working_backstore(&session.working_clone);
    spec.use_game_disk = false;
    spec.game_disks.clear();
    let media = service.media.get("media-1").await.unwrap().unwrap();
    *iscsi.target.lock().unwrap() = Some(
        StorageService::build_super_session_iscsi_spec(&spec, Some(media.managed_path)).unwrap(),
    );
    sessions.insert(&session).await.unwrap();

    let error = service.recover_incomplete().await.unwrap_err();
    assert!(
        format!("{error:#}").contains("exactly the expected LUNs"),
        "{error:#}"
    );
}

#[tokio::test]
async fn clone_only_discard_restores_assignment_without_installer_cleanup() {
    let (service, clients, sessions, backend, iscsi, client, _media_root) = fixture().await;
    backend
        .datasets
        .lock()
        .unwrap()
        .insert("pool/super-working-session1".into());
    let mut session = active_session(&client, SuperSessionState::Active);
    session.installer_media_id = None;
    sessions.insert(&session).await.unwrap();

    service.discard(client.id.as_str()).await.unwrap();

    let restored = clients.find_by_id(&client.id).await.unwrap().unwrap();
    assert_eq!(restored.master, client.master);
    assert_eq!(restored.snapshot, client.snapshot);
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
    let target = iscsi.target.lock().unwrap().clone().unwrap();
    assert_eq!(target.luns.len(), 1);
    let normal = service.normal_spec(&restored).await.unwrap();
    assert_eq!(target.luns[0].backstore, normal.backstore);
    assert_eq!(
        sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap()
            .installer_media_id,
        None
    );
}

#[tokio::test]
async fn entry_rejects_media_integrity_mismatch_before_persisting_session() {
    let (service, _, sessions, _, iscsi, client, media_root) = fixture().await;
    tokio::fs::write(
        media_root.path().join("installer-media/media-1.iso"),
        b"changed media",
    )
    .await
    .unwrap();

    assert!(service.enter(client.id.as_str(), true, true).await.is_err());
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
    assert_eq!(iscsi.seen_lun_counts.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn healthy_active_session_with_live_client_is_left_in_place_on_recovery() {
    let (service, clients, sessions, _, iscsi, mut client, _media_root) = fixture().await;
    client.status = ClientStatus::Online;
    clients.update(&client).await.unwrap();
    let mut spec = service.normal_spec(&client).await.unwrap();
    spec.dataset = "pool/super-working-session1".into();
    spec.source = StorageSource::ExistingVolume(spec.dataset.clone());
    spec.backstore = StorageService::super_session_working_backstore(&spec.dataset);
    spec.use_game_disk = false;
    spec.game_disks.clear();
    let media = service.media.get("media-1").await.unwrap().unwrap();
    *iscsi.target.lock().unwrap() = Some(
        StorageService::build_super_session_iscsi_spec(&spec, Some(media.managed_path)).unwrap(),
    );
    iscsi.active_session.store(true, Ordering::SeqCst);
    sessions
        .insert(&active_session(&client, SuperSessionState::Active))
        .await
        .unwrap();

    service.recover_incomplete().await.unwrap();
    assert_eq!(iscsi.seen_lun_counts.lock().unwrap().len(), 0);
    assert_eq!(
        sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap()
            .state,
        SuperSessionState::Active
    );
}

#[tokio::test]
async fn active_recovery_rejects_extra_target_luns() {
    let (service, _, sessions, _, iscsi, client, _media_root) = fixture().await;
    let mut spec = service.normal_spec(&client).await.unwrap();
    spec.dataset = "pool/super-working-session1".into();
    spec.source = StorageSource::ExistingVolume(spec.dataset.clone());
    spec.backstore = StorageService::super_session_working_backstore(&spec.dataset);
    spec.use_game_disk = false;
    spec.game_disks.clear();
    let media = service.media.get("media-1").await.unwrap().unwrap();
    let mut target =
        StorageService::build_super_session_iscsi_spec(&spec, Some(media.managed_path)).unwrap();
    let mut extra = target.luns[1].clone();
    extra.lun = 2;
    extra.backstore = "stale_game_lun".into();
    target.luns.push(extra);
    *iscsi.target.lock().unwrap() = Some(target);
    sessions
        .insert(&active_session(&client, SuperSessionState::Active))
        .await
        .unwrap();

    let result = service.recover_incomplete().await;
    assert!(
        result.is_err(),
        "active target with an extra LUN was accepted"
    );
}

#[tokio::test]
async fn boot_verification_rejects_missing_named_file_lun_mapping() {
    let (service, clients, sessions, _, iscsi, mut client, _media_root) = fixture().await;
    client.mode = BootMode::Super;
    clients.update(&client).await.unwrap();
    let media = service.media.get("media-1").await.unwrap().unwrap();
    let mut session = active_session(&client, SuperSessionState::Active);
    session.verification_only = true;
    sessions.insert(&session).await.unwrap();

    let mut spec = service.normal_spec(&client).await.unwrap();
    spec.dataset = session.working_clone.clone();
    spec.source = StorageSource::ExistingVolume(session.working_clone.clone());
    spec.backstore = StorageService::super_session_working_backstore(&session.working_clone);
    spec.use_game_disk = false;
    spec.game_disks.clear();
    let mut target =
        StorageService::build_super_session_iscsi_spec(&spec, Some(media.managed_path.clone()))
            .unwrap();
    target.initiator_iqn = None;
    *iscsi.target.lock().unwrap() = Some(target);

    assert!(
        service
            .verify_boot_verification_target(&client, &session, &media)
            .await
            .is_err(),
        "verification must reject a missing named ACL mapping"
    );
}

#[tokio::test]
async fn entry_rejects_extra_lun_after_target_creation_before_activation() {
    let (service, clients, sessions, _, iscsi, client, _media_root) = fixture().await;
    iscsi.extra_after_create.store(true, Ordering::SeqCst);

    let error = service
        .enter(client.id.as_str(), true, true)
        .await
        .unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("exactly the expected LUNs"), "{error}");
    assert_eq!(
        clients.find_by_id(&client.id).await.unwrap().unwrap().mode,
        BootMode::Normal
    );
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
}

#[tokio::test]
async fn failed_entry_removes_only_its_generated_origin_snapshot() {
    let (service, clients, sessions, _, iscsi, mut client, _media_root) = fixture().await;
    client.snapshot = None;
    client.writeback = None;
    clients.update(&client).await.unwrap();
    iscsi.fail_create_once.store(true, Ordering::SeqCst);

    let error = service
        .enter(client.id.as_str(), true, true)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("activation failed"), "{error:#}");
    let session = sessions
        .get_for_client(client.id.as_str())
        .await
        .unwrap()
        .unwrap();
    // The failed entry removed the session-generated origin snapshot and
    // dropped the session's working-origin reference.
    let snapshot_name = format!("super-origin-{}", session.id.replace('-', ""));
    assert!(!service
        .images
        .snapshots(&session.prior_image_id)
        .await
        .unwrap()
        .iter()
        .any(|snapshot| snapshot.name == snapshot_name));
}

#[tokio::test]
async fn discard_removes_generated_origin_snapshot() {
    let (service, clients, _, _, _, mut client, _media_root) = fixture().await;
    client.snapshot = None;
    client.writeback = None;
    clients.update(&client).await.unwrap();

    let session = service.enter(client.id.as_str(), true, true).await.unwrap();
    let snapshot_name = session
        .working_origin_snapshot
        .as_deref()
        .unwrap()
        .split_once('@')
        .unwrap()
        .1
        .to_owned();
    assert!(service
        .images
        .snapshots(&session.prior_image_id)
        .await
        .unwrap()
        .iter()
        .any(|snapshot| snapshot.name == snapshot_name));

    service.discard(client.id.as_str()).await.unwrap();
    assert!(!service
        .images
        .snapshots(&session.prior_image_id)
        .await
        .unwrap()
        .iter()
        .any(|snapshot| snapshot.name == snapshot_name));
}

pub(super) struct FakeVolumeSafety {
    fail: bool,
    calls: Mutex<Vec<String>>,
}
impl FakeVolumeSafety {
    pub(super) fn check(&self, candidate: &str) -> Result<()> {
        self.calls.lock().unwrap().push(candidate.to_owned());
        anyhow::ensure!(!self.fail, "injected offline verification failure");
        Ok(())
    }
}

#[tokio::test]
async fn super_refuses_identity_and_unfinished_installation_owners() {
    let (service, _, sessions, _, _, client, _root) = fixture().await;
    sqlx::query("INSERT INTO installation_sessions(id,client_id,kind,recipe,media_checksum,prior_master,target_iqn,source_ip,firmware,token,state,created_at,updated_at) VALUES ('install',?,'manual','interactive','synthetic','pool/master','iqn.test:install','192.0.2.1','bios','synthetic','failed','now','now')")
        .bind(client.id.as_str()).execute(sessions.pool()).await.unwrap();
    let error = service
        .enter(client.id.as_str(), true, true)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("unfinished installation"));
    assert!(service
        .finish_locked(client.id.as_str(), true, None)
        .await
        .is_err());
    let pending = active_session(&client, SuperSessionState::Saving);
    assert!(service.recover_one(pending).await.is_err());
    sqlx::query("UPDATE installation_sessions SET state = 'completed', closed_at = 'now'")
        .execute(sessions.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO client_identity_caches(client_id,id,profile_key,source_revision,dataset,snapshot,replacement,state,created_at,updated_at) VALUES (?,'cache','profile','pool/master@v1','pool/cache','pool/cache@identity','pool/replacement','ready','now','now')")
        .bind(client.id.as_str()).execute(sessions.pool()).await.unwrap();
    let error = service
        .enter(client.id.as_str(), true, true)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("identity cache"));
    assert!(service
        .finish_locked(client.id.as_str(), false, None)
        .await
        .is_err());
}

fn volume_guard(fail: bool) -> Arc<FakeVolumeSafety> {
    Arc::new(FakeVolumeSafety {
        fail,
        calls: Mutex::new(Vec::new()),
    })
}

#[tokio::test]
async fn unsafe_windows_disk_is_not_published_and_the_session_stays_open() {
    let (mut service, clients, sessions, backend, iscsi, client, _root) = fixture().await;
    sqlx::query("UPDATE images SET os_type = 'windows' WHERE id = 'master-id'")
        .execute(sessions.pool())
        .await
        .unwrap();
    let session = service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    let state = || async {
        sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap()
            .state
    };
    service.volume_safety = Some(volume_guard(true));

    let error = service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .unwrap_err();

    assert!(format!("{error:#}").contains("injected offline verification failure"));
    assert_eq!(state().await, SuperSessionState::Active);
    assert!(!backend.exists("pool/master@release-2").unwrap());
    assert!(backend.exists(&session.working_clone).unwrap());
    // The client can boot the working disk again to shut Windows down.
    assert_eq!(
        iscsi.target.lock().unwrap().as_ref().unwrap().luns[0].block_device,
        PathBuf::from(format!("/dev/zvol/{}", session.working_clone))
    );
    let unchanged = clients.find_by_id(&client.id).await.unwrap().unwrap();
    assert_eq!(unchanged.snapshot, client.snapshot);

    // Once checked, a failed publication is retried without checking again.
    let passing = volume_guard(false);
    service.volume_safety = Some(passing.clone());
    backend.fail_receive.store(true, Ordering::SeqCst);
    assert!(service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .is_err());
    assert_eq!(
        passing.calls.lock().unwrap().as_slice(),
        std::slice::from_ref(&session.working_clone)
    );
    service.volume_safety = Some(volume_guard(true));
    service.save(client.id.as_str(), None).await.unwrap();
    assert!(backend.exists("pool/master@release-2").unwrap());
}

#[tokio::test]
async fn refused_windows_save_can_still_be_discarded() {
    let (mut service, _, sessions, _, _, client, _root) = fixture().await;
    sqlx::query("UPDATE images SET os_type = 'windows' WHERE id = 'master-id'")
        .execute(sessions.pool())
        .await
        .unwrap();
    service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    service.volume_safety = Some(volume_guard(true));
    assert!(service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .is_err());
    service.discard(client.id.as_str()).await.unwrap();
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
}

async fn save_non_persistent_client(origin: Option<&str>) -> (Client, Arc<FakeImages>) {
    let (service, clients, _, backend, _, mut client, _root) = fixture().await;
    client.keep_writeback = false;
    clients.update(&client).await.unwrap();
    service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    match origin {
        Some(origin) => backend
            .origins
            .lock()
            .unwrap()
            .insert("pool/client-writeback".into(), origin.into()),
        None => backend
            .origins
            .lock()
            .unwrap()
            .remove("pool/client-writeback"),
    };
    service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .unwrap();
    let saved = clients.find_by_id(&client.id).await.unwrap().unwrap();
    assert_ne!(saved.writeback.as_deref(), Some("pool/client-writeback"));
    (saved, backend)
}

#[tokio::test]
async fn save_removes_the_disk_a_non_persistent_client_no_longer_uses() {
    let (saved, backend) = save_non_persistent_client(Some("pool/master@v1")).await;
    assert!(!backend.exists("pool/client-writeback").unwrap());
    assert!(backend.exists(saved.writeback.as_deref().unwrap()).unwrap());
}

#[tokio::test]
async fn save_keeps_a_disk_that_is_not_a_clone_of_the_saved_image() {
    for origin in [None, Some("pool/other@v1")] {
        let (_, backend) = save_non_persistent_client(origin).await;
        assert!(backend.exists("pool/client-writeback").unwrap());
    }
}

#[tokio::test]
async fn session_from_an_older_version_can_only_be_discarded() {
    let (service, _, sessions, backend, _, client, _root) = fixture().await;
    backend
        .datasets
        .lock()
        .unwrap()
        .insert("pool/super-working-session1".into());
    sessions
        .insert(&active_session(&client, SuperSessionState::Active))
        .await
        .unwrap();

    let error = service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .unwrap_err();

    assert!(format!("{error:#}").contains("older version"));
    service.discard(client.id.as_str()).await.unwrap();
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
}

#[tokio::test]
async fn save_keeps_the_image_and_only_reassigns_its_client() {
    let (service, clients, sessions, _, iscsi, client, media_root) = fixture().await;
    let mut other = client.clone();
    other.id = ClientId::new();
    other.name = "client-b".into();
    other.mac = MacAddress::parse("02:00:00:00:00:02").unwrap();
    other.ip = "192.0.2.2".parse().unwrap();
    other.target_iqn = Some("iqn.test:client-b".into());
    other.block_store = Some("block_client_b".into());
    other.block_device = Some("/dev/zvol/pool/client-b".into());
    other.writeback = Some("pool/client-b".into());
    clients.insert(&other).await.unwrap();
    service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    let menu = media_root
        .path()
        .join(crate::infrastructure::pxe::client_mac_script_path(
            &client.mac.to_string(),
        ));
    tokio::fs::create_dir_all(menu.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(
        &menu,
        crate::infrastructure::pxe::render_super_boot_denied(),
    )
    .await
    .unwrap();

    service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .unwrap();

    let retained = tokio::fs::read_to_string(menu).await.unwrap();
    assert!(retained.contains("Super-session boot denied"));
    let updated = clients.find_by_id(&client.id).await.unwrap().unwrap();
    let unchanged = clients.find_by_id(&other.id).await.unwrap().unwrap();
    assert_eq!(updated.master, client.master);
    assert_eq!(updated.snapshot.as_deref(), Some("pool/master@release-2"));
    let expected_device = format!("/dev/zvol/{}", updated.writeback.as_deref().unwrap());
    assert_eq!(updated.block_device, Some(expected_device));
    assert_eq!(unchanged.snapshot, other.snapshot);
    assert_eq!(unchanged.writeback, other.writeback);
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
    assert_eq!(iscsi.seen_lun_counts.lock().unwrap().last(), Some(&1));
}

#[tokio::test]
async fn migration_repairs_block_devices_left_by_older_super_saves() {
    let (_, clients, sessions, _, _, client, _root) = fixture().await;
    let mut stale = client.clone();
    stale.master = "pool/super-revision-session1".into();
    stale.snapshot = Some("pool/super-revision-session1@published-session1".into());
    stale.writeback = Some("pool/super-session1".into());
    stale.block_store = Some("super_saved_session1".into());
    stale.block_device = Some("/dev/zvol/stale".into());
    clients.update(&stale).await.unwrap();
    sessions
        .insert(&active_session(&client, SuperSessionState::Active))
        .await
        .unwrap();
    sqlx::query("UPDATE super_sessions SET state = 'completed'")
        .execute(sessions.pool())
        .await
        .unwrap();

    sqlx::raw_sql(include_str!(
        "../../../migrations/0038_repair_super_save_block_device.sql"
    ))
    .execute(sessions.pool())
    .await
    .unwrap();

    let repaired = clients.find_by_id(&client.id).await.unwrap().unwrap();
    assert_eq!(
        repaired.block_device.as_deref(),
        Some("/dev/zvol/pool/super-session1")
    );
}

#[tokio::test]
async fn deleting_an_old_super_revision_removes_only_its_internal_save_snapshot() {
    let (service, clients, sessions, backend, _, client, _root) = fixture().await;
    let name = "pool/super-revision-session1";
    let now = Utc::now();
    let revision = Image {
        id: "revision-id".into(),
        name: name.into(),
        kind: ImageKind::Master,
        os_type: OsType::Linux,
        size_gb: 50,
        path: PathBuf::from(format!("/dev/zvol/{name}")),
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
    ImageRepository::new(sessions.pool().clone())
        .insert(&revision)
        .await
        .unwrap();
    backend.datasets.lock().unwrap().insert(name.into());
    backend.destroy("pool/super-working-session1").unwrap();
    backend
        .create_snapshot(name, "super-save-session1")
        .unwrap();
    let internal = format!("{name}@super-save-session1");
    // The completed session that left the snapshot behind proves it is internal.
    sessions
        .insert(&active_session(&client, SuperSessionState::Active))
        .await
        .unwrap();
    sqlx::query("UPDATE super_sessions SET state = 'completed'")
        .execute(sessions.pool())
        .await
        .unwrap();
    let mut assigned = client.clone();
    assigned.master = name.into();
    clients.update(&assigned).await.unwrap();

    let error = service.images.delete(&revision.id).await.unwrap_err();
    assert!(format!("{error:#}").contains("while clients are assigned"));
    assert!(backend.exists(&internal).unwrap());

    clients.update(&client).await.unwrap();
    service.images.delete(&revision.id).await.unwrap();
    assert!(!backend.exists(&internal).unwrap());
    assert!(!backend.exists(name).unwrap());
}

#[tokio::test]
async fn discard_restores_prior_assignment_and_isolates_another_client() {
    let (service, clients, sessions, backend, iscsi, client, _media_root) = fixture().await;
    let mut other = client.clone();
    other.id = ClientId::new();
    other.name = "client-b".into();
    other.mac = MacAddress::parse("02:00:00:00:00:02").unwrap();
    other.ip = "192.0.2.2".parse().unwrap();
    other.target_iqn = Some("iqn.test:client-b".into());
    clients.insert(&other).await.unwrap();
    let mut diverged = client.clone();
    diverged.master = "pool/changed-during-session".into();
    diverged.snapshot = Some("pool/changed-during-session@later".into());
    clients.update(&diverged).await.unwrap();
    clients
        .set_game_selection(&client.id, &["pool/game-games".into()])
        .await
        .unwrap();
    let game_clone = crate::application::storage_service::game_clone_dataset(
        client.id.as_str(),
        "pool/game-games",
    );
    backend
        .datasets
        .lock()
        .unwrap()
        .insert("pool/super-working-session1".into());
    backend.datasets.lock().unwrap().insert(game_clone.clone());
    sessions
        .insert(&active_session(&client, SuperSessionState::Active))
        .await
        .unwrap();
    service.discard(client.id.as_str()).await.unwrap();
    let restored = clients.find_by_id(&client.id).await.unwrap().unwrap();
    let unchanged = clients.find_by_id(&other.id).await.unwrap().unwrap();
    assert_eq!(restored.master, client.master);
    assert_eq!(restored.snapshot, client.snapshot);
    assert_eq!(restored.writeback, client.writeback);
    assert!(service
        .images
        .snapshots("master-id")
        .await
        .unwrap()
        .iter()
        .any(|snapshot| snapshot.name == "v1"));
    assert_eq!(unchanged.master, other.master);
    assert_eq!(unchanged.writeback, other.writeback);
    assert_eq!(iscsi.seen_lun_counts.lock().unwrap().last(), Some(&1));
    assert!(!restored.use_game_disk);
    assert_eq!(
        clients.game_selection(&client.id).await.unwrap(),
        vec!["pool/game-games"]
    );
    assert!(backend.datasets.lock().unwrap().contains(&game_clone));
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
}

#[tokio::test]
async fn discard_restores_selected_game_lun_when_game_disk_is_enabled() {
    let (service, clients, sessions, backend, iscsi, mut client, media_root) = fixture().await;
    client.use_game_disk = true;
    clients.update(&client).await.unwrap();
    clients
        .set_game_selection(&client.id, &["pool/game-games".into()])
        .await
        .unwrap();
    backend
        .datasets
        .lock()
        .unwrap()
        .insert("pool/super-working-session1".into());
    sessions
        .insert(&active_session(&client, SuperSessionState::Active))
        .await
        .unwrap();
    let menu = media_root
        .path()
        .join(crate::infrastructure::pxe::client_mac_script_path(
            &client.mac.to_string(),
        ));
    tokio::fs::create_dir_all(menu.parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(
        &menu,
        crate::infrastructure::pxe::render_super_boot_denied(),
    )
    .await
    .unwrap();

    service.discard(client.id.as_str()).await.unwrap();
    let retained = tokio::fs::read_to_string(menu).await.unwrap();
    assert!(retained.contains("Super-session boot denied"));
    assert_eq!(iscsi.seen_lun_counts.lock().unwrap().last(), Some(&2));
    assert!(backend.datasets.lock().unwrap().contains(
        &crate::application::storage_service::game_clone_dataset(
            client.id.as_str(),
            "pool/game-games"
        )
    ));
}

#[tokio::test]
async fn save_target_failure_is_retried_from_durable_saving_state() {
    let (service, clients, sessions, _, iscsi, client, _media_root) = fixture().await;
    service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    iscsi.fail_create_once.store(true, Ordering::SeqCst);

    assert!(service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .is_err());
    let recovery = sessions
        .get_for_client(client.id.as_str())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovery.state, SuperSessionState::RecoveryRequired);
    assert_eq!(recovery.resume_state, Some(SuperSessionState::Saving));
    restarted_service(&service)
        .recover_incomplete()
        .await
        .unwrap();
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
    assert_eq!(
        clients
            .find_by_id(&client.id)
            .await
            .unwrap()
            .unwrap()
            .snapshot
            .as_deref(),
        Some("pool/master@release-2")
    );
}

#[tokio::test]
async fn target_failure_retains_recovery_record_and_retry_completes_discard() {
    let (service, clients, sessions, backend, iscsi, client, _media_root) = fixture().await;
    backend
        .datasets
        .lock()
        .unwrap()
        .insert("pool/super-working-session1".into());
    sessions
        .insert(&active_session(&client, SuperSessionState::Active))
        .await
        .unwrap();
    iscsi.fail_create_once.store(true, Ordering::SeqCst);
    assert!(service.discard(client.id.as_str()).await.is_err());
    let recovery = sessions
        .get_for_client(client.id.as_str())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovery.state, SuperSessionState::RecoveryRequired);
    assert_eq!(recovery.resume_state, Some(SuperSessionState::Discarding));
    restarted_service(&service)
        .recover_incomplete()
        .await
        .unwrap();
    assert!(sessions.list_incomplete().await.unwrap().is_empty());
    assert_eq!(
        clients.find_by_id(&client.id).await.unwrap().unwrap().mode,
        BootMode::Normal
    );
}

#[tokio::test]
async fn reports_when_failure_cannot_be_marked_for_recovery() {
    let (service, _clients, sessions, _, iscsi, client, _media_root) = fixture().await;
    service
        .enter(client.id.as_str(), false, false)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER reject_super_recovery BEFORE UPDATE OF state ON super_sessions WHEN NEW.state = 'recovery_required' BEGIN SELECT RAISE(ABORT, 'forced recovery journal failure'); END")
        .execute(sessions.pool())
        .await
        .unwrap();
    iscsi.fail_create_once.store(true, Ordering::SeqCst);

    let error = service
        .save(client.id.as_str(), Some("release-2".into()))
        .await
        .unwrap_err();
    let detail = format!("{error:#}");
    assert!(
        detail.contains("could not persist recovery state"),
        "{detail}"
    );
    assert!(
        detail.contains("forced recovery journal failure"),
        "{detail}"
    );
    assert_eq!(
        sessions
            .get_for_client(client.id.as_str())
            .await
            .unwrap()
            .unwrap()
            .state,
        SuperSessionState::Saving,
        "the durable in-progress state remains retryable"
    );
}
