use crate::{
    api::security_tests::setup_with,
    application::{
        nvmeof_boot_service::NvmeExports,
        storage_service::{game_clone_dataset, GameMaster},
        ProvisioningService, StorageService,
    },
    infrastructure::{
        dhcp::{BootReservation, BootReservationPublisher},
        image::{ImageBackend, ImageBackendInfo},
        iscsi::{
            ChapCredentials, IscsiLunState, IscsiProvisioner, IscsiTargetSpec, IscsiTargetState,
        },
    },
    state::AppState,
};
use anyhow::{bail, ensure, Context, Result};
use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
        Arc, Mutex,
    },
};
use tower::ServiceExt;

/// What a fresh clone reports on a real pool, and one 4 KiB write on top.
const FRESH: u64 = 1024;
const ONE_WRITE: u64 = 113_664;

#[derive(Clone, Default)]
struct Volume {
    origin: Option<String>,
    guid: u64,
    committed: u64,
    /// Accepted from the client but not yet counted by ZFS.
    pending: u64,
    snapshots: usize,
}

#[derive(Default)]
struct Pool {
    volumes: Mutex<HashMap<String, Volume>>,
    last_guid: AtomicU64,
    fail_flush: AtomicBool,
    fail_written: AtomicBool,
    fail_destroy: AtomicBool,
    fail_clone: AtomicBool,
    /// iSCSI targets with a session.
    connected: Mutex<HashSet<String>>,
    /// `pc1` logs in while its disk is being measured.
    login_while_measuring: AtomicBool,
    /// How often a session was looked for, and the disk a client logs in to,
    /// writes and leaves again just before one of those looks.
    session_checks: AtomicU64,
    visit: Mutex<Option<(u64, String)>>,
    events: Mutex<Vec<String>>,
}

impl Pool {
    fn log(&self, event: &str) {
        self.events.lock().unwrap().push(event.into());
    }
    fn volume<T>(&self, name: &str, read: impl FnOnce(&mut Volume) -> T) -> Result<T> {
        let mut volumes = self.volumes.lock().unwrap();
        Ok(read(volumes.get_mut(name).context("missing volume")?))
    }
    fn write(&self, client: &str) {
        self.write_to(&disk(client));
    }
    /// From now on, write to `dataset` just before session check `number`.
    fn visit_before_check(&self, number: u64, dataset: &str) {
        self.session_checks.store(0, SeqCst);
        *self.visit.lock().unwrap() = Some((number, dataset.into()));
    }
    fn write_to(&self, dataset: &str) {
        self.volume(dataset, |volume| volume.pending += ONE_WRITE)
            .unwrap();
    }
}

