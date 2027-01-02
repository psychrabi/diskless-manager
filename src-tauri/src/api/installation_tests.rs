//! End-to-end installation-session flow: prepare, scoped boot payload, progress report.
//!
//! The flow runs through the real router and application services with injected
//! image/iSCSI backends, so no live ZFS pool, LIO target or client disk is touched.
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
    Router,
};
use chrono::Utc;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tower::ServiceExt;

use crate::{
    application::{installation_service::InstallationService, ApplicationServices},
    core::image::{Image, ImageFormat, ImageKind, OsType},
    domain::{
        client::{ClientStatus, CreateClient, PxeMode},
        Client,
    },
    infrastructure::{
        image::{ImageBackend, ImageBackendInfo},
        iscsi::{
            ChapCredentials, IscsiLunBacking, IscsiLunState, IscsiProvisioner, IscsiTargetSpec,
            IscsiTargetState,
        },
    },
    persistence::repositories::{
        image::ImageRepository, installer_media::InstallerMediaRepository, ClientRepository,
        InstallerMedia, InstallerMediaType, StructuralValidationState,
    },
    state::AppState,
};

const CLIENT_IP: &str = "192.0.2.10";
const TARGET_IQN: &str = "iqn.2026-10.test:client-a";
const DISK_BYTES: u64 = 20 * 1024 * 1024 * 1024;

#[derive(Default)]
struct FakeImageBackend {
    datasets: Mutex<HashSet<String>>,
    snapshots: Mutex<HashSet<String>>,
    origins: Mutex<HashMap<String, String>>,
    guids: Mutex<HashMap<String, String>>,
    mounted: AtomicBool,
    /// Mutable so a test can simulate a resize under a prepared installation.
    virtual_size: AtomicU64,
}

