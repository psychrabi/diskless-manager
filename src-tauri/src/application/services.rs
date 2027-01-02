use std::sync::Arc;

use super::client_messages::ClientMessages;
use super::image_copy_service::ImageCopyRegistry;
use super::image_service::ImageService;
use super::installation_service::WindowsProfiles;
use super::linux_image_builder_service::LinuxImageBuilderService;
use super::linux_image_operations::LinuxImageOperations;
use super::BootHistoryService;
use super::ClientService;
use super::NvmeOfBootService;
use super::ProvisioningService;
use super::StorageService;
use crate::persistence::repositories::image::ImageRepository;
use crate::persistence::{
    BootLogRepository, ClientRepository, InstallerMediaRepository, SuperSessionRepository,
};
use sqlx::SqlitePool;

use crate::core::config::IscsiBackend;
use crate::infrastructure::{
    dhcp::IscDhcpPublisher,
    image::{ImageBackend, ZfsImageBackend},
    iscsi::{IscsiProvisioner, SafeIscsiProvisioner},
};

/// Application service container.
///
/// Infrastructure implementations are constructed here and injected
/// into application services.
pub struct ApplicationServices {
    /// Limit privileged boot downloads without blocking client mutations.
    pub pxe_download: tokio::sync::Mutex<()>,
    pub image_backend: Arc<dyn ImageBackend>,
    pub iscsi_backend: IscsiBackend,
    pub iscsi: Arc<dyn IscsiProvisioner>,
    pub clients: ClientService,
    pub client_repository: ClientRepository,
    pub images: ImageService,
    pub linux_image_builder: LinuxImageBuilderService,
    /// Running and recently finished Linux ISO checks and image builds.
    pub linux_image_operations: LinuxImageOperations,
    pub installer_media: InstallerMediaRepository,
    pub super_sessions: SuperSessionRepository,
    pub boot_history: BootHistoryService,
    pub storage: Arc<StorageService>,
    pub provisioning: ProvisioningService,
    pub nvmeof_boot: NvmeOfBootService,
    /// Running and recently finished image copies.
    pub image_copies: ImageCopyRegistry,
    /// Messages on their way to the users of clients.
    pub client_messages: ClientMessages,
    /// First-run answers of running Windows installations, with their passwords.
    pub(crate) windows_profiles: WindowsProfiles,
}

impl ApplicationServices {
    pub fn new(pool: SqlitePool) -> Self {
        Self::with_iscsi_backend(
            pool,
            IscsiBackend::default(),
            crate::config::RuntimeConfig::default(),
        )
    }

    pub fn with_iscsi_backend(
        pool: SqlitePool,
        backend: IscsiBackend,
        config: crate::config::RuntimeConfig,
    ) -> Self {
        let image_backend: Arc<dyn ImageBackend> =
            Arc::new(ZfsImageBackend::with_config(config.clone()));

        let safe_iscsi = Arc::new(SafeIscsiProvisioner::with_backend(backend));
        let iscsi_backend = safe_iscsi.backend();
        let iscsi: Arc<dyn IscsiProvisioner> = safe_iscsi;

        Self::with_backends(pool, config, image_backend, iscsi, iscsi_backend)
    }

    /// Compose the service graph over already-built storage backends.
    ///
    /// Tests and non-ZFS hosts inject fake image/iSCSI backends here instead of
    /// touching a live pool or target, keeping the shared storage, provisioning
    /// and image services identical to production wiring.
    pub fn with_backends(
        pool: SqlitePool,
        config: crate::config::RuntimeConfig,
        image_backend: Arc<dyn ImageBackend>,
        iscsi: Arc<dyn IscsiProvisioner>,
        iscsi_backend: IscsiBackend,
    ) -> Self {
        let storage = Arc::new(StorageService::with_config(
            image_backend.clone(),
            Arc::clone(&iscsi),
            config.clone(),
        ));
        let boot_history = BootHistoryService::new(BootLogRepository::new(pool.clone()));
        let installer_media = InstallerMediaRepository::new(pool.clone());
        let super_sessions = SuperSessionRepository::new(pool.clone());
        let images =
            ImageService::with_backend(ImageRepository::new(pool.clone()), image_backend.clone());
        let linux_image_builder = LinuxImageBuilderService::new(images.clone());
        let clients = ClientRepository::new(pool);
        let client_service = ClientService::new(clients.clone());
        let provisioning = ProvisioningService::new(
            storage.clone(),
            clients.clone(),
            images.clone(),
            Arc::new(IscDhcpPublisher),
        );
        let nvmeof_boot = NvmeOfBootService::new(clients.clone(), super_sessions.clone());

        Self {
            image_backend,
            iscsi_backend,
            iscsi,
            clients: client_service,
            client_repository: clients,
            images,
            linux_image_builder,
            linux_image_operations: LinuxImageOperations::default(),
            installer_media,
            super_sessions,
            boot_history,
            storage,
            provisioning,
            nvmeof_boot,
            image_copies: ImageCopyRegistry::default(),
            client_messages: ClientMessages::default(),
            windows_profiles: WindowsProfiles::default(),
            pxe_download: tokio::sync::Mutex::new(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn storage_and_managed_servicing_share_the_selected_iscsi_provisioner() {
        let pool = crate::test_support::memory_pool().await;
        let services = ApplicationServices::with_iscsi_backend(
            pool,
            IscsiBackend::Targetcli,
            crate::config::RuntimeConfig::default(),
        );

        assert!(Arc::ptr_eq(
            &services.iscsi,
            &services.storage.iscsi_provisioner()
        ));
        assert_eq!(services.iscsi_backend, IscsiBackend::Targetcli);
    }
}