impl ImageBackend for Pool {
    fn validate_unmounted(&self, _: &str) -> Result<()> {
        Ok(())
    }
    fn settle_device_changes(&self, _: &[&str]) -> Result<()> {
        Ok(())
    }
    fn clone_origin(&self, name: &str) -> Result<Option<String>> {
        self.volume(name, |volume| volume.origin.clone())
    }
    fn exists(&self, name: &str) -> Result<bool> {
        Ok(name.contains('@') || self.volumes.lock().unwrap().contains_key(name))
    }
    fn volume_guid(&self, name: &str) -> Result<String> {
        self.volume(name, |volume| volume.guid.to_string())
    }
    fn flush(&self, _: &str) -> Result<()> {
        self.log("flush");
        ensure!(
            !self.fail_flush.load(SeqCst),
            "sudo: a password is required"
        );
        for volume in self.volumes.lock().unwrap().values_mut() {
            volume.committed += std::mem::take(&mut volume.pending);
        }
        Ok(())
    }
    fn written(&self, name: &str) -> Result<u64> {
        self.log("written");
        ensure!(!self.fail_written.load(SeqCst), "zfs get failed");
        if self.login_while_measuring.load(SeqCst) {
            self.connected.lock().unwrap().insert(iqn("pc1"));
        }
        self.volume(name, |volume| volume.committed)
    }
    fn has_snapshots(&self, name: &str) -> Result<bool> {
        self.volume(name, |volume| volume.snapshots > 0)
    }
    fn verify(&self, name: &str) -> Result<bool> {
        self.exists(name)
    }
    fn clone_image(&self, source: &str, destination: &str) -> Result<()> {
        ensure!(!self.fail_clone.load(SeqCst), "pool is full");
        let volume = Volume {
            origin: Some(source.into()),
            guid: self.last_guid.fetch_add(1, SeqCst) + 1,
            committed: FRESH,
            ..Default::default()
        };
        self.volumes
            .lock()
            .unwrap()
            .insert(destination.into(), volume);
        Ok(())
    }
    fn destroy(&self, name: &str) -> Result<()> {
        ensure!(!self.fail_destroy.load(SeqCst), "dataset is busy");
        self.volumes.lock().unwrap().remove(name);
        Ok(())
    }
    fn rename(&self, from: &str, to: &str) -> Result<()> {
        let mut volumes = self.volumes.lock().unwrap();
        ensure!(!volumes.contains_key(to), "destination exists");
        let volume = volumes.remove(from).context("missing volume")?;
        volumes.insert(to.into(), volume);
        Ok(())
    }
    fn create_volume(&self, _: &str, _: u64) -> Result<()> {
        bail!("unexpected create")
    }
    fn create_snapshot(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    fn destroy_snapshot(&self, _: &str, _: &str) -> Result<()> {
        bail!("unexpected snapshot removal")
    }
    fn rollback_snapshot(&self, _: &str, _: &str) -> Result<()> {
        bail!("unexpected rollback")
    }
    fn resize(&self, _: &str, _: u64) -> Result<()> {
        bail!("unexpected resize")
    }
    fn import_raw(&self, _: &Path, _: &str, _: u64) -> Result<()> {
        bail!("unexpected import")
    }
    fn info(&self, _: &str) -> Result<ImageBackendInfo> {
        bail!("unexpected info")
    }
    fn set_os_type(&self, _: &str, _: &str) -> Result<()> {
        bail!("unexpected OS type")
    }
    fn image_parent(&self) -> Result<String> {
        bail!("unexpected parent")
    }
}

struct Targets {
    pool: Arc<Pool>,
    luns: Mutex<HashMap<String, Vec<IscsiLunState>>>,
    fail_create: AtomicBool,
    /// A client that is waiting for its disk and writes as soon as it is back.
    eager_client: AtomicBool,
}

impl Targets {
    fn attached(&self, client: &str) -> bool {
        self.luns
            .lock()
            .unwrap()
            .get(&iqn(client))
            .is_some_and(|luns| !luns.is_empty())
    }
}

impl IscsiProvisioner for Targets {
    fn target_connected(&self, target: &str) -> Result<bool> {
        let check = self.pool.session_checks.fetch_add(1, SeqCst) + 1;
        let mut visit = self.pool.visit.lock().unwrap();
        if visit.as_ref().is_some_and(|(number, _)| *number == check) {
            self.pool.write_to(&visit.take().unwrap().1);
        }
        drop(visit);
        Ok(self.pool.connected.lock().unwrap().contains(target))
    }
    fn create_target(&self, spec: &IscsiTargetSpec) -> Result<()> {
        self.pool.log("expose");
        ensure!(!self.fail_create.load(SeqCst), "target creation failed");
        let luns = spec.luns.iter().map(|lun| IscsiLunState {
            lun: lun.lun,
            backstore: lun.backstore.clone(),
            exists: true,
            backstore_exists: true,
            block_device_matches: true,
        });
        // Additive, like the real provisioners.
        let mut targets = self.luns.lock().unwrap();
        let attached = targets.entry(spec.target_iqn.clone()).or_default();
        for lun in luns {
            attached.retain(|one| one.backstore != lun.backstore);
            attached.push(lun);
        }
        drop(targets);
        if self.eager_client.load(SeqCst) {
            self.pool.write(spec.target_iqn.rsplit(':').next().unwrap());
        }
        Ok(())
    }
    fn remove_target(&self, target: &str) -> Result<()> {
        self.luns.lock().unwrap().remove(target);
        Ok(())
    }
    fn remove_target_with_backstores(&self, target: &str, backstores: &[String]) -> Result<()> {
        self.pool.log("withhold");
        if let Some(luns) = self.luns.lock().unwrap().get_mut(target) {
            luns.retain(|lun| !backstores.contains(&lun.backstore));
        }
        Ok(())
    }
    fn target_exists(&self, target: &str) -> Result<bool> {
        Ok(self.luns.lock().unwrap().contains_key(target))
    }
    fn set_chap_auth(&self, _: &str, _: Option<&ChapCredentials>) -> Result<()> {
        Ok(())
    }
    fn list_target_luns(&self, target: &str) -> Result<Vec<IscsiLunState>> {
        let luns = self.luns.lock().unwrap();
        Ok(luns.get(target).cloned().unwrap_or_default())
    }
    fn inspect_target(&self, spec: &IscsiTargetSpec) -> Result<IscsiTargetState> {
        let exists = self.target_exists(&spec.target_iqn)?;
        let attached = self.list_target_luns(&spec.target_iqn)?;
        let luns = spec.luns.iter().map(|lun| {
            let present = attached.iter().any(|one| one.backstore == lun.backstore);
            IscsiLunState {
                lun: lun.lun,
                backstore: lun.backstore.clone(),
                exists: present,
                backstore_exists: present,
                block_device_matches: present,
            }
        });
        let luns = luns.collect();
        Ok(IscsiTargetState::from_luns(
            spec.target_iqn.clone(),
            exists,
            luns,
            exists,
        ))
    }
    fn reconcile(&self, spec: &IscsiTargetSpec) -> Result<()> {
        self.create_target(spec)
    }
}

#[derive(Default)]
struct Nvme {
    peers: Mutex<HashSet<String>>,
    removed: Mutex<Vec<String>>,
}

impl NvmeExports for Nvme {
    fn connected_peers(&self) -> std::io::Result<HashSet<String>> {
        Ok(self.peers.lock().unwrap().clone())
    }
    fn remove(&self, nqn: &str) -> Result<bool, String> {
        self.removed.lock().unwrap().push(nqn.into());
        Ok(false)
    }
}

struct NoDhcp;

impl BootReservationPublisher for NoDhcp {
    fn publish<'a>(
        &'a self,
        _: &'a BootReservation,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
    fn remove<'a>(
        &'a self,
        _: &'a BootReservation,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

const GAME: &str = "pool/games/a";

fn disk(client: &str) -> String {
    format!("pool/clients/{client}")
}

fn iqn(client: &str) -> String {
    format!("iqn.test:{client}")
}

struct Lab {
    state: AppState,
    app: Router,
    admin: String,
    pool: Arc<Pool>,
    targets: Arc<Targets>,
    nvme: Arc<Nvme>,
}

impl Lab {
    /// Persistent clients `pc1`, `pc2`, ... that have been in use, a group
    /// `keeping` and a group `dropping` that does not keep changes.
    async fn new(clients: usize) -> Self {
        let pool = Arc::new(Pool::default());
        let targets = Arc::new(Targets {
            pool: pool.clone(),
            luns: Mutex::default(),
            fail_create: AtomicBool::new(false),
            eager_client: AtomicBool::new(false),
        });
        let nvme = Arc::new(Nvme::default());
        let (state, app, admin, _) = setup_with(|state| {
            let services = Arc::get_mut(&mut state.application).unwrap();
            services.storage = Arc::new(
                StorageService::new(pool.clone(), targets.clone()).with_test_game_masters(vec![
                    GameMaster {
                        dataset: GAME.into(),
                        disk_type: "game".into(),
                        size_bytes: None,
                    },
                ]),
            );
            services.provisioning = ProvisioningService::new(
                services.storage.clone(),
                services.client_repository.clone(),
                services.images.clone(),
                Arc::new(NoDhcp),
            );
            services.nvmeof_boot = services.nvmeof_boot.clone().with_target(nvme.clone());
        })
        .await;
        state.settings.write().await.dhcp.enabled = false;
        crate::config::set_config(
            &state.config,
            &crate::types::AppConfig {
                settings: json!({ "zpool_name": "pool" }),
                ..Default::default()
            },
        );
        let lab = Self {
            state,
            app,
            admin,
            pool,
            targets,
            nvme,
        };
        for (id, keeps) in [("keeping", 1), ("dropping", 0)] {
            lab.sql(&format!("INSERT INTO client_groups (id, name, keep_writeback, use_game_disk, created_at, updated_at) VALUES ('{id}', '{id}', {keeps}, 0, '', '')")).await;
        }
        for number in 1..=clients {
            let id = format!("pc{number}");
            let dataset = disk(&id);
            lab.sql(&format!("INSERT INTO clients (id, name, mac, ip, master, snapshot, writeback, block_device, block_store, target_iqn, keep_writeback, use_game_disk, enabled, created_at, updated_at) VALUES ('{id}', '{id}', '02:00:00:00:00:0{number}', '192.0.2.{number}', 'pool/master', 'pool/master@ready', '{dataset}', '/dev/zvol/{dataset}', 'block_{id}', '{}', 1, 0, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')", iqn(&id))).await;
            lab.pool.clone_image("pool/master@ready", &dataset).unwrap();
            lab.pool.write(&id);
        }
        lab
    }

