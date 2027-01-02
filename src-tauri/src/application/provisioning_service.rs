use crate::{
    domain::{
        storage::{ClientStorageSpec, StorageSource},
        BootMode, Client, ClientId, CreateClient,
    },
    infrastructure::dhcp::{BootReservation, BootReservationPublisher},
    persistence::ClientRepository,
};
use anyhow::{bail, Context, Result};
use std::sync::Arc;

use super::{image_service::ImageService, StorageService};

fn boot_reservation(
    client: &Client,
    server_ip: &str,
    storage_spec: &ClientStorageSpec,
    boot_file: Option<&'static str>,
) -> BootReservation {
    BootReservation {
        client_name: client.name.clone(),
        computer_name: crate::infrastructure::pxe::derive_computer_name(&client.name),
        mac: client.mac.to_string(),
        ip: client.ip.to_string(),
        target_iqn: client
            .target_iqn
            .clone()
            .unwrap_or_else(|| storage_spec.target_iqn.clone()),
        server_ip: server_ip.to_owned(),
        chap: storage_spec.chap.clone(),
        super_boot: None,
        assigned_windows: false,
        boot_file,
    }
}

/// Another client already has this name, MAC or IP address. The message names
/// the taken value, so it is safe and useful to show to the administrator.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ClientIdentityTaken(String);

/// Another client already boots the image itself. Two machines cannot write to
/// one disk, so the image has to be assigned through a snapshot.
#[derive(Debug, thiserror::Error)]
#[error("Image '{image}' is already used without a snapshot by client '{client}'. Only one client can use an image directly; choose a snapshot of it instead.")]
pub struct DirectImageInUse {
    image: String,
    client: String,
}

fn pending_test_client_is_unprovisioned(client: &Client) -> bool {
    client.master == "pending"
        && client.snapshot.is_none()
        && client.block_store.is_none()
        && client.block_device.is_none()
        && client.target_iqn.is_none()
        && client.writeback.is_none()
        && client.mode == BootMode::Normal
}

/// Validate a designated test client before the API creates or reads CHAP
/// credentials. The provisioning method repeats this check at the side-effect
/// boundary.
pub fn validate_pending_boot_test_client(
    client: &Client,
    candidate_master: &str,
    candidate_snapshot: &str,
) -> Result<()> {
    let already_assigned = client.master == candidate_master
        && client.snapshot.as_deref() == Some(candidate_snapshot)
        && client.block_store.is_some()
        && client.block_device.is_some()
        && client.target_iqn.is_some()
        && client.writeback.is_some();
    if already_assigned || pending_test_client_is_unprovisioned(client) {
        Ok(())
    } else {
        bail!("only an unprovisioned pending client can be designated for a Windows boot test");
    }
}

fn private_candidate_source(spec: &ClientStorageSpec, client: &Client, snapshot: &str) -> bool {
    matches!(&spec.source, StorageSource::Snapshot(source) if source == snapshot)
        && spec.client_id == client.id.as_str()
        && spec.client_name == client.name
}

/// Authoritative client creation transaction.
///
/// Infrastructure is created before persistence and is removed if the
/// database write fails. Existing/shared ZFS volumes remain protected by the
/// ownership semantics carried in `ClientStorage`.
#[derive(Clone)]
pub struct ProvisioningService {
    storage: Arc<StorageService>,
    clients: ClientRepository,
    images: ImageService,
    boot: Arc<dyn BootReservationPublisher>,
}

impl ProvisioningService {
    pub fn new(
        storage: Arc<StorageService>,
        clients: ClientRepository,
        images: ImageService,
        boot: Arc<dyn BootReservationPublisher>,
    ) -> Self {
        Self {
            storage,
            clients,
            images,
            boot,
        }
    }

