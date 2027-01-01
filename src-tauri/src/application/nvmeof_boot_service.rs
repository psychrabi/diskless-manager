use crate::{
    domain::ClientId,
    infrastructure::{
        nvmeof::{
            connected_peers, ensure_export, inspect_export, nqn_for_client, remove_export,
            NvmeOfExportStatus,
        },
        pxe::{
            nvme_tcp_uri, render_windows_nvmeof_boot, with_native_nvme_boot, NVME_BOOT_LAUNCHER,
        },
    },
    persistence::{ClientRepository, SuperSessionRepository},
};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct NvmeOfBootPreparation {
    pub client_id: String,
    pub client_name: String,
    pub nqn: String,
    pub boot_uri: String,
    pub ipxe_script: String,
    pub export: NvmeOfExportStatus,
}

/// A client's export, and whether its Windows image boots from it.
#[derive(Debug, Clone, Serialize)]
pub struct NvmeOfClientStatus {
    #[serde(flatten)]
    pub export: NvmeOfExportStatus,
    pub boot_enabled: bool,
}

/// The requested client does not exist; handlers report it as 404.
#[derive(Debug, thiserror::Error)]
#[error("client not found: {0}")]
pub struct NvmeOfClientNotFound(pub String);

/// Run a synchronous configfs operation off the async request worker.
async fn configfs<T, F>(operation: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .context("NVMe target configfs worker failed")?
        .map_err(anyhow::Error::msg)
}

#[derive(Clone)]
pub struct NvmeOfBootService {
    clients: ClientRepository,
    sessions: SuperSessionRepository,
}

impl NvmeOfBootService {
    pub fn new(clients: ClientRepository, sessions: SuperSessionRepository) -> Self {
        Self { clients, sessions }
    }

    async fn client(
        &self,
        id: &ClientId,
    ) -> Result<crate::persistence::repositories::client::NvmeOfClient> {
        self.clients
            .find_nvmeof_client(id)
            .await?
            .ok_or_else(|| NvmeOfClientNotFound(id.to_string()).into())
    }

    /// Whether this machine has an open connection to the NVMe/TCP target.
    async fn is_connected(ip: &str) -> Result<bool> {
        let address: std::net::IpAddr = ip.parse().context("client has no valid IP address")?;
        let peers = tokio::task::spawn_blocking(connected_peers)
            .await
            .context("NVMe connection check failed")?
            .context("could not inspect NVMe connections")?;
        Ok(peers.contains(&address.to_string()))
    }

    /// Connection state of a client that boots over NVMe/TCP; `None` for a
    /// client that uses iSCSI.
    pub async fn boot_connection(&self, id: &ClientId) -> Result<Option<bool>> {
        let client = self.client(id).await?;
        if !client.nvme_boot {
            return Ok(None);
        }
        Self::is_connected(&client.ip).await.map(Some)
    }

    /// Drop the export of an NVMe-booting client that is not connected, so
    /// its storage can be reset or replaced like any offline client's. The
    /// next boot exports it again. Returns whether the client is disconnected.
    pub async fn release_offline(&self, id: &ClientId) -> Result<bool> {
        let client = self.client(id).await?;
        if !client.nvme_boot {
            return Ok(true);
        }
        if Self::is_connected(&client.ip).await? {
            return Ok(false);
        }
        let nqn = nqn_for_client(&client.name);
        configfs(move || remove_export(&nqn)).await?;
        Ok(true)
    }

    /// Switch the boot script of an NVMe-booting client to NVMe/TCP and export
    /// its disk. Any other client, or an unusable setup, keeps its iSCSI script.
    pub async fn boot_script(
        &self,
        id: &ClientId,
        http_root: &Path,
        server_ip: &str,
        script: String,
    ) -> Result<String> {
        if !self.client(id).await?.nvme_boot {
            return Ok(script);
        }
        let launcher = http_root.join(NVME_BOOT_LAUNCHER);
        if !tokio::fs::try_exists(&launcher).await.unwrap_or(false) {
            tracing::warn!(client_id = %id, launcher = %launcher.display(), "NVMe boot launcher is missing; booting over iSCSI");
            return Ok(script);
        }
        if with_native_nvme_boot(&script, "", "").is_none() {
            tracing::warn!(client_id = %id, "NVMe boot needs an assigned Windows image and the standard boot script; using the client's own script");
            return Ok(script);
        }
        let prepared = self.prepare(id, server_ip).await?;
        let uuid = prepared
            .export
            .namespace_uuid
            .context("the NVMe export has no namespace UUID")?;
        with_native_nvme_boot(&script, &prepared.nqn, &uuid).context("NVMe boot script changed")
    }

    /// Export an existing client's disk and make its Windows image boot over
    /// NVMe/TCP from now on.
    ///
    /// This is intentionally opt-in and does not modify the client's normal
    /// iSCSI provisioning state. The same ZVOL can therefore be tested through
    /// NVMe/TCP and then returned to the existing iSCSI path without a database
    /// migration or destructive reprovisioning step.
    pub async fn prepare(&self, id: &ClientId, server_ip: &str) -> Result<NvmeOfBootPreparation> {
        let client = self.client(id).await?;

        if client.enabled == 0 {
            bail!("client is disabled: {}", client.name);
        }

        let session = self.sessions.get_for_client(client.id.as_str()).await?;
        if session.as_ref().is_some_and(|session| {
            session.state != crate::persistence::SuperSessionState::Completed
        }) || (session.is_none() && client.is_super_client())
        {
            bail!("cannot prepare an ordinary NVMe boot while client '{}' has an active or legacy Super session", client.name);
        }

        let block_device = client
            .block_device
            .as_deref()
            .or(client.block_store.as_deref())
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("client '{}' has no provisioned block device", client.name)
            })?;

        let nqn = nqn_for_client(&client.name);
        let device = PathBuf::from(block_device);
        let export_nqn = nqn.clone();
        let export = configfs(move || ensure_export(&export_nqn, &device))
            .await
            .with_context(|| {
                format!("failed to export client '{}' through NVMe/TCP", client.name)
            })?;

        self.clients.set_nvme_boot(id, true).await?;

        Ok(NvmeOfBootPreparation {
            client_id: client.id.to_string(),
            client_name: client.name,
            boot_uri: nvme_tcp_uri(server_ip, &nqn),
            ipxe_script: render_windows_nvmeof_boot(&nqn),
            nqn,
            export,
        })
    }

    /// Inspect the experimental export for an existing client without changing
    /// either the NVMe target or the normal iSCSI configuration.
    pub async fn inspect(&self, id: &ClientId) -> Result<NvmeOfClientStatus> {
        let client = self.client(id).await?;

        let nqn = nqn_for_client(&client.name);
        Ok(NvmeOfClientStatus {
            export: configfs(move || inspect_export(&nqn)).await?,
            boot_enabled: client.nvme_boot,
        })
    }

    /// Remove only the experimental NVMe/TCP export and return the client to
    /// iSCSI boot. The ZVOL and iSCSI target are deliberately left intact.
    pub async fn remove(&self, id: &ClientId) -> Result<()> {
        let client = self.client(id).await?;

        if client.nvme_boot && Self::is_connected(&client.ip).await? {
            bail!(
                "client '{}' is still connected to its NVMe disk; shut it down and retry in two minutes",
                client.name
            );
        }
        let nqn = nqn_for_client(&client.name);
        configfs(move || remove_export(&nqn)).await?;
        self.clients.set_nvme_boot(id, false).await
    }
}
