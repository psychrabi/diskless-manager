//! Building a Windows image without a client PC.
//!
//! A temporary client is registered for a virtual machine on this server and
//! goes through an ordinary verified installation session: WinPE installs
//! Windows on the private draft, and a normal boot verifies the result. This
//! module only acts as the person at that PC, switching it on and off, and
//! removes the machine and its client when the session has closed.

use crate::{
    application::installation_service::{CreateInstallation, InstallationService},
    domain::{client::CreateClient, Client, PxeMode, WindowsProfile},
    infrastructure::build_machine::{BuildMachineHost, LibvirtHost, MachineSpec},
    persistence::repositories::installation::InstallationSession,
    state::AppState,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, net::Ipv4Addr, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use uuid::Uuid;

const CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// Addresses probed on the network before giving up on finding a free one.
const MAX_ADDRESS_PROBES: usize = 20;

#[derive(Clone)]
pub struct ServerBuilds {
    /// Held while a build is prepared or its machine is switched, so the two
    /// never act on a half-prepared build.
    busy: Arc<Mutex<()>>,
    host: Arc<dyn BuildMachineHost>,
}

impl Default for ServerBuilds {
    fn default() -> Self {
        Self::with_host(Arc::new(LibvirtHost))
    }
}

impl ServerBuilds {
    pub fn with_host(host: Arc<dyn BuildMachineHost>) -> Self {
        Self {
            busy: Arc::default(),
            host,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerBuildRequest {
    pub media_id: String,
    /// A new image: its name and size.
    pub image_name: Option<String>,
    pub size_gb: Option<u64>,
    /// Edition to install; the first on the ISO if absent.
    pub windows_image_index: Option<u32>,
    /// An existing image to add network cards to: the snapshot to start from
    /// and the name of the snapshot that gets them.
    pub source_image_id: Option<String>,
    pub source_snapshot: Option<String>,
    pub publish_snapshot: Option<String>,
    #[serde(default)]
    pub saved_network_cards: Vec<i64>,
    /// A new image only: answers to the first-run questions of Windows.
    pub windows_profile: Option<WindowsProfile>,
}

#[derive(Debug, Serialize)]
pub struct ServerBuildStatus {
    /// Why a build cannot run on this server; `None` when it can.
    pub unavailable: Option<String>,
    /// The temporary client of the current build.
    pub client_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct Build {
    client_id: String,
    machine: String,
}

/// What to do with a build's machine in the current state of its session.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Nothing,
    PowerOn,
    PowerOff,
    /// Power off, then release the storage of the cancelled session.
    Close,
    /// The machine stopped during the installation, which cannot continue.
    Fail,
    /// The session is over: delete the machine and its client.
    Remove,
}

fn next_step(session_state: Option<&str>, running: bool) -> Step {
    match (session_state, running) {
        (None, _) => Step::Remove,
        (Some("waiting" | "verifying"), false) => Step::PowerOn,
        (Some("installing" | "adapting"), false) => Step::Fail,
        // The verified disk is a disposable copy, so cutting the power is safe. A
        // first boot that becomes the image is published only once it is off.
        (Some("published" | "failed" | "verification_failed" | "recovery_required"), true) => {
            Step::PowerOff
        }
        (Some("cancelled"), _) => Step::Close,
        _ => Step::Nothing,
    }
}

#[derive(Clone)]
pub struct ServerBuildService {
    state: AppState,
}

impl ServerBuildService {
    pub fn new(state: AppState) -> Self {
        Self { state }
    }

    /// Whether a build can start here, and the client of the current one.
    pub async fn status(&self) -> Result<ServerBuildStatus> {
        if let Some(build) = self.current().await? {
            return Ok(ServerBuildStatus {
                unavailable: None,
                client_id: Some(build.client_id),
            });
        }
        Ok(ServerBuildStatus {
            unavailable: self.check().await.err().map(|error| format!("{error:#}")),
            client_id: None,
        })
    }

    /// Prepare the image session and start the build machine. The work
    /// finishes even if the caller stops waiting. Returns the client ID.
    pub async fn start(&self, request: ServerBuildRequest) -> Result<String> {
        let service = self.clone();
        tokio::spawn(async move { service.start_locked(request).await }).await?
    }

    async fn start_locked(&self, request: ServerBuildRequest) -> Result<String> {
        let _busy = self.state.server_builds.busy.lock().await;
        ensure!(
            self.current().await?.is_none(),
            "another image is already being built on this server"
        );
        let bridge = self.check().await?;
        // The virtual card is all an adaptation without saved cards would add.
        ensure!(
            request.source_image_id.is_none() || !request.saved_network_cards.is_empty(),
            "choose the network cards to add to the image"
        );
        let windows_profile = request.windows_profile.clone();
        let mut request: CreateInstallation = serde_json::from_value(serde_json::json!({
            "recipe": "windows",
            "media_id": request.media_id,
            "image_name": request.image_name,
            "size_gb": request.size_gb,
            "windows_image_index": request.windows_image_index,
            "source_image_id": request.source_image_id,
            "source_snapshot": request.source_snapshot,
            "publish_snapshot": request.publish_snapshot,
            "saved_network_cards": request.saved_network_cards,
            "confirm_erase": true,
        }))?;
        request.unattended = true;
        // Not part of the JSON above, which would drop its password.
        request.windows_profile = windows_profile;
        let client = self.register_client(&bridge).await?;
        let client_id = client.id.to_string();
        let result = self.prepare(&client, bridge, request).await;
        if let Err(error) = &result {
            tracing::warn!(client_id, error = %format_args!("{error:#}"), "server image build could not start");
            // Removes everything unless a failed session still owns storage.
            self.advance_logged().await;
        }
        result.map(|()| client_id)
    }

    async fn prepare(
        &self,
        client: &Client,
        bridge: String,
        request: CreateInstallation,
    ) -> Result<()> {
        let build = self.current().await?.context("build record is missing")?;
        let settings = self.state.settings.read().await.clone();
        crate::services::DhcpService::new(settings, self.state.db_pool.clone())
            .reload_clients()
            .await
            .context("could not reserve a network address for the build machine")?;
        self.state.refresh_client_ips().await?;
        let installations = InstallationService::new(self.state.clone());
        let session = installations.create(build.client_id, request).await?;
        let spec = MachineSpec {
            name: build.machine,
            mac: client.mac.to_string(),
            bridge,
        };
        if let Err(error) = self.on_host(move |host| host.start(&spec)).await {
            installations.cancel(&session.id).await?;
            return Err(error);
        }
        Ok(())
    }

    /// Follow the build until the server stops.
    pub fn watch(self) {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(CHECK_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let _busy = self.state.server_builds.busy.lock().await;
                self.advance_logged().await;
            }
        });
    }

    async fn advance_logged(&self) {
        if let Err(error) = self.advance().await {
            // Usually storage sessions that need a moment to close; retried.
            tracing::warn!(error = %format_args!("{error:#}"), "server image build is waiting to continue");
        }
    }

    /// Take the build's next step, if any. The caller holds `busy`.
    async fn advance(&self) -> Result<()> {
        let Some(build) = self.current().await? else {
            return Ok(());
        };
        let installations = InstallationService::new(self.state.clone());
        let session = installations.repository.active(&build.client_id).await?;
        let name = build.machine.clone();
        let running = self.on_host(move |host| host.is_running(&name)).await?;
        let step = next_step(
            session.as_ref().map(|session| session.state.as_str()),
            running,
        );
        let name = build.machine.clone();
        match (step, session) {
            (Step::PowerOn, _) => self.power_on(&build).await,
            (Step::PowerOff, _) => self.on_host(move |host| host.power_off(&name)).await,
            (Step::Close, Some(session)) => {
                if running {
                    self.on_host(move |host| host.power_off(&name)).await?;
                }
                installations.close_recovery(&session.id).await
            }
            (Step::Fail, Some(session)) => self.fail(&installations, &session).await,
            (Step::Remove, _) => self.remove(build).await,
            _ => Ok(()),
        }
    }

    async fn power_on(&self, build: &Build) -> Result<()> {
        let client = self
            .state
            .application
            .clients
            .get_by_string(&build.client_id)
            .await?
            .context("build client is missing")?;
        let spec = MachineSpec {
            name: build.machine.clone(),
            mac: client.mac.to_string(),
            bridge: self.check().await?,
        };
        self.on_host(move |host| host.start(&spec)).await
    }

    async fn fail(
        &self,
        installations: &InstallationService,
        session: &InstallationSession,
    ) -> Result<()> {
        // The last report may have arrived after this session was read. The
        // repository rejects the change then, and the next check sees it.
        installations
            .repository
            .transition(
                session,
                "failed",
                session.progress,
                "The build machine stopped before Windows was installed",
            )
            .await
    }

    async fn remove(&self, build: Build) -> Result<()> {
        let machine = build.machine.clone();
        self.on_host(move |host| host.remove(&machine)).await?;
        crate::api::handlers::client_delete::delete_client(
            axum::extract::State(self.state.clone()),
            axum::extract::Path(build.client_id),
        )
        .await
        .map_err(|status| anyhow::anyhow!("could not remove the build client ({status})"))?;
        tracing::info!(machine = %build.machine, "removed the build machine and its client");
        Ok(())
    }

    async fn current(&self) -> Result<Option<Build>> {
        Ok(
            sqlx::query_as("SELECT client_id, machine FROM server_image_builds LIMIT 1")
                .fetch_optional(&self.state.db_pool)
                .await?,
        )
    }

    /// Returns the network bridge for the build machine.
    async fn check(&self) -> Result<String> {
        let dhcp = self.state.settings.read().await.dhcp.clone();
        ensure!(
            dhcp.enabled,
            "building on this server needs its DHCP service, which is turned off"
        );
        self.on_host(move |host| host.check(&dhcp.next_server_ip))
            .await
    }

    async fn on_host<T: Send + 'static>(
        &self,
        work: impl FnOnce(&dyn BuildMachineHost) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let host = self.state.server_builds.host.clone();
        tokio::task::spawn_blocking(move || work(host.as_ref())).await?
    }

    async fn register_client(&self, bridge: &str) -> Result<Client> {
        let _creation = self
            .state
            .client_mutations
            .lock_resource("client-creation")
            .await;
        let ip = self.free_address(bridge).await?;
        let id = Uuid::new_v4();
        let [a, b, c, ..] = *id.as_bytes();
        let short = format!("{a:02x}{b:02x}{c:02x}");
        let client = Client::create(CreateClient {
            installer_media_id: None,
            enabled: Some(true),
            name: format!("build-vm-{short}"),
            // 52:54:00 is the prefix of QEMU network cards.
            mac: format!("52:54:00:{a:02x}:{b:02x}:{c:02x}"),
            ip: ip.to_string(),
            master: "pending".into(),
            snapshot: None,
            block_store: None,
            block_device: None,
            target_iqn: None,
            pxe_mode: PxeMode::Uefi,
            keep_writeback: false,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap_enabled: false,
        })
        .map_err(|error| anyhow::anyhow!("invalid build client: {error}"))?;
        self.state
            .application
            .client_repository
            .insert(&client)
            .await?;
        let recorded = sqlx::query(
            "INSERT INTO server_image_builds (client_id, machine, created_at) VALUES (?, ?, ?)",
        )
        .bind(client.id.as_str())
        .bind(format!("diskless-build-{short}"))
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&self.state.db_pool)
        .await;
        if let Err(error) = recorded {
            self.state.application.clients.delete(&client.id).await?;
            return Err(error).context("could not record the server image build");
        }
        Ok(client)
    }

    /// A DHCP address no client owns and no device on the network answers to.
    async fn free_address(&self, bridge: &str) -> Result<Ipv4Addr> {
        let dhcp = self.state.settings.read().await.dhcp.clone();
        let mut used: HashSet<Ipv4Addr> = sqlx::query_scalar::<_, String>("SELECT ip FROM clients")
            .fetch_all(&self.state.db_pool)
            .await?
            .iter()
            .chain([&dhcp.next_server_ip, &dhcp.gateway_ip])
            .filter_map(|ip| ip.parse().ok())
            .collect();
        let range = (
            dhcp.start_ip
                .parse()
                .context("DHCP start address is invalid")?,
            dhcp.end_ip.parse().context("DHCP end address is invalid")?,
        );
        for _ in 0..MAX_ADDRESS_PROBES {
            let ip = crate::application::client_groups::next_free_ip(range, &used)
                .context("the DHCP range has no free address for the build machine")?;
            if !crate::utils::network::duplicate_ipv4(bridge, &ip.to_string()).await? {
                return Ok(ip);
            }
            used.insert(ip);
        }
        anyhow::bail!("could not find an unused address in the DHCP range")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct FakeHost {
        running: StdMutex<bool>,
        calls: StdMutex<Vec<String>>,
    }

    impl FakeHost {
        fn record(&self, call: String, running: bool) -> Result<()> {
            self.calls.lock().unwrap().push(call);
            *self.running.lock().unwrap() = running;
            Ok(())
        }
    }

    impl BuildMachineHost for FakeHost {
        fn check(&self, _server_ip: &str) -> Result<String> {
            Ok("br0".into())
        }
        fn start(&self, spec: &MachineSpec) -> Result<()> {
            self.record(format!("start {} {}", spec.name, spec.mac), true)
        }
        fn is_running(&self, _name: &str) -> Result<bool> {
            Ok(*self.running.lock().unwrap())
        }
        fn power_off(&self, name: &str) -> Result<()> {
            self.record(format!("off {name}"), false)
        }
        fn remove(&self, name: &str) -> Result<()> {
            self.record(format!("remove {name}"), false)
        }
    }

    async fn build(
        session_state: Option<&str>,
        running: bool,
    ) -> (ServerBuildService, Arc<FakeHost>) {
        let pool = crate::test_support::migrated_memory_pool().await;
        sqlx::raw_sql(
            "INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at)
             VALUES ('vm', 'build-vm-1', '52:54:00:00:00:01', '192.0.2.10', 'pending', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
             INSERT INTO server_image_builds VALUES ('vm', 'diskless-build-1', '2026-01-01T00:00:00Z');",
        )
        .execute(&pool)
        .await
        .unwrap();
        if let Some(state) = session_state {
            sqlx::query(
                "INSERT INTO installation_sessions (id, client_id, kind, recipe, target_iqn, source_ip, firmware, state, token, config_json, created_at, updated_at)
                 VALUES ('s', 'vm', 'factory', 'windows', 'iqn.test:install', '192.0.2.10', 'uefi', ?, 't', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            )
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        }
        let host = Arc::new(FakeHost::default());
        *host.running.lock().unwrap() = running;
        let mut state = AppState::for_tests(pool);
        state.settings.write().await.dhcp.enabled = false;
        state.server_builds = ServerBuilds::with_host(host.clone());
        (ServerBuildService::new(state), host)
    }

    #[test]
    fn the_machine_is_on_only_while_the_session_needs_it() {
        for (state, off, on) in [
            ("preparing", Step::Nothing, Step::Nothing),
            ("waiting", Step::PowerOn, Step::Nothing),
            ("installing", Step::Fail, Step::Nothing),
            ("adapting", Step::Fail, Step::Nothing),
            // WinPE shuts itself down while the draft is saved.
            ("saving", Step::Nothing, Step::Nothing),
            ("verifying", Step::PowerOn, Step::Nothing),
            ("published", Step::Nothing, Step::PowerOff),
            ("failed", Step::Nothing, Step::PowerOff),
            ("verification_failed", Step::Nothing, Step::PowerOff),
            ("recovery_required", Step::Nothing, Step::PowerOff),
            ("cancelled", Step::Close, Step::Close),
        ] {
            assert_eq!(next_step(Some(state), false), off, "{state} while off");
            assert_eq!(next_step(Some(state), true), on, "{state} while on");
        }
        assert_eq!(next_step(None, true), Step::Remove);
    }

    #[tokio::test]
    async fn a_finished_build_removes_its_machine_and_client() {
        let (service, host) = build(None, true).await;
        service.advance().await.unwrap();
        assert_eq!(*host.calls.lock().unwrap(), ["remove diskless-build-1"]);
        assert_eq!(service.current().await.unwrap(), None);
        let clients: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clients")
            .fetch_one(&service.state.db_pool)
            .await
            .unwrap();
        assert_eq!(clients, 0);
        // Nothing is left to do.
        service.advance().await.unwrap();
        assert_eq!(host.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_verification_boot_switches_the_machine_back_on() {
        let (service, host) = build(Some("verifying"), false).await;
        service.state.settings.write().await.dhcp.enabled = true;
        service.advance().await.unwrap();
        assert_eq!(
            *host.calls.lock().unwrap(),
            ["start diskless-build-1 52:54:00:00:00:01"]
        );
    }

    #[tokio::test]
    async fn a_machine_that_stops_during_installation_fails_the_session() {
        let (service, host) = build(Some("installing"), false).await;
        service.advance().await.unwrap();
        let session = InstallationService::new(service.state.clone())
            .repository
            .get("s")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.state, "failed");
        assert!(host.calls.lock().unwrap().is_empty());
        // The failed session keeps its client until an administrator closes it.
        service.advance().await.unwrap();
        assert!(service.current().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_first_boot_is_switched_off_only_after_it_failed() {
        let (service, host) = build(Some("saving"), true).await;
        let set = |state: &'static str, first_boot: Option<&'static str>| {
            sqlx::query("UPDATE installation_sessions SET state=?, first_boot_state=?")
                .bind(state)
                .bind(first_boot)
                .execute(&service.state.db_pool)
        };
        set("saving", Some("shutting_down")).await.unwrap();
        service.advance().await.unwrap();
        assert!(host.calls.lock().unwrap().is_empty());
        set("verification_failed", None).await.unwrap();
        service.advance().await.unwrap();
        assert_eq!(*host.calls.lock().unwrap(), ["off diskless-build-1"]);
    }

    #[test]
    fn a_build_request_does_not_print_the_account_password() {
        let request = request(serde_json::json!({
            "media_id": "m", "image_name": "image", "size_gb": 64,
            "windows_profile": {"username": "lab", "password": "synthetic-password",
                "locale": "en-US", "input_locale": "en-US", "timezone": "UTC"},
        }));
        let printed = format!("{request:?}");
        assert!(printed.contains("[redacted]"));
        assert!(!printed.contains("synthetic-password"));
    }

    #[tokio::test]
    async fn a_second_build_is_refused_while_one_is_open() {
        let (service, _host) = build(Some("failed"), false).await;
        let error = service
            .start(request(
                serde_json::json!({"media_id": "m", "image_name": "image", "size_gb": 64}),
            ))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("already being built"), "{error}");
        assert_eq!(
            service.status().await.unwrap().client_id.as_deref(),
            Some("vm")
        );
    }

    fn request(body: serde_json::Value) -> ServerBuildRequest {
        serde_json::from_value(body).unwrap()
    }

    #[tokio::test]
    async fn adapting_an_image_here_needs_a_card_to_add() {
        let (service, host) = build(None, false).await;
        service.advance().await.unwrap();
        service.state.settings.write().await.dhcp.enabled = true;
        let error = service
            .start(request(serde_json::json!({
                "media_id": "m",
                "source_image_id": "windows",
                "source_snapshot": "installed",
                "publish_snapshot": "more-cards",
            })))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("choose the network cards"),
            "{error}"
        );
        assert!(service.current().await.unwrap().is_none());
        assert!(!host
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("start")));
    }

    #[tokio::test]
    async fn a_build_needs_the_managed_dhcp_service() {
        let (service, _host) = build(None, false).await;
        service.advance().await.unwrap();
        let status = service.status().await.unwrap();
        assert!(status.unavailable.unwrap().contains("DHCP"));
        assert_eq!(status.client_id, None);
    }
}