    pub async fn create_client(
        &self,
        request: CreateClient,
        storage_spec: ClientStorageSpec,
        server_ip: &str,
    ) -> Result<Client> {
        let service = self.clone();
        let server_ip = server_ip.to_owned();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(service.create_client_blocking(request, storage_spec, &server_ip))
        })
        .await
        .context("client provisioning worker failed")?
    }

    /// Assign only an empty enrollment placeholder to a disposable Windows
    /// boot-test clone. Repeating the same assignment republishes its boot
    /// reservation without creating another writable clone.
    pub async fn assign_pending_boot_test_client(
        &self,
        client_id: &str,
        candidate_master: &str,
        candidate_snapshot: &str,
        storage_spec: ClientStorageSpec,
        server_ip: &str,
        boot_file: Option<&'static str>,
    ) -> Result<Client> {
        let service = self.clone();
        let client_id = client_id.to_owned();
        let candidate_master = candidate_master.to_owned();
        let candidate_snapshot = candidate_snapshot.to_owned();
        let server_ip = server_ip.to_owned();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(service.assign_pending_boot_test_client_blocking(
                &client_id,
                &candidate_master,
                &candidate_snapshot,
                storage_spec,
                &server_ip,
                boot_file,
            ))
        })
        .await
        .context("boot-test client provisioning worker failed")?
    }

    async fn assign_pending_boot_test_client_blocking(
        &self,
        client_id: &str,
        candidate_master: &str,
        candidate_snapshot: &str,
        storage_spec: ClientStorageSpec,
        server_ip: &str,
        boot_file: Option<&'static str>,
    ) -> Result<Client> {
        let id = ClientId::from_string(client_id.to_owned())?;
        let mut client = self
            .clients
            .find_by_id(&id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("test client not found: {client_id}"))?;
        if !private_candidate_source(&storage_spec, &client, candidate_snapshot) {
            bail!("boot-test storage does not match the designated client and candidate snapshot");
        }

        validate_pending_boot_test_client(&client, candidate_master, candidate_snapshot)?;
        let assigned = client.master == candidate_master
            && client.snapshot.as_deref() == Some(candidate_snapshot)
            && client.block_store.is_some()
            && client.block_device.is_some()
            && client.target_iqn.is_some()
            && client.writeback.is_some();
        if assigned {
            let reservation = boot_reservation(&client, server_ip, &storage_spec, boot_file);
            self.boot.publish(&reservation).await?;
            return Ok(client);
        }
        let storage = self
            .storage
            .create_client_storage(&storage_spec)
            .with_context(|| {
                format!(
                    "failed to provision boot-test storage for '{}'",
                    client.name
                )
            })?;
        client.master = candidate_master.to_owned();
        client.snapshot = Some(candidate_snapshot.to_owned());
        client.block_store = Some(storage.backstore().to_owned());
        client.block_device = Some(storage.block_device().display().to_string());
        client.target_iqn = Some(storage.target_iqn().to_owned());
        client.writeback = Some(storage.dataset().to_owned());
        if let Some(chap) = &storage_spec.chap {
            client.chap_user = Some(chap.username.clone());
            client.chap_secret = Some(chap.password.clone());
            client.chap_enabled = true;
        }
        client.mark_ready();

        let reservation = boot_reservation(&client, server_ip, &storage_spec, boot_file);
        if let Err(error) = self.boot.publish(&reservation).await {
            let rollback = self.storage.destroy_client_storage(&storage);
            return match rollback {
                Ok(()) => Err(error).context("failed to publish boot-test client reservation"),
                Err(rollback_error) => Err(anyhow::anyhow!(
                    "failed to publish boot-test client reservation: {error}; storage rollback also failed: {rollback_error}"
                )),
            };
        }
        if let Err(error) = self.clients.update(&client).await {
            let boot_rollback = self.boot.remove(&reservation).await.err();
            let storage_rollback = self.storage.destroy_client_storage(&storage).err();
            let mut message = format!("failed to persist boot-test client assignment: {error}");
            if let Some(error) = boot_rollback {
                message.push_str(&format!(
                    "; boot configuration rollback also failed: {error:#}"
                ));
            }
            if let Some(error) = storage_rollback {
                message.push_str(&format!("; storage rollback also failed: {error}"));
            }
            bail!(message);
        }
        Ok(client)
    }

    async fn create_client_blocking(
        &self,
        request: CreateClient,
        mut storage_spec: ClientStorageSpec,
        server_ip: &str,
    ) -> Result<Client> {
        let mut client = Client::create(request)?;

        if self.clients.exists_by_name(&client.name).await? {
            return Err(ClientIdentityTaken(format!(
                "Client name already exists: {}",
                client.name
            ))
            .into());
        }
        if self.clients.exists_by_mac(&client.mac).await? {
            return Err(ClientIdentityTaken(format!(
                "Client MAC address already exists: {}",
                client.mac
            ))
            .into());
        }
        if self.clients.exists_by_ip(&client.ip).await? {
            return Err(ClientIdentityTaken(format!(
                "Client IP address already exists: {}",
                client.ip
            ))
            .into());
        }

        let _master_guard = match &storage_spec.source {
            StorageSource::ExistingVolume(dataset) => {
                let guard = self.images.lock_direct_assignment(dataset).await?;
                if let Some(client) = self.clients.direct_image_user(dataset).await? {
                    return Err(DirectImageInUse {
                        image: dataset.clone(),
                        client,
                    }
                    .into());
                }
                Some(guard)
            }
            _ => None,
        };
        storage_spec.client_id = client.id.to_string();
        let (storage, baseline) = self
            .storage
            .create_measured_client_storage(&storage_spec, client.keep_writeback)
            .with_context(|| format!("failed to provision storage for client '{}'", client.name))?;

        client.block_store = Some(storage.backstore().to_string());
        client.block_device = Some(storage.block_device().display().to_string());
        client.target_iqn = Some(storage.target_iqn().to_string());
        // Persist the writeback dataset so inspection and repair can
        // rebuild the spec. Only snapshot clones own one. Note
        // `block_store` is the LIO backstore NAME, not a device path:
        // reconciliation rebuilds LUN specs from it.
        if matches!(
            storage.source,
            crate::domain::storage::StorageSource::Snapshot(_)
        ) {
            client.writeback = Some(storage.dataset().to_string());
        }
        if let Some(chap) = &storage_spec.chap {
            client.chap_user = Some(chap.username.clone());
            client.chap_secret = Some(chap.password.clone());
            client.chap_enabled = true;
        }

        client.mark_ready();

        let reservation = BootReservation {
            client_name: client.name.clone(),
            computer_name: crate::infrastructure::pxe::derive_computer_name(&client.name),
            mac: client.mac.to_string(),
            ip: client.ip.to_string(),
            target_iqn: storage.target_iqn().to_string(),
            server_ip: server_ip.to_string(),
            // The provisioned menu must carry the same credentials the
            // target enforces, or the first boot cannot log in.
            chap: storage_spec.chap.clone(),
            assigned_windows: false,
            super_boot: None,
            boot_file: None,
        };
        if let Err(error) = self.boot.publish(&reservation).await {
            let rollback = self.storage.destroy_client_storage(&storage);
            return match rollback {
                Ok(()) => Err(error).context("failed to publish client boot reservation"),
                Err(rollback_error) => Err(anyhow::anyhow!(
                    "failed to publish client boot reservation: {error}; storage rollback also failed: {rollback_error}"
                )),
            };
        }

        if let Err(error) = self
            .clients
            .insert_measured(&client, baseline.as_ref())
            .await
        {
            let boot_rollback = self.boot.remove(&reservation).await.err();
            let storage_rollback = self.storage.destroy_client_storage(&storage).err();
            let mut message = format!("failed to persist provisioned client: {error}");
            if let Some(error) = boot_rollback {
                message.push_str(&format!(
                    "; boot configuration rollback also failed: {error:#}"
                ));
            }
            if let Some(error) = storage_rollback {
                message.push_str(&format!("; storage rollback also failed: {error}"));
            }
            bail!(message);
        }

        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{storage::StorageSource, PxeMode},
        infrastructure::{
            dhcp::{BootReservation, BootReservationPublisher},
            image::{ImageBackend, ImageBackendInfo},
            iscsi::{
                ChapCredentials, IscsiLunState, IscsiProvisioner, IscsiTargetSpec, IscsiTargetState,
            },
        },
    };
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct UnexpectedImageBackend;
    impl ImageBackend for UnexpectedImageBackend {
        fn exists(&self, _: &str) -> Result<bool> {
            panic!("storage must not be touched")
        }
        fn create_volume(&self, _: &str, _: u64) -> Result<()> {
            unreachable!()
        }
        fn destroy(&self, _: &str) -> Result<()> {
            unreachable!()
        }
        fn rename(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn clone_image(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn create_snapshot(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn destroy_snapshot(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn rollback_snapshot(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn resize(&self, _: &str, _: u64) -> Result<()> {
            unreachable!()
        }
        fn import_raw(&self, _: &Path, _: &str, _: u64) -> Result<()> {
            unreachable!()
        }
        fn verify(&self, _: &str) -> Result<bool> {
            unreachable!()
        }
        fn info(&self, _: &str) -> Result<ImageBackendInfo> {
            unreachable!()
        }
        fn set_os_type(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn image_parent(&self) -> Result<String> {
            unreachable!()
        }
    }

    struct UnexpectedIscsi;
    impl IscsiProvisioner for UnexpectedIscsi {
        fn create_target(&self, _: &IscsiTargetSpec) -> Result<()> {
            panic!("storage must not be touched")
        }
        fn remove_target(&self, _: &str) -> Result<()> {
            unreachable!()
        }
        fn remove_target_with_backstores(&self, _: &str, _: &[String]) -> Result<()> {
            bail!("target has active sessions")
        }
        fn target_exists(&self, _: &str) -> Result<bool> {
            unreachable!()
        }
        fn set_chap_auth(&self, _: &str, _: Option<&ChapCredentials>) -> Result<()> {
            unreachable!()
        }
        fn list_target_luns(&self, _: &str) -> Result<Vec<IscsiLunState>> {
            unreachable!()
        }
        fn inspect_target(&self, _: &IscsiTargetSpec) -> Result<IscsiTargetState> {
            unreachable!()
        }
        fn reconcile(&self, _: &IscsiTargetSpec) -> Result<()> {
            unreachable!()
        }
    }

    struct UnexpectedBootPublisher;
    impl BootReservationPublisher for UnexpectedBootPublisher {
        fn publish<'a>(
            &'a self,
            _: &'a BootReservation,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            panic!("DHCP must not be touched")
        }

        fn remove<'a>(
            &'a self,
            _: &'a BootReservation,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            unreachable!()
        }
    }

    struct ExistingVolumeBackend;
    impl ImageBackend for ExistingVolumeBackend {
        fn exists(&self, _: &str) -> Result<bool> {
            Ok(true)
        }
        fn create_volume(&self, _: &str, _: u64) -> Result<()> {
            unreachable!()
        }
        fn destroy(&self, _: &str) -> Result<()> {
            panic!("shared volume must be preserved")
        }
        fn rename(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn clone_image(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn create_snapshot(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn destroy_snapshot(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn rollback_snapshot(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn resize(&self, _: &str, _: u64) -> Result<()> {
            unreachable!()
        }
        fn import_raw(&self, _: &Path, _: &str, _: u64) -> Result<()> {
            unreachable!()
        }
        fn verify(&self, _: &str) -> Result<bool> {
            unreachable!()
        }
        fn info(&self, _: &str) -> Result<ImageBackendInfo> {
            unreachable!()
        }
        fn set_os_type(&self, _: &str, _: &str) -> Result<()> {
            unreachable!()
        }
        fn image_parent(&self) -> Result<String> {
            unreachable!()
        }
    }

    struct RecordingIscsi(Arc<AtomicBool>);
    impl IscsiProvisioner for RecordingIscsi {
        fn create_target(&self, _: &IscsiTargetSpec) -> Result<()> {
            Ok(())
        }
        fn remove_target(&self, _: &str) -> Result<()> {
            unreachable!()
        }
        fn remove_target_with_backstores(&self, _: &str, _: &[String]) -> Result<()> {
            self.0.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn target_exists(&self, _: &str) -> Result<bool> {
            // Prune short-circuits on a missing target.
            Ok(false)
        }
        fn set_chap_auth(&self, _: &str, _: Option<&ChapCredentials>) -> Result<()> {
            Ok(())
        }
        fn list_target_luns(&self, _: &str) -> Result<Vec<IscsiLunState>> {
            Ok(Vec::new())
        }
        fn inspect_target(&self, _: &IscsiTargetSpec) -> Result<IscsiTargetState> {
            unreachable!()
        }
        fn reconcile(&self, _: &IscsiTargetSpec) -> Result<()> {
            unreachable!()
        }
    }

    struct RecordingBootPublisher {
        published: Arc<AtomicBool>,
        removed: Arc<AtomicBool>,
    }
    impl BootReservationPublisher for RecordingBootPublisher {
        fn publish<'a>(
            &'a self,
            _: &'a BootReservation,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            Box::pin(async move {
                self.published.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
        fn remove<'a>(
            &'a self,
            reservation: &'a BootReservation,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
            Box::pin(async move {
                assert_eq!(reservation.client_name, "PC-01");
                assert_eq!(reservation.mac, "00:11:22:33:44:66");
                self.removed.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    fn request_and_spec() -> (CreateClient, ClientStorageSpec) {
        (
            CreateClient {
                installer_media_id: None,
                enabled: None,
                name: "PC-01".into(),
                mac: "00:11:22:33:44:66".into(),
                ip: "192.168.1.101".into(),
                master: "tank/win11".into(),
                snapshot: None,
                block_store: None,
                block_device: None,
                target_iqn: None,
                pxe_mode: PxeMode::Uefi,
                keep_writeback: true,
                use_game_disk: false,
                game_disks: Vec::new(),
                chap_enabled: false,
            },
            ClientStorageSpec {
                installer_iso: None,
                client_id: "ignored".into(),
                client_name: "PC01".into(),
                source: StorageSource::ExistingVolume("tank/win11".into()),
                dataset: "tank/win11".into(),
                backstore: "block_pc01".into(),
                target_iqn: "iqn.test:pc01".into(),
                lun: 0,
                use_game_disk: false,
                game_disks: Vec::new(),
                chap: None,
            },
        )
    }

    #[test]
    fn boot_test_assignment_requires_empty_pending_client_and_private_candidate_snapshot() {
        let (mut request, mut spec) = request_and_spec();
        request.master = "pending".into();
        let mut client = Client::create(request).unwrap();
        let snapshot = "tank/candidate@serviced-test";
        spec.client_id = client.id.to_string();
        spec.client_name = client.name.clone();
        spec.source = StorageSource::Snapshot(snapshot.into());

        assert!(pending_test_client_is_unprovisioned(&client));
        assert!(private_candidate_source(&spec, &client, snapshot));
        assert!(matches!(spec.source, StorageSource::Snapshot(_)));

        client.master = "tank/live-image".into();
        client.block_device = Some("/dev/zvol/tank/live-client".into());
        assert!(!pending_test_client_is_unprovisioned(&client));
        assert!(!private_candidate_source(
            &spec,
            &client,
            "tank/other@serviced-test"
        ));
    }

    #[tokio::test]
    async fn duplicate_identity_is_rejected_before_infrastructure_changes() {
        let pool = crate::test_support::memory_pool().await;
        sqlx::query("CREATE TABLE clients (name TEXT NOT NULL, mac TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO clients VALUES ('PC-01', '00:11:22:33:44:55')")
            .execute(&pool)
            .await
            .unwrap();
        let storage = Arc::new(StorageService::new(
            Arc::new(UnexpectedImageBackend),
            Arc::new(UnexpectedIscsi),
        ));
        let service = ProvisioningService::new(
            storage,
            ClientRepository::new(pool.clone()),
            ImageService::new(
                crate::persistence::repositories::image::ImageRepository::new(pool.clone()),
            ),
            Arc::new(UnexpectedBootPublisher),
        );
        let request = CreateClient {
            installer_media_id: None,
            enabled: None,
            name: "PC-01".into(),
            mac: "00:11:22:33:44:66".into(),
            ip: "192.168.1.101".into(),
            master: "tank/win11".into(),
            snapshot: None,
            block_store: None,
            block_device: None,
            target_iqn: None,
            pxe_mode: PxeMode::Uefi,
            keep_writeback: true,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap_enabled: false,
        };
        let spec = ClientStorageSpec {
            installer_iso: None,
            client_id: "ignored".into(),
            client_name: "PC01".into(),
            source: StorageSource::ExistingVolume("tank/win11".into()),
            dataset: "tank/win11".into(),
            backstore: "block_pc01".into(),
            target_iqn: "iqn.test:pc01".into(),
            lun: 0,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap: None,
        };

        let error = service
            .create_client(request, spec, "192.168.1.250")
            .await
            .expect_err("duplicate must fail");
        assert!(error.to_string().contains("name already exists"));
    }

    #[tokio::test]
    async fn duplicate_ip_is_rejected_before_infrastructure_changes() {
        let pool = crate::test_support::memory_pool().await;
        sqlx::query(
            "CREATE TABLE clients (name TEXT NOT NULL, mac TEXT NOT NULL, ip TEXT NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO clients VALUES ('OTHER-PC', '00:11:22:33:44:55', '192.168.1.101')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let service = ProvisioningService::new(
            Arc::new(StorageService::new(
                Arc::new(UnexpectedImageBackend),
                Arc::new(UnexpectedIscsi),
            )),
            ClientRepository::new(pool.clone()),
            ImageService::new(
                crate::persistence::repositories::image::ImageRepository::new(pool.clone()),
            ),
            Arc::new(UnexpectedBootPublisher),
        );
        let (request, spec) = request_and_spec();
        let error = service
            .create_client(request, spec, "192.168.1.250")
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("IP address already exists"),
            "{error:#}"
        );
        assert!(error.is::<ClientIdentityTaken>());
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clients")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn an_image_another_client_boots_directly_is_refused_with_the_reason() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('a', 'OTHER-PC', '02:00:00:00:00:01', '192.0.2.9', 'tank/win11', 1, '', '')")
            .execute(&pool)
            .await
            .unwrap();
        // The fakes fail the test when any storage is touched.
        let service = ProvisioningService::new(
            Arc::new(StorageService::new(
                Arc::new(UnexpectedImageBackend),
                Arc::new(UnexpectedIscsi),
            )),
            ClientRepository::new(pool.clone()),
            ImageService::new(
                crate::persistence::repositories::image::ImageRepository::new(pool.clone()),
            ),
            Arc::new(UnexpectedBootPublisher),
        );
        let (request, spec) = request_and_spec();
        let error = service
            .create_client(request, spec, "192.168.1.250")
            .await
            .unwrap_err();
        assert!(error.is::<DirectImageInUse>(), "{error:#}");
        let message = error.to_string();
        assert!(
            message.contains("tank/win11") && message.contains("OTHER-PC"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn persistence_failure_removes_boot_and_iscsi_but_preserves_shared_volume() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query(
            "CREATE TRIGGER reject_client BEFORE INSERT ON clients
             BEGIN SELECT RAISE(FAIL, 'client persistence failed'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let iscsi_removed = Arc::new(AtomicBool::new(false));
        let boot_published = Arc::new(AtomicBool::new(false));
        let boot_removed = Arc::new(AtomicBool::new(false));
        let storage = Arc::new(StorageService::new(
            Arc::new(ExistingVolumeBackend),
            Arc::new(RecordingIscsi(iscsi_removed.clone())),
        ));
        let service = ProvisioningService::new(
            storage,
            ClientRepository::new(pool.clone()),
            ImageService::new(
                crate::persistence::repositories::image::ImageRepository::new(pool.clone()),
            ),
            Arc::new(RecordingBootPublisher {
                published: boot_published.clone(),
                removed: boot_removed.clone(),
            }),
        );
        let (request, spec) = request_and_spec();

        let error = service
            .create_client(request, spec, "192.168.1.250")
            .await
            .expect_err("client insert must fail");

        assert!(error.to_string().contains("failed to persist"));
        assert!(boot_published.load(Ordering::SeqCst));
        assert!(boot_removed.load(Ordering::SeqCst));
        assert!(iscsi_removed.load(Ordering::SeqCst));
    }
    #[tokio::test]
    async fn audit_credentials_are_inserted_atomically_and_redacted() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query("CREATE TRIGGER no_credential_update BEFORE UPDATE OF chap_user ON clients BEGIN SELECT RAISE(FAIL, 'credentials must be inserted'); END")
            .execute(&pool).await.unwrap();
        let service = ProvisioningService::new(
            Arc::new(StorageService::new(
                Arc::new(ExistingVolumeBackend),
                Arc::new(RecordingIscsi(Arc::new(AtomicBool::new(false)))),
            )),
            ClientRepository::new(pool.clone()),
            ImageService::new(
                crate::persistence::repositories::image::ImageRepository::new(pool.clone()),
            ),
            Arc::new(RecordingBootPublisher {
                published: Arc::new(AtomicBool::new(false)),
                removed: Arc::new(AtomicBool::new(false)),
            }),
        );
        let (mut request, mut spec) = request_and_spec();
        request.chap_enabled = true;
        spec.chap = Some(ChapCredentials {
            username: "test-user".into(),
            password: "test-secret".into(),
        });
        let client = service
            .create_client(request, spec, "192.168.1.250")
            .await
            .unwrap();
        let credentials = service.clients.chap_credentials(&client.id).await.unwrap();
        assert_eq!(
            credentials,
            (client.chap_user.clone(), client.chap_secret.clone())
        );
        let response = serde_json::to_value(&client).unwrap();
        assert!(response.get("chap_secret").is_none());
        assert!(response.get("chap_user").is_none());
    }

    #[tokio::test]
    async fn audit_game_selection_failure_rolls_back_client_and_infrastructure() {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::query("CREATE TRIGGER reject_game BEFORE INSERT ON client_game_disks BEGIN SELECT RAISE(FAIL, 'selection failed'); END").execute(&pool).await.unwrap();
        let removed = Arc::new(AtomicBool::new(false));
        let boot_removed = Arc::new(AtomicBool::new(false));
        let service = ProvisioningService::new(
            Arc::new(StorageService::new(
                Arc::new(ExistingVolumeBackend),
                Arc::new(RecordingIscsi(removed.clone())),
            )),
            ClientRepository::new(pool.clone()),
            ImageService::new(
                crate::persistence::repositories::image::ImageRepository::new(pool.clone()),
            ),
            Arc::new(RecordingBootPublisher {
                published: Arc::new(AtomicBool::new(false)),
                removed: boot_removed.clone(),
            }),
        );
        let (mut request, spec) = request_and_spec();
        request.game_disks = vec!["tank/games/test".into()];
        assert!(service
            .create_client(request, spec, "192.168.1.250")
            .await
            .is_err());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM clients")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
        assert!(removed.load(Ordering::SeqCst));
        assert!(boot_removed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn audit_delete_retains_client_when_storage_mapping_fails() {
        let (mut state, _, _, _) = crate::api::security_tests::setup().await;
        let (mut request, _) = request_and_spec();
        request.master = "invalid".into();
        request.target_iqn = Some("iqn.test:pc01".into());
        let client = Client::create(request).unwrap();
        let repository = ClientRepository::new(state.db_pool.clone());
        repository.insert(&client).await.unwrap();
        let mut application = crate::application::ApplicationServices::new(state.db_pool.clone());
        application.storage = Arc::new(StorageService::new(
            Arc::new(UnexpectedImageBackend),
            Arc::new(UnexpectedIscsi),
        ));
        state.application = Arc::new(application);
        let result = crate::api::handlers::client_delete::delete_client(
            axum::extract::State(state.clone()),
            axum::extract::Path(client.id.to_string()),
        )
        .await;
        assert_eq!(result, Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR));
        assert!(state
            .application
            .clients
            .get_by_string(client.id.as_str())
            .await
            .unwrap()
            .is_some());
    }
    #[tokio::test]
    async fn audit_delete_retains_client_when_target_removal_fails() {
        let (mut state, _, _, _) = crate::api::security_tests::setup().await;
        let (mut request, _) = request_and_spec();
        request.master = format!(
            "{}/image-disk/test",
            crate::config::get_zpool_name(&crate::config::RuntimeConfig::default())
        );
        request.target_iqn = Some("iqn.test:pc01".into());
        let client = Client::create(request).unwrap();
        let repository = ClientRepository::new(state.db_pool.clone());
        repository.insert(&client).await.unwrap();
        let mut application = crate::application::ApplicationServices::new(state.db_pool.clone());
        application.storage = Arc::new(StorageService::new(
            Arc::new(UnexpectedImageBackend),
            Arc::new(UnexpectedIscsi),
        ));
        state.application = Arc::new(application);
        let result = crate::api::handlers::client_delete::delete_client(
            axum::extract::State(state.clone()),
            axum::extract::Path(client.id.to_string()),
        )
        .await;
        assert_eq!(result, Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR));
        assert!(state
            .application
            .clients
            .get_by_string(client.id.as_str())
            .await
            .unwrap()
            .is_some());
    }
}