impl ImageBackend for FakeImageBackend {
    fn validate_unmounted(&self, name: &str) -> anyhow::Result<()> {
        anyhow::ensure!(self.exists(name)?, "volume device does not exist");
        anyhow::ensure!(
            !self.mounted.load(Ordering::SeqCst),
            "injected mounted client volume"
        );
        Ok(())
    }
    fn settle_device_changes(&self, _volumes: &[&str]) -> anyhow::Result<()> {
        Ok(())
    }
    fn clone_origin(&self, name: &str) -> anyhow::Result<Option<String>> {
        Ok(self.origins.lock().unwrap().get(name).cloned())
    }
    fn is_latest_snapshot(&self, snapshot: &str) -> anyhow::Result<bool> {
        Ok(snapshot.ends_with("@newest"))
    }
    fn exists(&self, name: &str) -> anyhow::Result<bool> {
        Ok(self.datasets.lock().unwrap().contains(name)
            || self.snapshots.lock().unwrap().contains(name))
    }
    fn volume_guid(&self, name: &str) -> anyhow::Result<String> {
        anyhow::ensure!(self.exists(name)?, "volume does not exist");
        Ok(self
            .guids
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_insert_with(|| uuid::Uuid::new_v4().to_string())
            .clone())
    }
    fn create_volume(&self, name: &str, _: u64) -> anyhow::Result<()> {
        self.datasets.lock().unwrap().insert(name.to_owned());
        Ok(())
    }
    fn destroy(&self, name: &str) -> anyhow::Result<()> {
        self.datasets.lock().unwrap().remove(name);
        self.origins.lock().unwrap().remove(name);
        self.guids.lock().unwrap().remove(name);
        Ok(())
    }
    fn rename(&self, old: &str, new: &str) -> anyhow::Result<()> {
        let mut datasets = self.datasets.lock().unwrap();
        if datasets.remove(old) {
            datasets.insert(new.into());
        }
        let mut origins = self.origins.lock().unwrap();
        if let Some(origin) = origins.remove(old) {
            origins.insert(new.into(), origin);
        }
        let mut guids = self.guids.lock().unwrap();
        if let Some(guid) = guids.remove(old) {
            guids.insert(new.into(), guid);
        }
        Ok(())
    }
    fn clone_image(&self, source: &str, destination: &str) -> anyhow::Result<()> {
        self.datasets.lock().unwrap().insert(destination.into());
        self.origins
            .lock()
            .unwrap()
            .insert(destination.into(), source.into());
        Ok(())
    }
    fn create_snapshot(&self, dataset: &str, snapshot: &str) -> anyhow::Result<()> {
        self.snapshots
            .lock()
            .unwrap()
            .insert(format!("{dataset}@{snapshot}"));
        Ok(())
    }
    fn destroy_snapshot(&self, dataset: &str, snapshot: &str) -> anyhow::Result<()> {
        self.snapshots
            .lock()
            .unwrap()
            .remove(&format!("{dataset}@{snapshot}"));
        Ok(())
    }
    fn rollback_snapshot(&self, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn resize(&self, _: &str, _: u64) -> anyhow::Result<()> {
        Ok(())
    }
    fn import_raw(&self, _: &Path, _: &str, _: u64) -> anyhow::Result<()> {
        Ok(())
    }
    fn verify(&self, name: &str) -> anyhow::Result<bool> {
        self.exists(name)
    }
    fn info(&self, _: &str) -> anyhow::Result<ImageBackendInfo> {
        let virtual_size = self.virtual_size.load(Ordering::SeqCst);
        Ok(ImageBackendInfo {
            virtual_size,
            actual_size: virtual_size,
            format: ImageFormat::Raw,
            backing_file: None,
            snapshots: Vec::new(),
        })
    }
    fn set_os_type(&self, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn image_parent(&self) -> anyhow::Result<String> {
        Ok("diskless/images".into())
    }
}

#[derive(Default)]
struct FakeIscsi {
    target: Mutex<Option<IscsiTargetSpec>>,
    active_session: AtomicBool,
    file_lun_verified: AtomicBool,
    fail_file_lun_verification: AtomicBool,
    /// Backstores detached by an explicit ownership-scoped removal.
    removed_backstores: Mutex<Vec<String>>,
}

impl IscsiProvisioner for FakeIscsi {
    fn active_session_peer_ips(&self, _: &str, _: &str) -> anyhow::Result<Vec<std::net::IpAddr>> {
        Ok(if self.active_session.load(Ordering::SeqCst) {
            vec![CLIENT_IP.parse().unwrap()]
        } else {
            vec![]
        })
    }
    fn create_target(&self, spec: &IscsiTargetSpec) -> anyhow::Result<()> {
        *self.target.lock().unwrap() = Some(spec.clone());
        Ok(())
    }
    fn remove_target(&self, _: &str) -> anyhow::Result<()> {
        *self.target.lock().unwrap() = None;
        Ok(())
    }
    fn remove_target_with_backstores(&self, _: &str, backstores: &[String]) -> anyhow::Result<()> {
        self.removed_backstores
            .lock()
            .unwrap()
            .extend(backstores.iter().cloned());
        *self.target.lock().unwrap() = None;
        Ok(())
    }
    fn target_exists(&self, _: &str) -> anyhow::Result<bool> {
        Ok(self.target.lock().unwrap().is_some())
    }
    fn set_chap_auth(&self, _: &str, _: Option<&ChapCredentials>) -> anyhow::Result<()> {
        Ok(())
    }
    fn list_target_luns(&self, _: &str) -> anyhow::Result<Vec<IscsiLunState>> {
        Ok(self
            .target
            .lock()
            .unwrap()
            .as_ref()
            .map(|spec| {
                spec.luns
                    .iter()
                    .map(|lun| IscsiLunState {
                        lun: lun.lun,
                        backstore: lun.backstore.clone(),
                        exists: true,
                        backstore_exists: true,
                        block_device_matches: true,
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
    fn inspect_target(&self, spec: &IscsiTargetSpec) -> anyhow::Result<IscsiTargetState> {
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
    fn verify_named_file_lun_mappings(&self, spec: &IscsiTargetSpec) -> anyhow::Result<()> {
        if spec
            .luns
            .iter()
            .any(|lun| lun.backing == IscsiLunBacking::File)
        {
            anyhow::ensure!(
                self.target
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|target| target.target_iqn == spec.target_iqn),
                "target and named initiator mapping must exist before file-LUN verification"
            );
            anyhow::ensure!(
                spec.initiator_iqn.is_some(),
                "named file LUN mapping is missing"
            );
            self.file_lun_verified.store(true, Ordering::SeqCst);
            anyhow::ensure!(
                !self.fail_file_lun_verification.load(Ordering::SeqCst),
                "injected named file-LUN verification failure"
            );
        }
        Ok(())
    }
    fn reconcile(&self, spec: &IscsiTargetSpec) -> anyhow::Result<()> {
        self.create_target(spec)
    }
}

struct Fixture {
    state: AppState,
    app: Router,
    /// Preboot listener; boot payloads and reports never travel over the management API.
    boot_app: Router,
    admin: String,
    client_id: String,
    identity_client_id: String,
    backend: Arc<FakeImageBackend>,
    iscsi: Arc<FakeIscsi>,
    /// Keeps the managed media directory alive for the test's lifetime.
    _root: tempfile::TempDir,
}

impl Fixture {
    async fn management(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let text = self
            .send(
                &self.app,
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("authorization", format!("Bearer {}", self.admin)),
                body,
            )
            .await;
        (text.0, serde_json::from_str(&text.1).unwrap_or(Value::Null))
    }

    /// Boot-scoped endpoints are bound to the requesting client's address, not a JWT.
    async fn scoped(&self, uri: &str, peer: &str, body: Option<Value>) -> (StatusCode, String) {
        self.send(
            &self.boot_app,
            Request::builder()
                .method("POST")
                .uri(uri)
                .extension(ConnectInfo(
                    format!("{peer}:40000")
                        .parse::<SocketAddr>()
                        .expect("test peer address"),
                )),
            body,
        )
        .await
    }

    async fn scoped_get(&self, uri: &str, peer: &str) -> (StatusCode, String) {
        self.send(
            &self.boot_app,
            Request::builder()
                .method("GET")
                .uri(uri)
                .extension(ConnectInfo(
                    format!("{peer}:40000")
                        .parse::<SocketAddr>()
                        .expect("test peer address"),
                )),
            None,
        )
        .await
    }

    async fn scoped_get_bytes(&self, uri: &str, peer: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .method("GET")
            .uri(uri)
            .extension(ConnectInfo(
                format!("{peer}:40000")
                    .parse::<SocketAddr>()
                    .expect("test peer address"),
            ))
            .body(Body::empty())
            .expect("request builds");
        let response = self
            .boot_app
            .clone()
            .oneshot(request)
            .await
            .expect("in-process request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        (status, bytes.to_vec())
    }

    async fn send(
        &self,
        app: &Router,
        builder: axum::http::request::Builder,
        body: Option<Value>,
    ) -> (StatusCode, String) {
        let request = match body {
            Some(value) => builder
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&value).expect("json body")))
                .expect("request builds"),
            None => builder.body(Body::empty()).expect("request builds"),
        };
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("in-process request");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn session(&self, id: &str) -> (String, i64, String) {
        sqlx::query_as("SELECT state, progress, token FROM installation_sessions WHERE id = ?")
            .bind(id)
            .fetch_one(&self.state.db_pool)
            .await
            .expect("installation session")
    }

    /// Submit the WinPE hardware inventory that produces a hardware profile.
    async fn inventory(&self, mac: &str, peer: &str) -> StatusCode {
        let body = json!({
            "boot_nic_ids": ["PCI\\VEN_8086&DEV_15F3"],
            "secondary_ids": ["PCI\\VEN_10EC&DEV_8168"],
            "architecture": "AMD64",
            "firmware": "uefi",
            "subvendor_id": "8086",
            "subdevice_id": "15F3",
        });
        self.send(
            &self.boot_app,
            Request::builder()
                .method("POST")
                .uri(format!("/inventory/{mac}"))
                .extension(ConnectInfo(
                    format!("{peer}:68")
                        .parse::<SocketAddr>()
                        .expect("test peer address"),
                )),
            Some(body),
        )
        .await
        .0
    }

    async fn client_disk(&self, id: &str) -> (Option<String>, Option<String>) {
        sqlx::query_as("SELECT writeback, block_device FROM clients WHERE id = ?")
            .bind(id)
            .fetch_one(&self.state.db_pool)
            .await
            .expect("client row")
    }

    /// Insert a session directly to exercise recipe payloads whose media inspection
    /// needs real ISO tooling and full installation media.
    async fn insert_session(&self, id: &str, media_id: &str, recipe: &str, token: &str) {
        // Bind the catalog checksum so the session survives media revision checks.
        let checksum: String =
            sqlx::query_scalar("SELECT checksum FROM installer_media WHERE id = ?")
                .bind(media_id)
                .fetch_one(&self.state.db_pool)
                .await
                .expect("catalog checksum");
        sqlx::query("INSERT INTO installation_sessions (id,client_id,kind,recipe,media_id,media_checksum,draft_image_id,size_gb,expected_bytes,prior_master,target_iqn,source_ip,firmware,token,config_json,state,progress,phase_deadline,created_at,updated_at) VALUES (?,?,'factory',?,?,?,'image-a',20,?,'diskless/master',?,?, 'uefi',?,?,'installing',0,?,?,?)")
            .bind(id)
            .bind(&self.client_id)
            .bind(recipe)
            .bind(media_id)
            .bind(&checksum)
            .bind(DISK_BYTES as i64)
            .bind(format!("{TARGET_IQN}:install"))
            .bind(CLIENT_IP)
            .bind(token)
            .bind(json!({"username":"operator","password_hash":format!("$6$salt${}", "a".repeat(86))}).to_string())
            .bind((Utc::now() + chrono::Duration::hours(1)).to_rfc3339())
            .bind(Utc::now().to_rfc3339())
            .bind(Utc::now().to_rfc3339())
            .execute(&self.state.db_pool)
            .await
            .expect("inserted session");
    }
}

async fn fixture() -> Fixture {
    let root = tempfile::tempdir().expect("media root");
    let pool = crate::test_support::migrated_memory_pool().await;

    let password_hash = bcrypt::hash("StrongPass1", 4).expect("hash");
    sqlx::query("INSERT INTO users (id, username, password_hash, role, created_at, updated_at) VALUES ('admin', 'admin', ?, 'admin', '', '')")
        .bind(&password_hash)
        .execute(&pool)
        .await
        .expect("admin user");
    let admin = crate::auth::authenticate_user(&pool, "admin", "StrongPass1")
        .await
        .expect("login")
        .token;

    let backend = Arc::new(FakeImageBackend {
        virtual_size: AtomicU64::new(DISK_BYTES),
        ..FakeImageBackend::default()
    });
    backend
        .datasets
        .lock()
        .unwrap()
        .insert("diskless/master".into());
    // Snapshot-backed client disk used by the hardware-identity lifecycle.
    backend
        .datasets
        .lock()
        .unwrap()
        .insert("diskless/clients/client-b".into());
    backend.origins.lock().unwrap().insert(
        "diskless/clients/client-b".into(),
        "diskless/windows-b@rev-1".into(),
    );
    backend
        .snapshots
        .lock()
        .unwrap()
        .insert("diskless/windows-b@rev-1".into());
    let iscsi = Arc::new(FakeIscsi::default());
    let mut application = ApplicationServices::with_backends(
        pool.clone(),
        crate::config::RuntimeConfig::default(),
        backend.clone(),
        iscsi.clone(),
        crate::core::config::IscsiBackend::Targetcli,
    );
    // An explicit (empty) game list keeps discovery off the host's ZFS.
    application.storage = Arc::new(
        crate::application::StorageService::new(backend.clone(), iscsi.clone())
            .with_test_game_masters(Vec::new()),
    );
    let application = Arc::new(application);

    // Installer media must be a real hashed file at the managed path.
    let media_bytes = b"synthetic installer media";
    let media_dir = root.path().join("installer-media");
    std::fs::create_dir_all(&media_dir).expect("media directory");
    let media_path = media_dir.join("media-a.iso");
    std::fs::write(&media_path, media_bytes).expect("media file");
    let checksum = format!("{:x}", Sha256::digest(media_bytes));
    let now = Utc::now();
    let media_repository = InstallerMediaRepository::new(pool.clone());
    media_repository
        .insert(&InstallerMedia {
            id: "media-a".into(),
            display_name: "Synthetic ISO".into(),
            media_type: InstallerMediaType::WindowsIso,
            managed_path: media_path.clone(),
            byte_size: media_bytes.len() as u64,
            checksum: checksum.clone(),
            validation_state: StructuralValidationState::Valid,
            is_default: true,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("catalog media");
    // A Linux ISO used by the scoped-payload tests for unattended recipes.
    let linux_path = media_dir.join("media-linux.iso");
    std::fs::write(&linux_path, media_bytes).expect("linux media file");
    media_repository
        .insert(&InstallerMedia {
            id: "media-linux".into(),
            display_name: "Synthetic Linux ISO".into(),
            media_type: InstallerMediaType::LinuxIso,
            managed_path: linux_path,
            byte_size: media_bytes.len() as u64,
            checksum: checksum.clone(),
            validation_state: StructuralValidationState::Valid,
            is_default: false,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("linux catalog media");
    // Interactive boot requires a checksum-matched verification for this firmware.
    sqlx::query("INSERT INTO installer_media_boot_verifications (id, installer_media_id, checksum, firmware_mode, test_client_id, assigned_image_revision, observed_luns, boot_result, verified_at) VALUES ('verify-1', 'media-a', ?, 'uefi', 'client-a', 'diskless/master', '[]', 'passed', ?)")
        .bind(&checksum)
        .bind(now.to_rfc3339())
        .execute(&pool)
        .await
        .expect("boot verification");

    let images = ImageRepository::new(pool.clone());
    for (id, name) in [
        ("image-a", "diskless/master"),
        ("image-b", "diskless/windows-b"),
    ] {
        images
            .insert(&Image {
                id: id.into(),
                name: name.into(),
                kind: ImageKind::Master,
                os_type: OsType::Windows,
                size_gb: 20,
                path: std::path::PathBuf::from(format!("/dev/zvol/{name}")),
                format: ImageFormat::Raw,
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
            .expect("image");
    }

    let clients = ClientRepository::new(pool.clone());
    let mut client = Client::create(CreateClient {
        installer_media_id: Some("media-a".into()),
        enabled: Some(true),
        name: "client-a".into(),
        mac: "02:00:00:00:00:01".into(),
        ip: CLIENT_IP.into(),
        master: "diskless/master".into(),
        snapshot: None,
        block_store: Some("block_client_a".into()),
        block_device: Some("/dev/zvol/diskless/master".into()),
        target_iqn: Some(TARGET_IQN.into()),
        pxe_mode: PxeMode::Uefi,
        keep_writeback: false,
        use_game_disk: false,
        game_disks: vec![],
        chap_enabled: false,
    })
    .expect("client");
    client.status = ClientStatus::Offline;
    clients.insert(&client).await.expect("insert client");
    let client_id = client.id.to_string();

    // A Windows client whose disk is a snapshot-backed clone, required by the
    // identity cache (capture needs an immutable source revision and owned disk).
    let mut identity_client = Client::create(CreateClient {
        installer_media_id: None,
        enabled: Some(true),
        name: "client-b".into(),
        mac: "02:00:00:00:00:02".into(),
        ip: "192.0.2.11".into(),
        master: "diskless/windows-b".into(),
        snapshot: Some("diskless/windows-b@rev-1".into()),
        block_store: Some("block_client_b".into()),
        block_device: Some("/dev/zvol/diskless/clients/client-b".into()),
        target_iqn: Some("iqn.2026-10.test:client-b".into()),
        pxe_mode: PxeMode::Uefi,
        keep_writeback: true,
        use_game_disk: false,
        game_disks: vec![],
        chap_enabled: false,
    })
    .expect("identity client");
    identity_client.status = ClientStatus::Offline;
    identity_client.writeback = Some("diskless/clients/client-b".into());
    clients
        .insert(&identity_client)
        .await
        .expect("insert identity client");
    let identity_client_id = identity_client.id.to_string();

    let mut settings = crate::core::config::Settings::default();
    settings.http.root_dir = root.path().to_string_lossy().into_owned();
    settings.http.server_ip = "192.0.2.1".into();
    settings.http.port = 8080;
    settings.dhcp.next_server_ip = "192.0.2.1".into();

    let state = AppState {
        settings: Arc::new(tokio::sync::RwLock::new(settings)),
        data_dir: root.path().to_owned(),
        application,
        ..AppState::for_tests(pool)
    };
    let app = crate::api::routes::create_app(state.clone());
    let boot_app = crate::api::enroll::enroll_router(state.clone());
    Fixture {
        state,
        app,
        boot_app,
        admin,
        client_id,
        identity_client_id,
        backend,
        iscsi,
        _root: root,
    }
}

#[tokio::test]
async fn interactive_iso_creates_target_before_verifying_readonly_file_lun() {
    let fixture = fixture().await;
    let (status, session) = fixture
        .management(
            "POST",
            &format!("/api/clients/{}/installation-sessions", fixture.client_id),
            Some(json!({"recipe": "interactive", "confirm_erase": true})),
        )
        .await;

    assert_eq!(status, StatusCode::OK, "manual session failed: {session}");
    assert_eq!(session["state"], "manual");
    assert!(fixture.iscsi.file_lun_verified.load(Ordering::SeqCst));
}

/// Reading a Windows ISO takes most of a minute, so a snapshot that cannot be
/// built upon is refused first.
#[tokio::test]
async fn an_older_source_snapshot_is_refused_before_the_media_is_read() {
    let fixture = fixture().await;
    for name in ["older", "newest"] {
        sqlx::query(
            "INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, parent_id, created_at, updated_at)
             VALUES (?1, ?1, 'snapshot', 'windows', 20, '', 'raw', 'ready', 'image-b', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(name)
        .execute(&fixture.state.db_pool)
        .await
        .unwrap();
    }
    let media: String =
        sqlx::query_scalar("SELECT managed_path FROM installer_media WHERE id = 'media-a'")
            .fetch_one(&fixture.state.db_pool)
            .await
            .unwrap();
    std::fs::remove_file(media).unwrap();
    for (snapshot, refusal) in [
        ("older", "only the newest snapshot"),
        ("newest", "installer media file is missing"),
    ] {
        let (status, body) = fixture
            .management(
                "POST",
                &format!("/api/clients/{}/installation-sessions", fixture.client_id),
                Some(json!({
                    "recipe": "windows",
                    "media_id": "media-a",
                    "source_image_id": "image-b",
                    "source_snapshot": snapshot,
                    "publish_snapshot": "more-cards",
                    "confirm_erase": true
                })),
            )
            .await;
        assert!(!status.is_success(), "{body}");
        assert!(body.to_string().contains(refusal), "{snapshot}: {body}");
    }
}

async fn install_fake_winpe_assets(fixture: &Fixture) {
    let winpe = fixture_root(fixture).await.join("boot/winpe");
    std::fs::create_dir_all(&winpe).unwrap();
    for asset in ["wimboot", "boot.sdi"] {
        std::fs::write(winpe.join(asset), b"synthetic").unwrap();
    }
    let mut bcd = r"\Boot\boot.wim\Boot\boot.sdi"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    bcd.resize(128, 0);
    std::fs::write(winpe.join("BCD"), bcd).unwrap();
    let mut wim = b"MSWIM\0".to_vec();
    wim.resize(1024 * 1024 + 64, 0);
    std::fs::write(winpe.join("boot.wim"), wim).unwrap();
    std::fs::write(
        winpe.join("installer-v1.json"),
        br#"{"architecture":"amd64","powershell":true,"storage_wmi":true}"#,
    )
    .unwrap();
}

#[tokio::test]
async fn physical_windows_capture_prepares_private_draft_without_installer_media() {
    let fixture = fixture().await;
    install_fake_winpe_assets(&fixture).await;

    let (status, session) = fixture
        .management(
            "POST",
            &format!("/api/clients/{}/installation-sessions", fixture.client_id),
            Some(json!({
                "recipe": "windows",
                "capture_windows": true,
                "size_gb": 80,
                "image_name": "reference-windows",
                "confirm_erase": true
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{session}");
    assert_eq!(session["state"], "waiting");
    assert!(session["media_id"].is_null());
    assert!(session["published_image_id"].is_null());
    {
        let target = fixture.iscsi.target.lock().unwrap();
        let luns = &target.as_ref().unwrap().luns;
        assert_eq!(luns.len(), 1);
        assert_eq!(luns[0].lun, 0);
    }
    let id = session["id"].as_str().unwrap();
    let token: String = sqlx::query_scalar("SELECT token FROM installation_sessions WHERE id=?")
        .bind(id)
        .fetch_one(&fixture.state.db_pool)
        .await
        .unwrap();
    let base = format!("/api/installer/{id}/{token}");
    let (status, script) = fixture
        .scoped_get(&format!("{base}/install.ps1"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK, "{script}");
    assert!(script.contains("$CaptureWindows = $true"));
    assert!(script.contains("/Capture-Image"));
    assert!(script.contains("/Apply-Image"));
    assert_eq!(
        fixture
            .scoped_get(&format!("{base}/install.ps1"), "192.0.2.99")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn raw_capture_hands_off_to_winpe_only_after_scoped_copy_completion() {
    raw_capture_handoff(false).await;
}

#[tokio::test]
async fn sparse_raw_capture_claims_its_draft_exactly_once() {
    raw_capture_handoff(true).await;
}

async fn raw_capture_handoff(sparse: bool) {
    let fixture = fixture().await;
    install_fake_winpe_assets(&fixture).await;
    let root = fixture_root(&fixture).await;
    let files = root.join("raw-capture-iso");
    std::fs::create_dir_all(files.join(".disk")).unwrap();
    std::fs::create_dir_all(files.join("casper")).unwrap();
    std::fs::write(files.join(".disk/info"), b"Ubuntu-Server 24.04 LTS amd64\n").unwrap();
    std::fs::write(files.join("casper/vmlinuz"), b"synthetic kernel").unwrap();
    std::fs::write(files.join("casper/initrd"), b"synthetic initrd").unwrap();
    let iso = root.join("installer-media/media-linux.iso");
    let output = std::process::Command::new("xorriso")
        .args(["-as", "mkisofs", "-quiet", "-r", "-J", "-o"])
        .arg(&iso)
        .arg(&files)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let bytes = std::fs::read(&iso).unwrap();
    sqlx::query(
        "UPDATE installer_media SET managed_path=?, byte_size=?, checksum=? WHERE id='media-linux'",
    )
    .bind(iso.to_str().unwrap())
    .bind(i64::try_from(bytes.len()).unwrap())
    .bind(format!("{:x}", Sha256::digest(&bytes)))
    .execute(&fixture.state.db_pool)
    .await
    .unwrap();
    let (status, created) = fixture
        .management(
            "POST",
            &format!("/api/clients/{}/installation-sessions", fixture.client_id),
            Some(json!({"recipe":"windows", "raw_capture_source":"nvme-eui.0025380000000000",
                "raw_capture_sparse":sparse, "media_id":"media-linux", "size_gb":32, "image_name":"raw-reference", "confirm_erase":true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["state"], "waiting");
    {
        let target = fixture.iscsi.target.lock().unwrap();
        let luns = &target.as_ref().unwrap().luns;
        assert_eq!(luns.len(), 1);
        assert_eq!(luns[0].lun, 0);
    }
    let id = created["id"].as_str().unwrap();
    let token: String = sqlx::query_scalar("SELECT token FROM installation_sessions WHERE id=?")
        .bind(id)
        .fetch_one(&fixture.state.db_pool)
        .await
        .unwrap();
    let base = format!("/api/installer/{id}/{token}");
    let (status, boot) = fixture.scoped_get(&format!("{base}/boot"), CLIENT_IP).await;
    assert_eq!(status, StatusCode::OK, "{boot}");
    assert!(boot.contains("boot=casper"));
    let (status, script) = fixture
        .scoped_get(&format!("{base}/raw-capture.sh"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK, "{script}");
    assert!(script.contains("SOURCE='/dev/disk/by-id/nvme-eui.0025380000000000'"));
    assert!(script.contains("blockdev --setro"));
    assert!(script.contains(if sparse { "SPARSE='1'" } else { "SPARSE='0'" }));
    assert!(script.contains("dd if=\"$SOURCE_DISK\" of=\"$TARGET_DISK\""));
    assert_ne!(
        fixture
            .scoped_get(&format!("{base}/install.ps1"), CLIENT_IP)
            .await
            .0,
        StatusCode::OK
    );
    let report = format!("{base}/report");
    let premature = json!({"state":"installed","progress":88,"message":"premature completion"});
    assert_eq!(
        fixture.scoped(&report, CLIENT_IP, Some(premature)).await.0,
        StatusCode::FORBIDDEN
    );
    let started = json!({"state":"installing","progress":10,"message":"target verified"});
    assert_eq!(
        fixture.scoped(&report, CLIENT_IP, Some(started)).await.0,
        StatusCode::OK
    );
    let copied = json!({"state":"raw_captured","progress":10,"message":"copy complete"});
    let claim = json!({"state":"sparse_capture_started","progress":10,"message":"claim draft"});
    if sparse {
        // A sparse copy cannot complete until it has claimed the draft.
        assert_ne!(
            fixture
                .scoped(&report, CLIENT_IP, Some(copied.clone()))
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            fixture
                .scoped(&report, CLIENT_IP, Some(claim.clone()))
                .await
                .0,
            StatusCode::OK
        );
    }
    // Rebooting into an interrupted sparse copy must not reuse the draft, and
    // a full copy has nothing to claim.
    assert_ne!(
        fixture.scoped(&report, CLIENT_IP, Some(claim)).await.0,
        StatusCode::OK
    );
    assert_eq!(
        fixture
            .scoped(&report, "192.0.2.99", Some(copied.clone()))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .scoped(&report, CLIENT_IP, Some(copied.clone()))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        fixture.scoped(&report, CLIENT_IP, Some(copied)).await.0,
        StatusCode::OK
    );

    let (status, boot) = fixture.scoped_get(&format!("{base}/boot"), CLIENT_IP).await;
    assert_eq!(status, StatusCode::OK, "{boot}");
    assert!(boot.contains("wimboot") && boot.contains("service-image.ps1"));
    let (status, script) = fixture
        .scoped_get(&format!("{base}/install.ps1"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK, "{script}");
    assert!(script.contains("$RawCapture = $true"));
    assert!(script.contains("$AdaptExisting = $true"));
    assert_ne!(
        fixture
            .scoped_get(&format!("{base}/raw-capture.sh"), CLIENT_IP)
            .await
            .0,
        StatusCode::OK
    );
    let session = crate::persistence::repositories::installation::InstallationRepository::new(
        fixture.state.db_pool.clone(),
    )
    .get(id)
    .await
    .unwrap()
    .unwrap();
    assert_eq!(session.state, "installing");
    assert!(session.published_image_id.is_none());
}

#[tokio::test]
async fn missing_writeback_does_not_block_factory_prerequisite_checks() {
    let fixture = fixture().await;
    sqlx::query("UPDATE clients SET snapshot = 'installed', writeback = 'diskless/writeback-disk/PC001-disk' WHERE id = ?")
        .bind(&fixture.client_id)
        .execute(&fixture.state.db_pool)
        .await
        .expect("record missing writeback");
    let (status, error) = fixture
        .management(
            "POST",
            &format!("/api/clients/{}/installation-sessions", fixture.client_id),
            Some(json!({
                "recipe": "windows",
                "size_gb": 50,
                "image_name": "windows-11-tiny",
                "confirm_erase": true
            })),
        )
        .await;

    assert_eq!(status, StatusCode::CONFLICT, "unexpected response: {error}");
    assert!(error["message"]
        .as_str()
        .unwrap_or_default()
        .contains("dedicated WinPE installer prerequisite missing: wimboot"));
    let session_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM installation_sessions")
        .fetch_one(&fixture.state.db_pool)
        .await
        .expect("count sessions");
    assert_eq!(
        session_count, 0,
        "prerequisite failure must not persist a session"
    );
    let datasets = fixture.backend.datasets.lock().unwrap();
    assert!(datasets
        .iter()
        .all(|dataset| !dataset.starts_with("diskless/images/")));
    drop(datasets);
    assert!(fixture.iscsi.target.lock().unwrap().is_none());
}

#[tokio::test]
async fn file_lun_verification_failure_rolls_back_target_and_draft() {
    let fixture = fixture().await;
    fixture
        .iscsi
        .fail_file_lun_verification
        .store(true, Ordering::SeqCst);
    let (status, error) = fixture
        .management(
            "POST",
            &format!("/api/clients/{}/installation-sessions", fixture.client_id),
            Some(json!({"recipe": "interactive", "confirm_erase": true})),
        )
        .await;

    assert_eq!(status, StatusCode::CONFLICT, "unexpected response: {error}");
    assert!(error["message"]
        .as_str()
        .unwrap_or_default()
        .contains("failed to create verified installer target"));
    assert!(fixture.iscsi.target.lock().unwrap().is_none());
    {
        let datasets = fixture.backend.datasets.lock().unwrap();
        assert!(datasets
            .iter()
            .all(|dataset| !dataset.starts_with("diskless/images/")));
    }
    let session_id: String = sqlx::query_scalar("SELECT id FROM installation_sessions LIMIT 1")
        .fetch_one(&fixture.state.db_pool)
        .await
        .expect("failed session remains recorded for audit");
    let (state, _, _) = fixture.session(&session_id).await;
    assert_eq!(state, "failed");
}

#[tokio::test]
async fn installation_session_prepares_boots_reports_and_revokes_scoped_access() {
    let fixture = fixture().await;
    let client = fixture.client_id.clone();

    // Prepare: a durable, client-bound session using cataloged media and existing storage.
    let (status, session) = fixture
        .management(
            "POST",
            &format!("/api/clients/{client}/installation-sessions"),
            Some(json!({"recipe": "interactive", "confirm_erase": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "prepare failed: {session}");
    assert_eq!(session["state"], "manual");
    assert_eq!(session["progress"], 0);
    assert_eq!(session["expected_bytes"], DISK_BYTES as i64);
    assert!(
        session.get("token").is_none(),
        "management responses must not leak the boot credential: {session}"
    );
    let id = session["id"].as_str().expect("session id").to_owned();
    let (_, _, token) = fixture.session(&id).await;
    assert_eq!(token.len(), 64, "boot credential must be a bounded token");

    // A second session cannot stack on the same disk before recovery is closed.
    let (status, _) = fixture
        .management(
            "POST",
            &format!("/api/clients/{client}/installation-sessions"),
            Some(json!({"recipe": "interactive", "confirm_erase": true})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Boot dispatch: the same call PXE readiness makes once storage is ready.
    let script = InstallationService::new(fixture.state.clone())
        .boot_for_client(&client)
        .await
        .expect("boot dispatch")
        .expect("session owns the boot payload");
    assert!(
        script
            .contains("sanhook --drive 0x81 iscsi:192.0.2.1:::0:iqn.2024-01.com.diskless:install."),
        "{script}"
    );
    assert!(
        script.contains("sanboot --no-describe iscsi:192.0.2.1:::1:"),
        "{script}"
    );
    assert!(script.contains("set keep-san 1"), "{script}");
    let (state, _, _) = fixture.session(&id).await;
    assert_eq!(state, "manual");

    // Scoped payload fetch is authorized by the session token and client address only.
    let (status, body) = fixture
        .scoped_get(&format!("/api/installer/{id}/{token}/boot"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains("sanhook") && body.contains(":install."),
        "{body}"
    );
    assert_eq!(
        fixture
            .scoped_get(
                &format!("/api/installer/{id}/{}/boot", "b".repeat(64)),
                CLIENT_IP
            )
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .scoped_get(&format!("/api/installer/{id}/{token}/boot"), "192.0.2.99")
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    // Manual boots do not have an installer reporter or completion signal.
    let report = format!("/api/installer/{id}/{token}/report");
    assert_eq!(
        fixture
            .scoped(
                &report,
                CLIENT_IP,
                Some(json!({"state": "installing", "progress": 40, "message": "partitioning"}))
            )
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .scoped(
                &report,
                CLIENT_IP,
                Some(json!({"state": "completed", "progress": 100, "message": "installed"}))
            )
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .scoped(
                &report,
                "192.0.2.99",
                Some(json!({"state": "installing", "progress": 50, "message": "foreign"}))
            )
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    // Management listing exposes the session without its boot credential.
    let (status, listed) = fixture
        .management(
            "GET",
            &format!("/api/clients/{client}/installation-sessions"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed[0]["session"]["state"], "manual");
    assert!(listed[0]["session"].get("token").is_none());

    // Cancelling revokes the boot credential; recovery still owns the disk.
    assert_eq!(
        fixture
            .management(
                "POST",
                &format!("/api/installation-sessions/{id}/cancel"),
                None
            )
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        fixture
            .scoped_get(&format!("/api/installer/{id}/{token}/boot"), CLIENT_IP)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (state, _, _) = fixture.session(&id).await;
    assert_eq!(state, "cancelled");
}

/// Prepare a session through the management API and return (id, token).
async fn prepared_session(fixture: &Fixture) -> (String, String) {
    let (status, session) = fixture
        .management(
            "POST",
            &format!("/api/clients/{}/installation-sessions", fixture.client_id),
            Some(json!({"recipe": "interactive", "confirm_erase": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "prepare failed: {session}");
    let id = session["id"].as_str().expect("session id").to_owned();
    let (_, _, token) = fixture.session(&id).await;
    (id, token)
}

#[tokio::test]
async fn installation_sessions_are_denied_when_the_media_revision_changes() {
    let fixture = fixture().await;
    let (id, token) = prepared_session(&fixture).await;

    // Re-uploading the ISO gives the catalog entry a new revision.
    let root = fixture.state.settings.read().await.http.root_dir.clone();
    let media_file = std::path::Path::new(&root).join("installer-media/media-a.iso");
    let replacement = b"replaced installer media";
    std::fs::write(&media_file, replacement).expect("replace media");
    sqlx::query("UPDATE installer_media SET checksum = ?, byte_size = ? WHERE id = 'media-a'")
        .bind(format!("{:x}", Sha256::digest(replacement)))
        .bind(replacement.len() as i64)
        .execute(&fixture.state.db_pool)
        .await
        .expect("catalog revision");

    // Boot dispatch must refuse the changed media instead of booting different bytes.
    let error = InstallationService::new(fixture.state.clone())
        .boot_for_client(&fixture.client_id)
        .await
        .expect_err("changed media must deny boot");
    assert!(
        format!("{error:#}").contains("installation media revision changed"),
        "{error:#}"
    );
    assert_eq!(
        fixture.session(&id).await.0,
        "manual",
        "a denied boot must not advance the session"
    );
    assert_eq!(
        fixture
            .scoped_get(&format!("/api/installer/{id}/{token}/boot"), CLIENT_IP)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn installation_boot_is_denied_when_the_assigned_disk_is_resized() {
    let fixture = fixture().await;
    let (id, token) = prepared_session(&fixture).await;

    fixture
        .backend
        .virtual_size
        .store(DISK_BYTES + 1024 * 1024 * 1024, Ordering::SeqCst);

    let error = InstallationService::new(fixture.state.clone())
        .boot_for_client(&fixture.client_id)
        .await
        .expect_err("a resized disk must deny boot");
    assert!(
        format!("{error:#}").contains("installation disk size changed"),
        "{error:#}"
    );
    assert_eq!(fixture.session(&id).await.0, "manual");
    assert_eq!(
        fixture
            .scoped_get(&format!("/api/installer/{id}/{token}/boot"), CLIENT_IP)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn installation_boot_rejects_a_session_bound_to_a_different_assignment() {
    let fixture = fixture().await;
    sqlx::query("UPDATE clients SET installer_media_id = 'media-linux' WHERE id = ?")
        .bind(&fixture.client_id)
        .execute(&fixture.state.db_pool)
        .await
        .expect("assign linux media");
    // The report source binding is independent of the client's mutable assignment.
    fixture
        .insert_session(
            "drifted-session",
            "media-linux",
            "interactive",
            &"f".repeat(64),
        )
        .await;
    sqlx::query(
        "UPDATE installation_sessions SET source_ip = '192.0.2.99' WHERE id = 'drifted-session'",
    )
    .execute(&fixture.state.db_pool)
    .await
    .expect("drift session target");

    let error = InstallationService::new(fixture.state.clone())
        .boot_for_client(&fixture.client_id)
        .await
        .expect_err("a drifted session must deny boot");
    assert!(
        format!("{error:#}").contains("installation client boot identity changed"),
        "{error:#}"
    );
    assert_eq!(fixture.session("drifted-session").await.0, "installing");
    assert_eq!(
        fixture
            .scoped_get(
                &format!("/api/installer/drifted-session/{}/boot", "f".repeat(64)),
                CLIENT_IP
            )
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn identity_capture_apply_and_delete_are_client_bound_and_reversible() {
    let fixture = fixture().await;
    let client = fixture.identity_client_id.clone();
    let base = format!("/api/clients/{client}/identity");

    // Without a hardware observation the action explains the missing step.
    let (status, body) = fixture
        .management("POST", &format!("{base}/capture"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body.to_string().contains("hardware"),
        "unexpected error: {body}"
    );

    // A direct-master installation client owns no disk and cannot capture identity.
    let (status, body) = fixture
        .management(
            "POST",
            &format!("/api/clients/{}/identity/capture", fixture.client_id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // The preboot inventory hook records the profile this client will be keyed by.
    assert_eq!(
        fixture.inventory("02:00:00:00:00:02", "192.0.2.11").await,
        StatusCode::OK
    );
    let (status, body) = fixture.management("GET", &base, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["profile"]["architecture"], "x86_64");
    assert_eq!(body["profile"]["firmware"], "uefi");
    assert!(body["profile"]["boot_nic_ids"]
        .as_str()
        .unwrap()
        .contains("VEN_8086"));
    assert!(body["cache"].is_null());

    // Capture snapshots the client's own disk and binds it to the observed profile.
    let (status, body) = fixture
        .management("POST", &format!("{base}/capture"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cache"]["state"], "ready");
    assert_eq!(body["cache"]["source_revision"], "diskless/windows-b@rev-1");
    assert_eq!(body["cache"]["dataset"], "diskless/clients/client-b");
    let snapshot = format!(
        "diskless/clients/client-b@{}",
        body["cache"]["snapshot"].as_str().expect("snapshot name")
    );
    assert!(fixture.backend.exists(&snapshot).unwrap());
    assert_eq!(
        fixture.client_disk(&client).await.0.as_deref(),
        Some("diskless/clients/client-b"),
        "capture must not move the client's disk"
    );

    // Apply attaches a replacement disk built from the baseline and keeps the original.
    let (status, body) = fixture
        .management("POST", &format!("{base}/apply"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let replacement = body["cache"]["replacement"]
        .as_str()
        .expect("replacement dataset")
        .to_owned();
    assert_ne!(replacement, "diskless/clients/client-b");
    let (writeback, block_device) = fixture.client_disk(&client).await;
    assert_eq!(writeback.as_deref(), Some(replacement.as_str()));
    assert_eq!(block_device, Some(format!("/dev/zvol/{replacement}")));
    assert!(
        fixture.backend.exists("diskless/clients/client-b").unwrap(),
        "the original client disk is retained for recovery"
    );

    // Another client cannot adopt this baseline, and repeating apply is safe.
    let (status, body) = fixture
        .management(
            "POST",
            &format!("/api/clients/{}/identity/apply", fixture.client_id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        fixture
            .management("POST", &format!("{base}/apply"), None)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        fixture.client_disk(&client).await.0.as_deref(),
        Some(replacement.as_str())
    );

    // Delete restores the original disk and removes the cache and baseline.
    let (status, body) = fixture.management("DELETE", &base, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["cache"].is_null());
    let (writeback, block_device) = fixture.client_disk(&client).await;
    assert_eq!(
        writeback.as_deref(),
        Some("diskless/clients/client-b"),
        "the original disk is restored"
    );
    assert_eq!(
        block_device,
        Some("/dev/zvol/diskless/clients/client-b".to_string())
    );
    assert!(!fixture.backend.exists(&replacement).unwrap());
    assert!(!fixture.backend.exists(&snapshot).unwrap());
}

#[tokio::test]
async fn unattended_linux_payloads_are_recipe_scoped_and_token_bound() {
    let fixture = fixture().await;
    let client = fixture.client_id.clone();
    sqlx::query("UPDATE clients SET installer_media_id = 'media-linux' WHERE id = ?")
        .bind(&client)
        .execute(&fixture.state.db_pool)
        .await
        .expect("assign linux media");

    let token = "c".repeat(64);
    fixture
        .insert_session("linux-session", "media-linux", "ubuntu", &token)
        .await;
    let base = format!("/api/installer/linux-session/{token}");

    // The boot script hands the client nothing but scoped, token-bearing URLs.
    let (status, boot) = fixture.scoped_get(&format!("{base}/boot"), CLIENT_IP).await;
    assert_eq!(status, StatusCode::OK, "{boot}");
    assert!(
        boot.contains("boot=casper")
            && boot.contains("autoinstall ds=nocloud-net;s=")
            && boot.contains(&format!("{base}/")),
        "{boot}"
    );
    assert!(boot.contains(&format!(
        "sanhook --drive 0x80 iscsi:192.0.2.1:::0:{TARGET_IQN}"
    )));

    // Cloud-init metadata is rendered for this session and client only.
    let (status, user_data) = fixture
        .scoped_get(&format!("{base}/user-data"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK, "{user_data}");
    assert!(user_data.contains("autoinstall:") && user_data.contains("username: operator"));
    assert!(user_data.contains(&format!("password: '$6$salt${}'", "a".repeat(86))));
    assert!(user_data.contains(
        "/dev/disk/by-path/ip-192.0.2.1:3260-iscsi-iqn.2026-10.test:client-a:install-lun-0"
    ));
    assert!(user_data.contains(&format!("{base}/disk-gate.sh")));
    assert!(user_data.contains(&format!("{base}/linux-finalize.sh")));
    assert!(user_data.contains(&format!("{base}/report")));
    assert!(
        user_data.contains("packages: [open-iscsi, curl]"),
        "the installed OS needs curl for the verification reporter"
    );

    let (status, meta_data) = fixture
        .scoped_get(&format!("{base}/meta-data"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(meta_data.contains("instance-id: linux-session"));

    // The disk gate carries the exact expected byte size and report URL.
    let (status, gate) = fixture
        .scoped_get(&format!("{base}/disk-gate.sh"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK, "{gate}");
    assert!(gate.contains(&DISK_BYTES.to_string()), "{gate}");
    assert!(gate.contains(TARGET_IQN) && gate.contains(&format!("{base}/report")));
    assert!(gate.contains("iqn.2026-01.client:client.client-a"));

    let (status, finalize) = fixture
        .scoped_get(&format!("{base}/linux-finalize.sh"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(finalize.contains("/api/pxe/installation-verifications"));
    assert!(finalize.contains("diskless-verify-boot.service"));
    assert!(finalize.contains("--retry 3 --retry-connrefused"));
    assert!(finalize.contains("systemctl poweroff --no-block"));
    assert!(!finalize.contains("python3"));
    assert!(!finalize.contains("$6$salt$"));

    // The cataloged Linux ISO streams over the same scoped credential.
    let (status, media) = fixture
        .scoped_get(&format!("{base}/media.iso"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(media, "synthetic installer media");

    // Recipe scoping and credential binding are enforced on the same route.
    assert_eq!(
        fixture
            .scoped_get(&format!("{base}/ks.cfg"), CLIENT_IP)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .scoped_get(
                &format!("/api/installer/linux-session/{}/boot", "d".repeat(64)),
                CLIENT_IP
            )
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    // Progress reporting uses the same session and is clamped to forward movement.
    assert_eq!(
        fixture
            .scoped(
                &format!("{base}/report"),
                CLIENT_IP,
                Some(
                    json!({"state": "installing", "progress": 55, "message": "installing packages"})
                )
            )
            .await
            .0,
        StatusCode::OK
    );
    let (state, progress, _) = fixture.session("linux-session").await;
    assert_eq!((state.as_str(), progress), ("installing", 55));
}

#[tokio::test]
async fn draft_and_verifying_images_cannot_be_assigned_from_the_client_api() {
    let fixture = fixture().await;
    let now = Utc::now();
    let images = ImageRepository::new(fixture.state.db_pool.clone());
    images
        .insert(&Image {
            id: "draft-image".into(),
            name: "diskless/draft".into(),
            kind: ImageKind::Master,
            os_type: OsType::Windows,
            size_gb: 20,
            path: std::path::PathBuf::from("/dev/zvol/diskless/draft"),
            format: ImageFormat::Raw,
            status: "draft".into(),
            description: None,
            parent_id: None,
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("draft image");
    let (status, body) = fixture
        .management(
            "PUT",
            &format!("/api/clients/{}", fixture.client_id),
            Some(json!({ "master": "diskless/draft" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let message = body["message"]
        .as_str()
        .or_else(|| body["error"].as_str())
        .expect("error message");
    assert!(message.contains("image factory"), "{body}");
}

/// An automatically assigned image must be bootable: the client gets a private
/// clone of a snapshot, never the image itself.
#[tokio::test]
async fn opt_in_assignment_gives_the_client_a_bootable_clone() {
    let fixture = fixture().await;
    // The assignment refreshes DHCP, which would reach the host's service.
    fixture.state.settings.write().await.dhcp.enabled = false;
    let client = fixture.client_id.clone();
    let checksum: String =
        sqlx::query_scalar("SELECT checksum FROM installer_media WHERE id = 'media-a'")
            .fetch_one(&fixture.state.db_pool)
            .await
            .expect("catalog checksum");
    let now = Utc::now().to_rfc3339();
    sqlx::query("INSERT INTO installation_sessions (id,client_id,kind,recipe,media_id,media_checksum,image_name,size_gb,published_image_id,target_iqn,assign_on_ready,assignment_state,state,progress,cleanup_state,token,config_json,source_ip,firmware,created_at,updated_at) VALUES ('assign-session',?,'factory','windows','media-a',?,'diskless/windows-b',20,'image-b','iqn.2024-01.com.diskless:install.abcdef123456',1,'pending','published',100,'pending','','{}',?,'uefi',?,?)")
        .bind(&client)
        .bind(&checksum)
        .bind(CLIENT_IP)
        .bind(&now)
        .bind(&now)
        .execute(&fixture.state.db_pool)
        .await
        .expect("published session");
    // The open session still reserves the client.
    assert!(
        sqlx::query("UPDATE clients SET snapshot='diskless/windows-b@rev-1' WHERE id=?")
            .bind(&client)
            .execute(&fixture.state.db_pool)
            .await
            .is_err()
    );

    InstallationService::new(fixture.state.clone())
        .resume_published_cleanup("assign-session".into());
    let mut assignment = (String::new(), None::<String>);
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assignment = sqlx::query_as(
            "SELECT assignment_state,assignment_error FROM installation_sessions WHERE id='assign-session'",
        )
        .fetch_one(&fixture.state.db_pool)
        .await
        .expect("session state");
        if assignment.0 != "pending" {
            break;
        }
    }
    assert_eq!(assignment, ("applied".to_string(), None));

    let (master, snapshot, writeback): (String, Option<String>, Option<String>) =
        sqlx::query_as("SELECT master,snapshot,writeback FROM clients WHERE id=?")
            .bind(&client)
            .fetch_one(&fixture.state.db_pool)
            .await
            .expect("assigned client");
    assert_eq!(master, "diskless/windows-b");
    assert_eq!(snapshot.as_deref(), Some("diskless/windows-b@installed"));
    let writeback = writeback.expect("private clone");
    assert_eq!(
        fixture.backend.clone_origin(&writeback).unwrap().as_deref(),
        Some("diskless/windows-b@installed")
    );
}

#[tokio::test]
async fn an_assignment_interrupted_by_a_restart_is_reported() {
    let fixture = fixture().await;
    let now = Utc::now().to_rfc3339();
    sqlx::query("INSERT INTO installation_sessions (id,client_id,kind,recipe,image_name,size_gb,published_image_id,assign_on_ready,assignment_state,state,progress,cleanup_state,closed_at,token,config_json,source_ip,firmware,created_at,updated_at) VALUES ('stopped',?,'factory','windows','diskless/windows-b',20,'image-b',1,'pending','published',100,'complete',?,'','{}',?,'uefi',?,?)")
        .bind(&fixture.client_id)
        .bind(&now)
        .bind(CLIENT_IP)
        .bind(&now)
        .bind(&now)
        .execute(&fixture.state.db_pool)
        .await
        .expect("closed session");
    crate::persistence::repositories::installation::InstallationRepository::new(
        fixture.state.db_pool.clone(),
    )
    .fail_interrupted_assignments()
    .await
    .expect("report interrupted assignment");
    let (state, error): (String, Option<String>) = sqlx::query_as(
        "SELECT assignment_state,assignment_error FROM installation_sessions WHERE id='stopped'",
    )
    .fetch_one(&fixture.state.db_pool)
    .await
    .expect("session state");
    assert_eq!(state, "failed");
    assert!(error.is_some());
}

#[tokio::test]
async fn winpe_adaptation_selects_a_checksummed_catalog_driver_bundle() {
    let fixture = fixture().await;
    let token = "e".repeat(64);
    fixture
        .insert_session("windows-adapt", "media-a", "windows", &token)
        .await;

    // Only cataloged packages are eligible; the fixture writes one signed,
    // network-class package matching the reported boot NIC hardware ID.
    let package_id = "8b5b0f6e-5d5a-4c1f-9a52-0f6f2b6e6f01";
    let root = fixture_root(&fixture).await;
    let servicer = root.join("tools/windows-servicer/diskless-windows-servicer.exe");
    std::fs::create_dir_all(servicer.parent().expect("servicer directory")).expect("servicer dir");
    std::fs::write(&servicer, b"synthetic servicer").expect("servicer binary");
    std::fs::write(
        servicer.with_file_name("diskless-windows-servicer-gui.exe"),
        b"synthetic window",
    )
    .expect("desktop window");
    let catalog = root.join("pxe/network-drivers");
    let package = catalog.join("drivers").join(package_id);
    std::fs::create_dir_all(&package).expect("package directory");
    std::fs::write(
        package.join("nic.inf"),
        "[Version]\nSignature=\"$Windows NT$\"\nClass=Net\nClassGuid={4d36e972-e325-11ce-bfc1-08002be10318}\nProvider=%Vendor%\nCatalogFile=nic.cat\n[Manufacturer]\n%Vendor%=Vendor,NTamd64\n[Vendor.NTamd64]\n%Device%=Install,PCI\\VEN_8086&DEV_15F3\n[Install.NT.Services]\nAddService=NetKVM,2,NicInstall\n[Strings]\nVendor=\"Vendor\"\nDevice=\"Test NIC\"\n",
    )
    .expect("inf");
    std::fs::write(package.join("nic.cat"), "synthetic catalog").expect("catalog file");
    std::fs::write(
        catalog.join("index.json"),
        serde_json::to_vec(&json!({
            "version": 2,
            "drivers": [{
                "id": package_id,
                "name": "Test NIC",
                "inf_files": ["nic.inf"],
                "architectures": ["x64"],
                "hardware_ids": ["PCI\\VEN_8086&DEV_15F3"],
                "catalog_files": ["nic.cat"],
                "imported_at": "2026-01-01T00:00:00Z"
            }]
        }))
        .expect("catalog json"),
    )
    .expect("catalog");

    let base = format!("/api/installer/windows-adapt/{token}");
    let instance = r"PCI\VEN_8086&DEV_15F3&SUBSYS_00018086&REV_01\4&1234&0&10";
    for invalid in [
        r"PCI\VEN_10EC&DEV_8125\4&1234&0&10",
        r"PCI\VEN_8086&DEV_15F3\",
    ] {
        let (status, _) = fixture
            .scoped(
                &format!("{base}/adaptation"),
                CLIENT_IP,
                Some(json!({
                    "boot_nic_ids": [r"PCI\VEN_8086&DEV_15F3"],
                    "boot_nic_instance_id": invalid,
                    "boot_nic_mac": "02:00:00:00:00:01"
                })),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, body) = fixture
        .scoped(
            &format!("{base}/adaptation"),
            CLIENT_IP,
            Some(json!({
                "boot_nic_ids": ["PCI\\VEN_8086&DEV_15F3"],
                "boot_nic_instance_id": instance,
                "boot_nic_mac": "02:00:00:00:00:01"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let manifest: Value = serde_json::from_str(&body).expect("manifest json");
    assert_eq!(
        manifest["boot_arm"]["expected_boot_nic_instances"],
        json!([instance])
    );
    // WinPE captures live PCI identity, but still needs a boot-critical
    // driver binding in the resulting image.
    assert_eq!(manifest["boot_arm"]["require_boot_nic_identity"], false);
    assert_eq!(manifest["boot_arm"]["require_boot_nic_binding"], true);
    assert_eq!(manifest["boot_arm"]["clear_paging_files"], true);
    assert_eq!(manifest["driver_packages"], json!([package_id]));
    assert_eq!(manifest["saved_cards"], json!([]));
    assert_eq!(manifest["reporter"]["installation_verification"], true);
    assert!(manifest["reporter"].get("client_id").is_none());
    let checksum = manifest["driver_bundle_sha256"]
        .as_str()
        .expect("bundle checksum")
        .to_owned();
    let expected_bytes = manifest["driver_bundle_bytes"]
        .as_u64()
        .expect("bundle size");
    assert!(manifest["driver_bundle_url"]
        .as_str()
        .is_some_and(|url| url.ends_with(&format!("{base}/adaptation/drivers.zip"))));
    assert_eq!(manifest["servicer_bytes"], json!(18));
    assert_eq!(
        manifest["servicer_sha256"],
        json!(format!("{:x}", Sha256::digest(b"synthetic servicer")))
    );
    assert!(manifest["servicer_url"]
        .as_str()
        .is_some_and(|url| url.ends_with(&format!("{base}/servicer.exe"))));

    let (status, bundle) = fixture
        .scoped_get_bytes(&format!("{base}/adaptation/drivers.zip"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bundle.len() as u64, expected_bytes);
    assert_eq!(format!("{:x}", Sha256::digest(&bundle)), checksum);
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bundle)).expect("zip archive");
    let names = (0..archive.len())
        .map(|index| {
            archive
                .by_index(index)
                .expect("zip entry")
                .name()
                .expect("entry name")
                .into_owned()
        })
        .collect::<Vec<_>>();
    assert!(
        names.contains(&format!("{package_id}/nic.inf")),
        "{names:?}"
    );

    let (status, executable) = fixture
        .scoped_get_bytes(&format!("{base}/servicer.exe"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(executable, b"synthetic servicer");
    let gui_url = manifest["servicer_gui_url"].as_str().expect("window URL");
    assert!(gui_url.ends_with(&format!("{base}/servicer-gui.exe")));
    assert_eq!(
        manifest["servicer_gui_sha256"],
        json!(format!("{:x}", Sha256::digest(b"synthetic window")))
    );
    let (status, window) = fixture
        .scoped_get_bytes(&format!("{base}/servicer-gui.exe"), CLIENT_IP)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(window, b"synthetic window");
    assert_eq!(
        fixture
            .scoped_get_bytes(&format!("{base}/servicer-gui.exe"), "192.0.2.99")
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    // The same scoped route rejects another client's address and a wrong token.
    assert_eq!(
        fixture
            .scoped_get_bytes(&format!("{base}/adaptation/drivers.zip"), "192.0.2.99")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .scoped_get_bytes(&format!("{base}/servicer.exe"), "192.0.2.99")
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        fixture
            .scoped_get_bytes(
                &format!(
                    "/api/installer/windows-adapt/{}/adaptation/drivers.zip",
                    "f".repeat(64)
                ),
                CLIENT_IP
            )
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn winpe_adaptation_lists_the_saved_cards_except_its_own() {
    use crate::application::saved_network_cards::tests::store_card;
    let fixture = fixture().await;
    let token = "e".repeat(64);
    fixture
        .insert_session("saved-cards", "media-a", "windows", &token)
        .await;
    let pool = &fixture.state.db_pool;
    let own = r"PCI\VEN_8086&DEV_15F3\4&1234&0&10";
    let own_card = store_card(pool, own, "Intel").await;
    let other = store_card(pool, r"PCI\VEN_10EC&DEV_8125\01000000684CE00000", "Realtek").await;
    sqlx::query("UPDATE installation_sessions SET config_json = json_set(config_json, '$.saved_network_cards', json(?)) WHERE id = 'saved-cards'")
        .bind(json!([own_card, other]).to_string())
        .execute(pool)
        .await
        .unwrap();

    let base = format!("/api/installer/saved-cards/{token}");
    let (status, body) = fixture
        .scoped(
            &format!("{base}/adaptation"),
            CLIENT_IP,
            Some(json!({
                "boot_nic_ids": [r"PCI\VEN_8086&DEV_15F3"],
                "boot_nic_instance_id": own,
                "boot_nic_mac": "02:00:00:00:00:01"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let manifest: Value = serde_json::from_str(&body).unwrap();
    let cards = manifest["saved_cards"].as_array().unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["name"], "Realtek");
    assert_eq!(cards[0]["inf_sha256"], "ab");
    assert_eq!(
        cards[0]["boot_arm"]["expected_boot_nic_groups"],
        json!([[r"PCI\VEN_10EC&DEV_8125"]])
    );
    assert_eq!(cards[0]["boot_arm"]["boot_driver_inf_sha256"], "ab");
    // Without a catalog driver, Windows' own driver is used.
    assert!(cards[0].get("driver_bundle_url").is_none());
    let (status, _) = fixture
        .scoped_get_bytes(
            &format!("{base}/adaptation/cards/{other}/drivers.zip"),
            CLIENT_IP,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// A session that stopped without cleaning up (deadline expiry, installer
/// failure) must be closable by an administrator once the client is off,
/// removing its draft image and session-owned target.
#[tokio::test]
async fn stopped_session_cleanup_removes_the_draft_and_closes_the_session() {
    let fixture = fixture().await;
    let (id, _token) = prepared_session(&fixture).await;
    let service = InstallationService::new(fixture.state.clone());
    let session = service
        .repository
        .get(&id)
        .await
        .expect("session lookup")
        .expect("session");
    assert_eq!(session.state, "manual");
    let draft = session.draft_image_id.clone().expect("draft image");
    service
        .repository
        .transition(
            &session,
            "recovery_required",
            session.progress,
            "Installation phase deadline expired; verify the client is powered off before cleanup",
        )
        .await
        .expect("deadline transition");

    let (status, error) = fixture
        .management(
            "POST",
            &format!("/api/installation-sessions/{id}/close-recovery"),
            None,
        )
        .await;

    assert_eq!(status, StatusCode::OK, "close recovery failed: {error}");
    assert_eq!(fixture.session(&id).await.0, "completed");
    let remaining: Option<String> = sqlx::query_scalar("SELECT id FROM images WHERE id = ?")
        .bind(&draft)
        .fetch_optional(&fixture.state.db_pool)
        .await
        .expect("image lookup");
    assert_eq!(remaining, None, "the session draft must be removed");
    assert!(
        fixture
            .iscsi
            .target
            .lock()
            .expect("target lock")
            .as_ref()
            .is_none_or(|target| target.target_iqn != session.target_iqn),
        "the session target must be removed"
    );
}

/// An interrupted cleanup that removed the session target but left its LUN
/// backstores must still release them; a leftover backstore keeps the draft
/// zvol open, so the draft could never be destroyed.
#[tokio::test]
async fn stopped_session_cleanup_releases_orphaned_lun_backstores() {
    let fixture = fixture().await;
    let (id, _token) = prepared_session(&fixture).await;
    let service = InstallationService::new(fixture.state.clone());
    let session = service
        .repository
        .get(&id)
        .await
        .expect("session lookup")
        .expect("session");
    let short = session
        .target_iqn
        .rsplit_once(":install.")
        .map(|(_, short)| short.to_owned())
        .expect("installation target naming");
    // The target was deleted by an earlier attempt; only the backstores remain.
    *fixture.iscsi.target.lock().expect("target lock") = None;
    service
        .repository
        .transition(
            &session,
            "recovery_required",
            session.progress,
            "Installation phase deadline expired; verify the client is powered off before cleanup",
        )
        .await
        .expect("deadline transition");

    let (status, error) = fixture
        .management(
            "POST",
            &format!("/api/installation-sessions/{id}/close-recovery"),
            None,
        )
        .await;

    assert_eq!(status, StatusCode::OK, "close recovery failed: {error}");
    let removed = fixture
        .iscsi
        .removed_backstores
        .lock()
        .expect("backstore log")
        .clone();
    for expected in [format!("install_{short}"), format!("install_media_{short}")] {
        assert!(
            removed.contains(&expected),
            "{expected} was not released: {removed:?}"
        );
    }
    assert_eq!(fixture.session(&id).await.0, "completed");
}

/// Published cleanup must release the session's installer target and its
/// backstores; a leftover target keeps the published VOLUME and the
/// installer-media backstore in LIO after the session is closed.
#[tokio::test]
async fn published_cleanup_releases_the_session_target_and_backstores() {
    let fixture = fixture().await;
    let client = fixture.client_id.clone();
    let checksum: String =
        sqlx::query_scalar("SELECT checksum FROM installer_media WHERE id = 'media-a'")
            .fetch_one(&fixture.state.db_pool)
            .await
            .expect("catalog checksum");
    let now = Utc::now().to_rfc3339();
    sqlx::query("INSERT INTO installation_sessions (id,client_id,kind,recipe,media_id,media_checksum,image_name,size_gb,published_image_id,target_iqn,assign_on_ready,assignment_state,state,progress,cleanup_state,token,config_json,source_ip,firmware,created_at,updated_at) VALUES ('published-session',?,'factory','windows','media-a',?,'diskless/windows-b',20,'image-b','iqn.2024-01.com.diskless:install.abcdef123456',0,'not_requested','published',100,'pending','','{}',?,'uefi',?,?)")
        .bind(&client)
        .bind(&checksum)
        .bind(CLIENT_IP)
        .bind(&now)
        .bind(&now)
        .execute(&fixture.state.db_pool)
        .await
        .expect("published session");

    InstallationService::new(fixture.state.clone())
        .resume_published_cleanup("published-session".into());
    let mut closed = false;
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let closed_at: Option<String> =
            sqlx::query_scalar("SELECT closed_at FROM installation_sessions WHERE id = ?")
                .bind("published-session")
                .fetch_one(&fixture.state.db_pool)
                .await
                .expect("session row");
        if closed_at.is_some() {
            closed = true;
            break;
        }
    }
    assert!(closed, "published cleanup did not finish");
    let removed = fixture
        .iscsi
        .removed_backstores
        .lock()
        .expect("backstore log")
        .clone();
    for expected in ["install_abcdef123456", "install_media_abcdef123456"] {
        assert!(
            removed.contains(&expected.to_string()),
            "{expected} was not released: {removed:?}"
        );
    }
}

/// A cleanup failure is recorded on the session without replacing the real
/// error with a rejected same-state transition.
#[tokio::test]
async fn cleanup_failure_is_recorded_without_a_state_transition() {
    let fixture = fixture().await;
    let (id, _token) = prepared_session(&fixture).await;
    let service = InstallationService::new(fixture.state.clone());
    let session = service
        .repository
        .get(&id)
        .await
        .expect("session lookup")
        .expect("session");
    service
        .repository
        .transition(&session, "recovery_required", session.progress, "deadline")
        .await
        .expect("deadline transition");

    service
        .repository
        .record_cleanup_failure(&id, "Draft cleanup failed; resources remain reserved")
        .await
        .expect("failure recorded");

    let (state, _, _) = fixture.session(&id).await;
    assert_eq!(
        state, "recovery_required",
        "cleanup failure keeps the session stopped"
    );
    let (error, cleanup_state): (Option<String>, String) =
        sqlx::query_as("SELECT error, cleanup_state FROM installation_sessions WHERE id = ?")
            .bind(&id)
            .fetch_one(&fixture.state.db_pool)
            .await
            .expect("session row");
    assert_eq!(
        error.as_deref(),
        Some("Draft cleanup failed; resources remain reserved")
    );
    assert_eq!(cleanup_state, "failed");
    let events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM installation_events WHERE session_id = ? AND message = ?",
    )
    .bind(&id)
    .bind("Draft cleanup failed; resources remain reserved")
    .fetch_one(&fixture.state.db_pool)
    .await
    .expect("events");
    assert_eq!(events, 1);
}

/// A failed preparation whose rollback already removed the draft image must
/// still be closable: retrying cleanup has to be safe for resources that are
/// already gone.
#[tokio::test]
async fn failed_session_whose_rollback_already_removed_the_draft_can_be_closed() {
    let fixture = fixture().await;
    let (id, _token) = prepared_session(&fixture).await;
    let now = Utc::now().to_rfc3339();
    sqlx::query("UPDATE installation_sessions SET state='failed', error=?, cleanup_state='complete', closed_at=?, token='', updated_at=? WHERE id=?")
        .bind("Session target creation failed; preparation rollback was attempted")
        .bind(&now)
        .bind(&now)
        .bind(&id)
        .execute(&fixture.state.db_pool)
        .await
        .expect("failed session");
    // The rollback removed the private draft and its dataset.
    let removed = sqlx::query("DELETE FROM images WHERE id = (SELECT draft_image_id FROM installation_sessions WHERE id = ?)")
        .bind(&id)
        .execute(&fixture.state.db_pool)
        .await
        .expect("removed draft")
        .rows_affected();
    assert_eq!(removed, 1, "the draft row must be gone before cleanup");

    let (status, error) = fixture
        .management(
            "POST",
            &format!("/api/installation-sessions/{id}/close-recovery"),
            None,
        )
        .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "closing an already-rolled-back failure must succeed: {error}"
    );
}

/// A configured TLS certificate must not move WinPE payloads onto `https://`:
/// the generated Apache vhost serves boot files over plain HTTP, so an https
/// URL fails the TLS handshake before wimboot is ever downloaded.
#[tokio::test]
async fn windows_boot_payload_uses_the_plain_http_boot_server() {
    let fixture = fixture().await;
    fixture.state.settings.write().await.http.tls_enabled = true;
    let token = "f".repeat(64);
    fixture
        .insert_session("windows-plain-http", "media-a", "windows", &token)
        .await;

    let (status, script) = fixture
        .scoped_get(
            &format!("/api/installer/windows-plain-http/{token}/boot"),
            CLIENT_IP,
        )
        .await;

    assert_eq!(status, StatusCode::OK, "{script}");
    // WinPE kernel and initrd come from the Apache boot vhost, while the
    // scoped payloads come from the enrollment listener that serves them.
    assert!(
        script.contains("kernel http://192.0.2.1:8080/boot/winpe/wimboot"),
        "{script}"
    );
    assert!(
        script.contains("initrd --name boot.wim http://192.0.2.1:8080/boot/winpe/boot.wim boot.wim"),
        "installer WIM must be presented to wimboot as boot.wim, matching the BCD ramdisk path: {script}"
    );
    assert!(
        script.contains("initrd http://192.0.2.1:4237/api/installer/windows-plain-http/"),
        "{script}"
    );
    // WinPE boots without the firmware iSCSI disk so startup does not wait on
    // a slow SAN hook; the scoped installer script logs in to the target.
    assert!(!script.contains("sanhook"), "{script}");
    assert!(
        !script.contains("https://"),
        "WinPE payloads must stay on the plain HTTP vhost: {script}"
    );
}

#[tokio::test]
async fn linux_client_download_serves_the_published_file() {
    let fixture = fixture().await;
    let path =
        crate::infrastructure::pxe::linux_client_tools::program_path(&fixture_root(&fixture).await);
    let url = "/api/pxe/diskless-client/download";
    assert_eq!(
        fixture.scoped_get_bytes(url, CLIENT_IP).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let program = vec![0xA5; 200 * 1024];
    std::fs::write(path, &program).unwrap();
    assert_eq!(
        fixture.scoped_get_bytes(url, CLIENT_IP).await,
        (StatusCode::OK, program)
    );
}

async fn fixture_root(fixture: &Fixture) -> std::path::PathBuf {
    std::path::PathBuf::from(&fixture.state.settings.read().await.http.root_dir)
}
