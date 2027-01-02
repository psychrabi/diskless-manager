use crate::{
    domain::ClientId,
    infrastructure::{
        nvmeof::{
            close_export, connected_peers, ensure_export, export_exists, inspect_export,
            managed_exports, nqn_for_client, remove_export, restrict_host, restrict_port, HostId,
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
use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::Arc,
};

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

/// Addresses of the clients whose export satisfies `exported`. An address that
/// is not IPv4 cannot be allowed, so that client stays locked out.
fn allowed_addresses(
    clients: &[(String, String, String)],
    exported: impl Fn(&str, &str) -> bool,
) -> BTreeSet<Ipv4Addr> {
    clients
        .iter()
        .filter(|(id, name, _)| exported(id, name))
        .filter_map(|(id, _, ip)| match ip.trim().parse() {
            Ok(ip) => Some(ip),
            Err(_) => {
                tracing::warn!(client_id = %id, "NVMe/TCP needs an IPv4 address; this client cannot connect");
                None
            }
        })
        .collect()
}

/// Whether a report from `peer` comes from the system this client booted over
/// NVMe/TCP, which has no iSCSI session.
fn is_booted_peer(nvme_boot: bool, client_ip: &str, peer: IpAddr, connected: bool) -> bool {
    nvme_boot && connected && client_ip.parse() == Ok(peer.to_canonical())
}

/// The part of the NVMe target that releasing an export needs.
pub(crate) trait NvmeExports: Send + Sync {
    fn connected_peers(&self) -> std::io::Result<std::collections::HashSet<String>>;
    /// Remove an export; `false` when there was none.
    fn remove(&self, nqn: &str) -> Result<bool, String>;
}

struct KernelNvmeExports;

impl NvmeExports for KernelNvmeExports {
    fn connected_peers(&self) -> std::io::Result<std::collections::HashSet<String>> {
        connected_peers()
    }

    fn remove(&self, nqn: &str) -> Result<bool, String> {
        if !export_exists(nqn) {
            return Ok(false);
        }
        remove_export(nqn).map(|()| true)
    }
}

#[derive(Clone)]
pub struct NvmeOfBootService {
    target: Arc<dyn NvmeExports>,
    clients: ClientRepository,
    sessions: SuperSessionRepository,
    /// Held while exports and the port's address list change together.
    exports: Arc<tokio::sync::Mutex<()>>,
}

impl NvmeOfBootService {
    pub fn new(clients: ClientRepository, sessions: SuperSessionRepository) -> Self {
        Self {
            target: Arc::new(KernelNvmeExports),
            clients,
            sessions,
            exports: Arc::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_target(mut self, target: Arc<dyn NvmeExports>) -> Self {
        self.target = target;
        self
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

    /// Open the port for a client, then run `export`. Without the address
    /// restriction nothing is exported.
    async fn export_to<T: Send + 'static>(
        &self,
        id: &ClientId,
        export: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<T> {
        let guard = self.exports.clone().lock_owned().await;
        let clients = self.clients.nvme_addresses().await?;
        let id = id.to_string();
        configfs(move || {
            let _guard = guard;
            restrict_port(&allowed_addresses(&clients, |client, name| {
                client == id || export_exists(&nqn_for_client(name))
            }))?;
            export()
        })
        .await
    }

    /// Remove an export, then close the port for its client.
    async fn remove_client_export(&self, name: &str) -> Result<()> {
        let nqn = nqn_for_client(name);
        let guard = self.exports.clone().lock_owned().await;
        let clients = self.clients.nvme_addresses().await?;
        let target = self.target.clone();
        configfs(move || {
            let _guard = guard;
            if !target.remove(&nqn)? {
                return Ok(());
            }
            // The export is gone, so an address left in the list opens nothing.
            if let Err(error) = restrict_port(&allowed_addresses(&clients, |_, name| {
                export_exists(&nqn_for_client(name))
            })) {
                tracing::warn!("{error}");
            }
            Ok(())
        })
        .await
    }

    /// Restrict the exports that outlived the previous service process, which
    /// may have been an older version that accepted any host, and restore the
    /// port's address list. Connected clients stay connected.
    pub async fn restrict_existing_exports(&self) -> Result<()> {
        let guard = self.exports.clone().lock_owned().await;
        let clients = self.clients.nvme_addresses().await?;
        let mut owners = std::collections::HashMap::new();
        for (id, name, ip) in &clients {
            let nqn = nqn_for_client(name);
            if export_exists(&nqn) {
                let client = ClientId::from_string(id.clone())?;
                match self.clients.ensure_nvme_host_id(&client).await {
                    Ok(host) => {
                        owners.insert(nqn, (ip.clone(), host));
                    }
                    // Without an owner the export is closed below.
                    Err(error) => tracing::error!(client_id = %id, "{error:#}"),
                }
            }
        }
        configfs(move || {
            let _guard = guard;
            let exports = managed_exports()?;
            if exports.is_empty() {
                return Ok(());
            }
            let mut failures = Vec::new();
            let port = restrict_port(&allowed_addresses(&clients, |_, name| {
                export_exists(&nqn_for_client(name))
            }));
            let peers = connected_peers().ok();
            for nqn in exports {
                let result = match owners.get(&nqn) {
                    None => close_export(&nqn),
                    Some((ip, host)) => {
                        // Unknown counts as running, so nobody is locked out.
                        let running = peers.as_ref().map_or(true, |peers| peers.contains(ip));
                        if port.is_err() && !running {
                            remove_export(&nqn)
                        } else {
                            restrict_host(&nqn, host, running)
                        }
                    }
                };
                failures.extend(result.err());
            }
            failures.extend(port.err());
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures.join("; "))
            }
        })
        .await
    }

    /// Whether `peer` is the system this client booted over NVMe/TCP.
    pub async fn is_booted_from(&self, id: &ClientId, peer: IpAddr) -> Result<bool> {
        let client = self.client(id).await?;
        if !is_booted_peer(client.nvme_boot, &client.ip, peer, true) {
            return Ok(false);
        }
        let connected = self.is_connected(&client.ip).await?;
        Ok(is_booted_peer(
            client.nvme_boot,
            &client.ip,
            peer,
            connected,
        ))
    }

    /// Whether this client's boot script carries its NVMe host ID.
    pub async fn boots_over_nvme(&self, id: &ClientId) -> Result<bool> {
        Ok(self.client(id).await?.nvme_boot)
    }

    /// Whether this machine has an open connection to the NVMe/TCP target.
    async fn is_connected(&self, ip: &str) -> Result<bool> {
        let address: std::net::IpAddr = ip.parse().context("client has no valid IP address")?;
        let target = self.target.clone();
        let peers = tokio::task::spawn_blocking(move || target.connected_peers())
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
        self.is_connected(&client.ip).await.map(Some)
    }

    /// Drop the export of an NVMe-booting client that is not connected, so
    /// its storage can be reset or replaced like any offline client's. The
    /// next boot exports it again. Returns whether the client is disconnected.
    pub async fn release_offline(&self, id: &ClientId) -> Result<bool> {
        let client = self.client(id).await?;
        if !client.nvme_boot {
            return Ok(true);
        }
        if self.is_connected(&client.ip).await? {
            return Ok(false);
        }
        self.remove_client_export(&client.name).await?;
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
        if with_native_nvme_boot(&script, "", "", "").is_none() {
            tracing::warn!(client_id = %id, "NVMe boot needs an assigned Windows image and the standard boot script; using the client's own script");
            return Ok(script);
        }
        // The machine is asking for its boot script, so its system is not
        // running, even if an old connection has not timed out yet.
        let (prepared, host) = self.export(id, server_ip, false).await?;
        let uuid = prepared
            .export
            .namespace_uuid
            .context("the NVMe export has no namespace UUID")?;
        with_native_nvme_boot(&script, &prepared.nqn, &uuid, host.expose())
            .context("NVMe boot script changed")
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
        let running = self.is_connected(&client.ip).await?;
        let (prepared, _) = self.export(id, server_ip, running).await?;
        Ok(prepared)
    }

    async fn export(
        &self,
        id: &ClientId,
        server_ip: &str,
        running: bool,
    ) -> Result<(NvmeOfBootPreparation, HostId)> {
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

        if client.ip.parse::<Ipv4Addr>().is_err() {
            bail!(
                "client '{}' needs an IPv4 address for NVMe/TCP",
                client.name
            );
        }

        let nqn = nqn_for_client(&client.name);
        let device = PathBuf::from(block_device);
        let host = self.clients.ensure_nvme_host_id(id).await?;
        let (export_nqn, export_host) = (nqn.clone(), host.clone());
        let export = self
            .export_to(id, move || {
                ensure_export(&export_nqn, &device, &export_host, running)
            })
            .await
            .with_context(|| {
                format!("failed to export client '{}' through NVMe/TCP", client.name)
            })?;

        self.clients.set_nvme_boot(id, true).await?;

        let prepared = NvmeOfBootPreparation {
            client_id: client.id.to_string(),
            client_name: client.name,
            boot_uri: nvme_tcp_uri(server_ip, &nqn),
            ipxe_script: render_windows_nvmeof_boot(&nqn),
            nqn,
            export,
        };
        Ok((prepared, host))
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

        if client.nvme_boot && self.is_connected(&client.ip).await? {
            bail!(
                "client '{}' is still connected to its NVMe disk; shut it down and retry in two minutes",
                client.name
            );
        }
        self.remove_client_export(&client.name).await?;
        self.clients.set_nvme_boot(id, false).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn service() -> (NvmeOfBootService, sqlx::SqlitePool) {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::raw_sql(
            "INSERT INTO clients (id, name, mac, ip, master, snapshot, block_device, enabled, created_at, updated_at)
             VALUES ('pc', 'PC001', '02:00:00:00:00:01', '192.0.2.10', 'tank/windows', 'tank/windows@v1', '/dev/zvol/tank/pc', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let service = NvmeOfBootService::new(
            ClientRepository::new(pool.clone()),
            SuperSessionRepository::new(pool.clone()),
        );
        (service, pool)
    }

    #[test]
    fn only_clients_with_an_export_and_an_ipv4_address_reach_the_port() {
        let client = |id: &str, ip: &str| (id.to_string(), id.to_uppercase(), ip.to_string());
        let clients = [
            client("a", "192.0.2.1"),
            client("b", "192.0.2.2"),
            client("c", "2001:db8::1"),
            client("d", "192.0.2.4; flush ruleset"),
        ];
        let allowed = allowed_addresses(&clients, |id, _| id != "b");
        assert_eq!(allowed, BTreeSet::from(["192.0.2.1".parse().unwrap()]));
    }

    #[test]
    fn a_report_needs_the_clients_address_and_a_live_nvme_connection() {
        let peer = |ip: &str| ip.parse::<IpAddr>().unwrap();
        assert!(is_booted_peer(true, "192.0.2.1", peer("192.0.2.1"), true));
        assert!(is_booted_peer(
            true,
            "192.0.2.1",
            peer("::ffff:192.0.2.1"),
            true
        ));
        assert!(!is_booted_peer(true, "192.0.2.1", peer("192.0.2.2"), true));
        assert!(!is_booted_peer(true, "192.0.2.1", peer("192.0.2.1"), false));
        assert!(!is_booted_peer(false, "192.0.2.1", peer("192.0.2.1"), true));
    }

    #[tokio::test]
    async fn the_host_id_is_absent_until_needed_and_then_stays_the_same() {
        let (service, pool) = service().await;
        let stored = || async {
            sqlx::query_scalar::<_, Option<String>>("SELECT nvme_host_id FROM clients")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        assert_eq!(stored().await, None);
        let id = ClientId::from_string("pc").unwrap();
        let first = service.clients.ensure_nvme_host_id(&id).await.unwrap();
        assert_eq!(stored().await.as_deref(), Some(first.expose()));
        assert_eq!(
            service.clients.ensure_nvme_host_id(&id).await.unwrap(),
            first
        );
    }

    #[tokio::test]
    async fn nothing_is_exported_when_the_port_cannot_be_restricted() {
        let (service, _pool) = service().await;
        let id = ClientId::from_string("pc").unwrap();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let export_ran = ran.clone();
        let result = service
            .export_to(&id, move || {
                export_ran.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await;
        assert!(result.unwrap_err().to_string().contains("firewall"));
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));

        let error = service.export(&id, "192.0.2.1", false).await.unwrap_err();
        assert!(format!("{error:#}").contains("firewall"), "{error:#}");
        assert!(!service.boots_over_nvme(&id).await.unwrap());
    }
}