    async fn sql(&self, statement: &str) {
        sqlx::raw_sql(statement)
            .execute(&self.state.db_pool)
            .await
            .unwrap();
    }

    async fn put(&self, uri: &str, body: Value) -> (StatusCode, Value) {
        self.send(Method::PUT, uri, body).await
    }

    async fn send(&self, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {}", self.admin))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn try_reset(&self, client: &str) -> (StatusCode, Value) {
        self.put(
            &format!("/api/clients/{client}"),
            json!({ "action": "reset" }),
        )
        .await
    }

    async fn reset(&self, client: &str) {
        let (status, body) = self.try_reset(client).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// Select game disks for a client, as an administrator does.
    async fn select_games(&self, client: &str, games: &[&str]) {
        let (status, body) = self
            .put(
                &format!("/api/clients/{client}"),
                json!({ "use_game_disk": !games.is_empty(), "game_disks": games }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn join(&self, client: &str, group: &str) -> (StatusCode, Value) {
        self.put(
            &format!("/api/clients/{client}/group"),
            json!({ "group_id": group }),
        )
        .await
    }

    async fn stored(&self, client: &str) -> (Option<String>, bool) {
        sqlx::query_as("SELECT group_id, keep_writeback FROM clients WHERE id = ?")
            .bind(client)
            .fetch_one(&self.state.db_pool)
            .await
            .unwrap()
    }

    async fn baseline(&self, client: &str) -> (Option<String>, Option<i64>) {
        sqlx::query_as("SELECT reset_clone_guid, reset_clone_written FROM clients WHERE id = ?")
            .bind(client)
            .fetch_one(&self.state.db_pool)
            .await
            .unwrap()
    }

    async fn assert_join_refused(&self, client: &str) {
        let (status, body) = self.join(client, "dropping").await;
        assert_refused(status, &body, &[client]);
        assert_eq!(self.stored(client).await, (None, true));
    }

    async fn assert_join_works(&self, client: &str) {
        let (status, body) = self.join(client, "dropping").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(self.stored(client).await, (Some("dropping".into()), false));
        assert!(
            self.targets.attached(client),
            "access returns after the change"
        );
    }

    /// The PXE boot of `pc1`. The boot window is then closed, as it would be
    /// after the client has run and was switched off again.
    async fn boot(&self) -> Result<()> {
        let root = tempfile::tempdir()?;
        self.state.settings.write().await.http.root_dir = root.path().display().to_string();
        crate::application::group_sync::prepare_boot(&self.state, "pc1").await;
        crate::application::client_boot::ensure_client_boot_ready(
            &self.state,
            "pc1",
            "02:00:00:00:00:01",
        )
        .await?;
        self.sql("DELETE FROM client_boot_handoffs").await;
        Ok(())
    }
}

fn assert_refused(status: StatusCode, body: &Value, clients: &[&str]) {
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "group_saved_changes");
    assert_eq!(body["details"]["clients"], json!(clients));
    for client in clients {
        assert!(body["message"].as_str().unwrap().contains(client), "{body}");
    }
    assert!(body["operation_id"].is_string());
}

#[tokio::test]
async fn a_client_can_move_after_a_reset_and_the_check_touches_nothing() {
    let lab = Lab::new(1).await;
    lab.assert_join_refused("pc1").await;
    lab.reset("pc1").await;
    assert_eq!(lab.baseline("pc1").await.1, Some(FRESH as i64));

    lab.pool.events.lock().unwrap().clear();
    lab.assert_join_works("pc1").await;
    assert_eq!(
        *lab.pool.events.lock().unwrap(),
        ["flush", "written", "flush", "written"],
        "the check leaves the client's access alone"
    );
}

#[tokio::test]
async fn a_client_that_logs_in_while_it_is_measured_is_refused() {
    let lab = Lab::new(1).await;
    lab.reset("pc1").await;
    lab.pool.login_while_measuring.store(true, SeqCst);
    lab.assert_join_refused("pc1").await;
}

#[tokio::test]
async fn a_write_after_the_reset_is_refused_until_the_next_reset() {
    let lab = Lab::new(1).await;
    lab.reset("pc1").await;
    // Over iSCSI, without a PXE boot, and not yet counted by ZFS.
    lab.pool.write("pc1");
    lab.assert_join_refused("pc1").await;
    assert!(lab.targets.attached("pc1"), "a refusal gives the disk back");

    lab.boot().await.unwrap();
    lab.assert_join_refused("pc1").await;

    let first = lab.baseline("pc1").await;
    lab.reset("pc1").await;
    assert_ne!(lab.baseline("pc1").await.0, first.0);
    lab.assert_join_works("pc1").await;
}

#[tokio::test]
async fn a_client_that_writes_as_soon_as_its_new_disk_appears_is_refused() {
    let lab = Lab::new(1).await;
    lab.targets.eager_client.store(true, SeqCst);
    lab.reset("pc1").await;
    lab.targets.eager_client.store(false, SeqCst);
    assert_eq!(lab.baseline("pc1").await.1, Some(FRESH as i64));
    lab.assert_join_refused("pc1").await;
}

#[tokio::test]
async fn a_boot_that_finishes_a_committed_reset_keeps_the_early_baseline() {
    for written_meanwhile in [false, true] {
        let lab = Lab::new(1).await;
        // The old disk cannot be removed: the reset stops after its commit.
        lab.pool.fail_destroy.store(true, SeqCst);
        assert_eq!(
            lab.try_reset("pc1").await.0,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(lab.baseline("pc1").await, (None, None));
        lab.assert_join_refused("pc1").await;
        lab.pool.fail_destroy.store(false, SeqCst);
        if written_meanwhile {
            lab.pool.write("pc1");
        }

        lab.boot().await.unwrap();
        assert_eq!(lab.baseline("pc1").await.1, Some(FRESH as i64));
        if written_meanwhile {
            lab.assert_join_refused("pc1").await;
        } else {
            lab.assert_join_works("pc1").await;
        }
    }
}

#[tokio::test]
async fn a_boot_that_rolls_a_reset_back_keeps_the_old_disk_and_its_changes() {
    let lab = Lab::new(1).await;
    let guid = lab.pool.volume_guid(&disk("pc1")).unwrap();
    lab.targets.fail_create.store(true, SeqCst);
    assert_eq!(
        lab.try_reset("pc1").await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    lab.targets.fail_create.store(false, SeqCst);

    lab.boot().await.unwrap();
    assert_eq!(lab.pool.volume_guid(&disk("pc1")).unwrap(), guid);
    assert_eq!(lab.baseline("pc1").await, (None, None));
    lab.assert_join_refused("pc1").await;
}

#[tokio::test]
async fn anything_that_cannot_prove_an_unchanged_disk_is_refused() {
    let lab = Lab::new(1).await;
    lab.reset("pc1").await;

    lab.pool.fail_flush.store(true, SeqCst);
    lab.assert_join_refused("pc1").await;
    assert!(lab.targets.attached("pc1"));
    lab.pool.fail_flush.store(false, SeqCst);

    lab.pool.fail_written.store(true, SeqCst);
    lab.assert_join_refused("pc1").await;
    lab.pool.fail_written.store(false, SeqCst);

    let set_snapshots = |count| {
        lab.pool
            .volume(&disk("pc1"), |volume| volume.snapshots = count)
            .unwrap();
    };
    set_snapshots(1);
    lab.assert_join_refused("pc1").await;
    set_snapshots(0);

    lab.pool.connected.lock().unwrap().insert(iqn("pc1"));
    lab.assert_join_refused("pc1").await;
    lab.pool.connected.lock().unwrap().clear();

    // Between the boot loader and the system there is no session either.
    let now = chrono::Utc::now().timestamp();
    crate::application::boot_handoff_service::arm(&lab.state.db_pool, "pc1", "", 600, now)
        .await
        .unwrap();
    lab.assert_join_refused("pc1").await;
    lab.sql("DELETE FROM client_boot_handoffs").await;

    let guid = lab.pool.volume_guid(&disk("pc1")).unwrap();
    let set_guid = |guid: u64| {
        lab.pool
            .volume(&disk("pc1"), |volume| volume.guid = guid)
            .unwrap();
    };
    set_guid(999);
    lab.assert_join_refused("pc1").await;
    set_guid(guid.parse().unwrap());

    // None of the refusals above changed anything.
    lab.assert_join_works("pc1").await;
}

#[tokio::test]
async fn a_missing_disk_is_refused_and_not_replaced_by_an_empty_one() {
    let lab = Lab::new(1).await;
    lab.reset("pc1").await;
    lab.pool.destroy(&disk("pc1")).unwrap();
    lab.assert_join_refused("pc1").await;
    assert!(!lab.pool.exists(&disk("pc1")).unwrap());
}

#[tokio::test]
async fn a_reset_that_could_not_measure_its_clone_works_but_proves_nothing() {
    let lab = Lab::new(1).await;
    lab.reset("pc1").await;
    lab.pool.fail_flush.store(true, SeqCst);
    lab.reset("pc1").await;
    lab.pool.fail_flush.store(false, SeqCst);
    assert_eq!(lab.baseline("pc1").await, (None, None));
    lab.assert_join_refused("pc1").await;
}

#[tokio::test]
async fn a_baseline_from_a_restored_backup_never_matches_a_later_disk() {
    let lab = Lab::new(1).await;
    lab.reset("pc1").await;
    let (guid, written) = lab.baseline("pc1").await;
    lab.reset("pc1").await;
    lab.pool.write("pc1");
    lab.sql(&format!(
        "UPDATE clients SET reset_clone_guid = '{}', reset_clone_written = {}",
        guid.unwrap(),
        written.unwrap()
    ))
    .await;
    lab.assert_join_refused("pc1").await;
}

#[tokio::test]
async fn clients_from_before_the_migration_have_no_baseline() {
    let pool = crate::test_support::memory_pool().await;
    let all = sqlx::migrate!("./migrations");
    let mut before = sqlx::migrate!("./migrations");
    before.migrations = all
        .iter()
        .filter(|migration| migration.version < 62)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    before.run(&pool).await.unwrap();
    sqlx::raw_sql("INSERT INTO clients (id, name, mac, ip, master, keep_writeback, created_at, updated_at) VALUES ('old', 'old', '02:00:00:00:00:01', '192.0.2.1', 'pool/master', 1, '', '')")
        .execute(&pool)
        .await
        .unwrap();
    all.run(&pool).await.unwrap();
    let baseline: (Option<String>, Option<i64>) =
        sqlx::query_as("SELECT reset_clone_guid, reset_clone_written FROM clients")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(baseline, (None, None));
}

#[tokio::test]
async fn turning_persistence_off_directly_is_refused_the_same_way() {
    let lab = Lab::new(1).await;
    let turn_off = || lab.put("/api/clients/pc1", json!({ "keep_writeback": false }));
    let (status, body) = turn_off().await;
    assert_refused(status, &body, &["pc1"]);
    assert!(lab.stored("pc1").await.1);
    // Together with other fields, another handler serves the request.
    let (status, body) = lab
        .put(
            "/api/clients/pc1",
            json!({ "keep_writeback": false, "name": "pc1" }),
        )
        .await;
    assert_refused(status, &body, &["pc1"]);
    assert!(lab.stored("pc1").await.1);

    lab.reset("pc1").await;
    // A request that fails later keeps the old policy as well.
    let (status, _) = lab
        .put(
            "/api/clients/pc1",
            json!({ "keep_writeback": false, "master": "../etc" }),
        )
        .await;
    assert!(!status.is_success());
    assert!(lab.stored("pc1").await.1);

    let (status, body) = turn_off().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!lab.stored("pc1").await.1);
    assert!(lab.targets.attached("pc1"));
}

#[tokio::test]
async fn an_unchanged_membership_is_not_checked_and_stays_persistent() {
    let lab = Lab::new(1).await;
    lab.sql("UPDATE clients SET group_id = 'dropping'").await;
    let (status, body) = lab
        .put(
            "/api/clients/pc1/group",
            json!({ "group_id": "dropping", "follow_group_image": false }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(lab.stored("pc1").await, (Some("dropping".into()), true));

    // A boot does not even look at the disk.
    lab.reset("pc1").await;
    lab.sql("UPDATE clients SET keep_writeback = 1").await;
    lab.pool.events.lock().unwrap().clear();
    crate::application::group_sync::prepare_boot(&lab.state, "pc1").await;
    assert!(lab.pool.events.lock().unwrap().is_empty());
    assert!(lab.stored("pc1").await.1);
}

#[tokio::test]
async fn a_reset_member_takes_its_groups_policy_unless_it_wrote_again() {
    let lab = Lab::new(1).await;
    lab.sql("UPDATE clients SET group_id = 'dropping'").await;
    lab.targets.eager_client.store(true, SeqCst);
    lab.reset("pc1").await;
    assert!(lab.stored("pc1").await.1);

    lab.targets.eager_client.store(false, SeqCst);
    lab.reset("pc1").await;
    assert!(!lab.stored("pc1").await.1);
}

#[tokio::test]
async fn a_group_edit_names_members_with_changes_and_writes_nothing() {
    let lab = Lab::new(4).await;
    lab.sql("UPDATE clients SET group_id = 'keeping' WHERE id <> 'pc4'")
        .await;
    lab.reset("pc1").await;
    let edit = || {
        lab.put(
            "/api/groups/keeping",
            json!({ "name": "Renamed", "keep_writeback": false }),
        )
    };
    let (status, body) = edit().await;
    assert_refused(status, &body, &["pc2", "pc3"]);
    assert!(lab.stored("pc1").await.1);
    assert!(lab.targets.attached("pc1"));
    let name: String = sqlx::query_scalar("SELECT name FROM client_groups WHERE id = 'keeping'")
        .fetch_one(&lab.state.db_pool)
        .await
        .unwrap();
    assert_eq!(name, "keeping");

    lab.reset("pc2").await;
    lab.reset("pc3").await;
    let (status, body) = edit().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for client in ["pc1", "pc2", "pc3"] {
        assert!(!lab.stored(client).await.1);
        assert!(lab.targets.attached(client));
    }
    assert!(lab.stored("pc4").await.1);
}

#[tokio::test]
async fn in_a_batch_the_clients_without_changes_still_move() {
    let lab = Lab::new(3).await;
    lab.reset("pc1").await;
    lab.reset("pc3").await;
    let (first, second, third) = tokio::join!(
        lab.join("pc1", "dropping"),
        lab.join("pc2", "dropping"),
        lab.join("pc3", "dropping"),
    );
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_refused(second.0, &second.1, &["pc2"]);
    assert_eq!(third.0, StatusCode::OK, "{}", third.1);
    assert_eq!(lab.join("pc2", "keeping").await.0, StatusCode::OK);
    assert_eq!(lab.stored("pc2").await, (Some("keeping".into()), true));
}

#[tokio::test]
async fn a_client_keeps_its_baseline_when_its_group_changes_the_image_after_a_reset() {
    let lab = Lab::new(1).await;
    lab.sql("UPDATE client_groups SET master = 'pool/master', snapshot = 'pool/master@next' WHERE id = 'keeping'; UPDATE clients SET group_id = 'keeping'").await;
    lab.reset("pc1").await;
    let writeback: (String, String) = sqlx::query_as("SELECT snapshot, writeback FROM clients")
        .fetch_one(&lab.state.db_pool)
        .await
        .unwrap();
    assert_eq!(writeback.0, "pool/master@next");
    assert_eq!(
        lab.baseline("pc1").await,
        (
            Some(lab.pool.volume_guid(&writeback.1).unwrap()),
            Some(FRESH as i64)
        )
    );
}

#[tokio::test]
async fn a_reset_releases_an_idle_nvme_export_and_refuses_a_connected_client() {
    let lab = Lab::new(1).await;
    lab.sql("UPDATE clients SET nvme_boot = 1").await;
    let guid = lab.pool.volume_guid(&disk("pc1")).unwrap();
    lab.nvme.peers.lock().unwrap().insert("192.0.2.1".into());
    let (status, body) = lab.try_reset("pc1").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(lab.pool.volume_guid(&disk("pc1")).unwrap(), guid);
    assert!(lab.nvme.removed.lock().unwrap().is_empty());

    lab.nvme.peers.lock().unwrap().clear();
    lab.reset("pc1").await;
    assert_eq!(lab.nvme.removed.lock().unwrap().len(), 1);

    lab.nvme.peers.lock().unwrap().insert("192.0.2.1".into());
    lab.assert_join_refused("pc1").await;
    lab.nvme.peers.lock().unwrap().clear();
    lab.assert_join_works("pc1").await;
    // Only the reset released the export; nothing would bring it back.
    assert_eq!(lab.nvme.removed.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_changed_game_disk_is_refused_until_it_is_removed_by_hand() {
    let lab = Lab::new(1).await;
    let game = game_clone_dataset("pc1", GAME);
    lab.reset("pc1").await;
    lab.select_games("pc1", &[GAME]).await;
    lab.pool.write_to(&game);
    // A reset replaces the boot disk only.
    lab.reset("pc1").await;

    lab.assert_join_refused("pc1").await;
    // This group keeps changes, but would remove the game disk.
    let (status, body) = lab.join("pc1", "keeping").await;
    assert_refused(status, &body, &["pc1"]);
    let (status, body) = lab
        .put("/api/clients/pc1", json!({ "keep_writeback": false }))
        .await;
    assert_refused(status, &body, &["pc1"]);
    assert_eq!(lab.stored("pc1").await, (None, true));
    assert!(lab.pool.exists(&game).unwrap());

    lab.select_games("pc1", &[]).await;
    assert!(!lab.pool.exists(&game).unwrap());
    lab.assert_join_works("pc1").await;
}

#[tokio::test]
async fn an_unused_game_disk_does_not_hold_a_client_back() {
    let lab = Lab::new(1).await;
    lab.reset("pc1").await;
    lab.select_games("pc1", &[GAME]).await;
    lab.assert_join_works("pc1").await;
    assert!(!lab.pool.exists(&game_clone_dataset("pc1", GAME)).unwrap());
}

#[tokio::test]
async fn a_changed_game_disk_stays_when_the_group_selects_it_too() {
    let lab = Lab::new(1).await;
    let game = game_clone_dataset("pc1", GAME);
    lab.select_games("pc1", &[GAME]).await;
    lab.pool.write_to(&game);
    lab.sql(&format!("UPDATE client_groups SET use_game_disk = 1 WHERE id = 'keeping'; INSERT INTO client_group_game_disks (group_id, master_dataset) VALUES ('keeping', '{GAME}')")).await;
    let (status, body) = lab.join("pc1", "keeping").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(lab.pool.exists(&game).unwrap());
}

#[tokio::test]
async fn neither_a_group_edit_nor_a_sync_removes_a_members_changed_game_disk() {
    for group in ["keeping", "dropping"] {
        let lab = Lab::new(1).await;
        let game = game_clone_dataset("pc1", GAME);
        lab.select_games("pc1", &[GAME]).await;
        lab.pool.write_to(&game);
        lab.sql(&format!("UPDATE client_groups SET use_game_disk = 1; INSERT INTO client_group_game_disks (group_id, master_dataset) VALUES ('{group}', '{GAME}'); UPDATE clients SET group_id = '{group}'")).await;

        let (status, body) = lab
            .put(
                &format!("/api/groups/{group}"),
                json!({ "name": group, "keep_writeback": group == "keeping", "use_game_disk": false }),
            )
            .await;
        assert_refused(status, &body, &["pc1"]);
        let selected: bool =
            sqlx::query_scalar("SELECT use_game_disk FROM client_groups WHERE id = ?")
                .bind(group)
                .fetch_one(&lab.state.db_pool)
                .await
                .unwrap();
        assert!(selected, "a refused edit is not stored");

        // A group that already differs, for instance from an older release.
        lab.sql("DELETE FROM client_group_game_disks; UPDATE client_groups SET use_game_disk = 0")
            .await;
        lab.boot().await.unwrap();
        assert!(lab.pool.exists(&game).unwrap(), "boot");
        lab.join("pc1", group).await;
        assert!(lab.pool.exists(&game).unwrap(), "save");
        lab.reset("pc1").await;
        assert!(lab.pool.exists(&game).unwrap(), "reset");
        assert!(lab.stored("pc1").await.1);
    }
}

#[tokio::test]
async fn a_sync_keeps_an_open_game_update_of_a_client_that_keeps_nothing() {
    let lab = Lab::new(1).await;
    lab.sql("UPDATE clients SET keep_writeback = 0").await;
    lab.select_games("pc1", &[GAME]).await;
    lab.state
        .application
        .storage
        .start_game_update("pc1", Some(&iqn("pc1")), GAME)
        .unwrap();
    let (status, body) = lab.join("pc1", "dropping").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(lab.pool.exists(&game_clone_dataset("pc1", GAME)).unwrap());
}

#[tokio::test]
async fn a_failed_image_change_leaves_policy_and_deadline_alone() {
    let lab = Lab::new(1).await;
    lab.reset("pc1").await;
    lab.sql("UPDATE client_offline_resets SET offline_since = 7 WHERE client_id = 'pc1'")
        .await;
    // The policy may only be stored together with the new image.
    lab.sql("CREATE TRIGGER policy_first BEFORE UPDATE ON clients WHEN NEW.keep_writeback = 0 AND NEW.snapshot <> 'pool/master@next' BEGIN SELECT RAISE(FAIL, 'policy stored before the image'); END").await;
    let change = || {
        lab.put(
            "/api/clients/pc1",
            json!({ "keep_writeback": false, "master": "pool/master", "snapshot": "pool/master@next" }),
        )
    };
    let deadline = || async {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT offline_since FROM client_offline_resets WHERE client_id = 'pc1'",
        )
        .fetch_optional(&lab.state.db_pool)
        .await
        .unwrap()
        .flatten()
    };
    lab.pool.fail_clone.store(true, SeqCst);
    assert!(!change().await.0.is_success());
    lab.pool.fail_clone.store(false, SeqCst);
    assert!(lab.stored("pc1").await.1);
    assert_eq!(deadline().await, Some(7));

    // The next boot rolls the failed change back.
    lab.boot().await.unwrap();
    lab.sql("UPDATE client_offline_resets SET offline_since = 7 WHERE client_id = 'pc1'")
        .await;
    let (status, body) = change().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!lab.stored("pc1").await.1);
    assert_eq!(deadline().await, None);
}

#[tokio::test]
async fn a_new_client_can_join_a_group_until_it_writes() {
    for (writes, games) in [
        (false, json!([])),
        (false, json!([GAME])),
        (true, json!([])),
    ] {
        let lab = Lab::new(0).await;
        let (status, client) = lab
            .send(
                Method::POST,
                "/api/clients",
                json!({
                    "name": "PC9", "mac": "02:00:00:00:00:09", "ip": "192.0.2.9",
                    "master": "pool/master", "snapshot": "pool/master@ready", "keep_writeback": true,
                    "use_game_disk": games != json!([]), "game_disks": games,
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{client}");
        let id = client["id"].as_str().unwrap();
        let disk: String = sqlx::query_scalar("SELECT writeback FROM clients")
            .fetch_one(&lab.state.db_pool)
            .await
            .unwrap();
        assert_eq!(
            lab.baseline(id).await,
            (
                Some(lab.pool.volume_guid(&disk).unwrap()),
                Some(FRESH as i64)
            )
        );
        if writes {
            lab.pool.write_to(&disk);
        }
        let (status, body) = lab.join(id, "dropping").await;
        if writes {
            assert_refused(status, &body, &["PC9"]);
        } else {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(!lab.stored(id).await.1);
        }
    }
}

#[tokio::test]
async fn an_enrolled_client_gets_a_baseline_with_its_first_disk() {
    let lab = Lab::new(0).await;
    lab.sql("INSERT INTO clients (id, name, mac, ip, master, keep_writeback, use_game_disk, enabled, created_at, updated_at) VALUES ('pc1', 'pc1', '02:00:00:00:00:01', '192.0.2.1', 'pending', 1, 0, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')").await;
    let (status, body) = lab
        .put(
            "/api/clients/pc1",
            json!({ "master": "pool/master", "snapshot": "pool/master@ready" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(lab.baseline("pc1").await.1, Some(FRESH as i64));
    let (status, body) = lab.join("pc1", "dropping").await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_short_visit_between_measuring_and_storing_undoes_a_join() {
    let lab = Lab::new(1).await;
    lab.reset("pc1").await;
    lab.sql("UPDATE clients SET group_id = 'keeping', follow_group_image = 0")
        .await;
    lab.pool.visit_before_check(2, &disk("pc1"));
    let (status, body) = lab.join("pc1", "dropping").await;
    assert_refused(status, &body, &["pc1"]);
    let stored: (Option<String>, bool, bool) =
        sqlx::query_as("SELECT group_id, keep_writeback, follow_group_image FROM clients")
            .fetch_one(&lab.state.db_pool)
            .await
            .unwrap();
    assert_eq!(stored, (Some("keeping".into()), true, false));
}

#[tokio::test]
async fn a_short_visit_to_a_game_disk_undoes_a_join() {
    let lab = Lab::new(1).await;
    let game = game_clone_dataset("pc1", GAME);
    lab.select_games("pc1", &[GAME]).await;
    lab.pool.visit_before_check(2, &game);
    let (status, body) = lab.join("pc1", "keeping").await;
    assert_refused(status, &body, &["pc1"]);
    assert_eq!(lab.stored("pc1").await, (None, true));
    assert!(lab.pool.exists(&game).unwrap());
}

#[tokio::test]
async fn a_member_that_writes_while_others_are_measured_undoes_a_group_edit() {
    let lab = Lab::new(2).await;
    lab.sql("UPDATE clients SET group_id = 'keeping'").await;
    lab.reset("pc1").await;
    lab.reset("pc2").await;
    // Checks 1 and 2 belong to pc1, the third to pc2.
    lab.pool.visit_before_check(3, &disk("pc1"));
    let (status, body) = lab
        .put(
            "/api/groups/keeping",
            json!({ "name": "Renamed", "keep_writeback": false, "use_game_disk": true, "game_disks": [GAME] }),
        )
        .await;
    assert_refused(status, &body, &["pc1"]);
    for client in ["pc1", "pc2"] {
        assert_eq!(lab.stored(client).await, (Some("keeping".into()), true));
    }
    let group: (String, bool, bool, i64) = sqlx::query_as("SELECT name, keep_writeback, use_game_disk, (SELECT COUNT(*) FROM client_group_game_disks) FROM client_groups WHERE id = 'keeping'")
        .fetch_one(&lab.state.db_pool)
        .await
        .unwrap();
    assert_eq!(group, ("keeping".into(), true, false, 0));
}

#[tokio::test]
async fn a_short_visit_undoes_turning_persistence_off_directly() {
    for body in [
        json!({ "keep_writeback": false }),
        json!({ "keep_writeback": false, "name": "pc1" }),
    ] {
        let lab = Lab::new(1).await;
        lab.reset("pc1").await;
        lab.pool.visit_before_check(2, &disk("pc1"));
        let (status, body) = lab.put("/api/clients/pc1", body).await;
        assert_refused(status, &body, &["pc1"]);
        assert!(lab.stored("pc1").await.1);
    }
}

#[tokio::test]
async fn a_policy_that_was_never_verified_is_taken_back() {
    // As a crash leaves it, and as a failed undo leaves it.
    for crashed in [true, false] {
        let lab = Lab::new(1).await;
        lab.reset("pc1").await;
        lab.state
            .settings
            .write()
            .await
            .client_lifecycle
            .non_persistent_reset_delay_minutes = 0;
        if crashed {
            lab.sql("UPDATE clients SET keep_writeback = 0, policy_unverified = 1")
                .await;
        } else {
            lab.sql("CREATE TRIGGER no_undo BEFORE UPDATE OF keep_writeback ON clients WHEN OLD.keep_writeback = 0 AND NEW.keep_writeback = 1 BEGIN SELECT RAISE(FAIL, 'disk full'); END").await;
            lab.pool.visit_before_check(2, &disk("pc1"));
            let (status, body) = lab.join("pc1", "dropping").await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            assert!(body["message"].as_str().unwrap().contains("pc1"), "{body}");
            lab.sql("DROP TRIGGER no_undo").await;
        }
        for _ in 0..3 {
            crate::application::client_lifecycle::tick(&lab.state)
                .await
                .unwrap();
        }
        assert!(lab.pool.exists(&disk("pc1")).unwrap());
        assert!(lab.stored("pc1").await.1);
    }
}

#[tokio::test]
async fn a_policy_that_was_never_verified_does_not_let_a_client_join() {
    let lab = Lab::new(1).await;
    lab.sql("UPDATE clients SET keep_writeback = 0, policy_unverified = 1")
        .await;
    let (status, body) = lab.join("pc1", "dropping").await;
    assert_refused(status, &body, &["pc1"]);
    assert!(lab.pool.exists(&disk("pc1")).unwrap());
    assert!(lab.stored("pc1").await.1);
}

#[tokio::test]
async fn a_verified_policy_is_final() {
    let lab = Lab::new(1).await;
    lab.reset("pc1").await;
    lab.assert_join_works("pc1").await;
    lab.boot().await.unwrap();
    crate::application::client_lifecycle::tick(&lab.state)
        .await
        .unwrap();
    assert!(!lab.stored("pc1").await.1);
}

/// An image for the group `keeping`; `pc1` boots `pool/master@ready`.
const NEXT_IMAGE: &str = "UPDATE client_groups SET master = 'pool/master', snapshot = 'pool/master@next' WHERE id = 'keeping'";

async fn unapplied(lab: &Lab, group: &str) -> Value {
    let (_, groups) = lab.send(Method::GET, "/api/groups", json!({})).await;
    let groups = groups.as_array().unwrap().clone();
    let group = groups.into_iter().find(|one| one["id"] == group).unwrap();
    group["unapplied_client_ids"].clone()
}

#[tokio::test]
async fn joining_reports_an_image_the_client_did_not_take() {
    let lab = Lab::new(1).await;
    lab.sql(NEXT_IMAGE).await;
    let (status, body) = lab.join("pc1", "keeping").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["needs_attention"], true, "{body}");
    let note = body["note"].as_str().unwrap();
    assert!(
        note.contains("pool/master@next") && note.contains("Reset it"),
        "{note}"
    );
    assert_eq!(unapplied(&lab, "keeping").await, json!(["pc1"]));

    lab.reset("pc1").await;
    let (_, body) = lab.join("pc1", "keeping").await;
    assert_eq!(body, json!({ "needs_attention": false, "note": null }));
    assert_eq!(unapplied(&lab, "keeping").await, json!([]));
}

#[tokio::test]
async fn a_client_with_its_own_image_needs_no_attention() {
    let lab = Lab::new(1).await;
    lab.sql(NEXT_IMAGE).await;
    let (_, body) = lab
        .put(
            "/api/clients/pc1/group",
            json!({ "group_id": "keeping", "follow_group_image": false }),
        )
        .await;
    assert_eq!(body, json!({ "needs_attention": false, "note": null }));
    assert_eq!(unapplied(&lab, "keeping").await, json!([]));
}

#[tokio::test]
async fn saving_again_reports_a_game_disk_that_was_kept() {
    let lab = Lab::new(1).await;
    lab.select_games("pc1", &[GAME]).await;
    lab.pool.write_to(&game_clone_dataset("pc1", GAME));
    lab.sql("UPDATE clients SET group_id = 'keeping'").await;
    let (status, body) = lab.join("pc1", "keeping").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["needs_attention"], true, "{body}");
    assert!(
        body["note"].as_str().unwrap().contains("game disk a"),
        "{body}"
    );
    assert_eq!(unapplied(&lab, "keeping").await, json!(["pc1"]));
}

#[tokio::test]
async fn a_refusal_names_the_disk_and_what_helps() {
    let lab = Lab::new(1).await;
    let message = |body: &Value| body["message"].as_str().unwrap().to_owned();
    let (_, body) = lab.join("pc1", "dropping").await;
    assert!(message(&body).contains("reset it"), "{body}");
    assert!(!message(&body).contains("game disk"), "{body}");

    lab.select_games("pc1", &[GAME]).await;
    lab.pool.write_to(&game_clone_dataset("pc1", GAME));
    lab.reset("pc1").await;
    let (_, body) = lab.join("pc1", "dropping").await;
    assert!(message(&body).contains("game disk a"), "{body}");
    assert!(message(&body).contains("deletes"), "{body}");
    assert!(!message(&body).contains("reset it"), "{body}");
}
