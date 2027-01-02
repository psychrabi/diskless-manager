use crate::api::handlers::client_network_diagnostics;
use crate::api::util::spawn_client_locked;
use crate::persistence::repositories::client;
use crate::persistence::repositories::network_diagnostics;
use crate::persistence::repositories::windows_hardware;
use anyhow::Context;
use axum::{
    extract::{ConnectInfo, Path, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use log::info;
use std::net::SocketAddr;
use tracing::{error, warn};

use crate::{
    domain::{CreateClient, MacAddress, PxeMode},
    persistence::ClientRepository,
    state::AppState,
};

/// Default bind address for the client-enrollment listener.
const DEFAULT_ENROLL_ADDR: &str = "0.0.0.0:4237";

pub fn enroll_address(configured: Option<&str>) -> anyhow::Result<SocketAddr> {
    let value = configured.unwrap_or(DEFAULT_ENROLL_ADDR);
    value
        .parse()
        .map_err(|error| anyhow::anyhow!("invalid enrollment bind address '{value}': {error}"))
}

/// Address at which clients reach the enrollment listener, which also takes
/// their reports. Fails when the listener or `server_ip` is not reachable.
pub(crate) fn client_url(configured: Option<&str>, server_ip: &str) -> anyhow::Result<String> {
    let mut addr = enroll_address(configured)?;
    if addr.ip().is_unspecified() {
        addr.set_ip(
            server_ip
                .trim()
                .parse()
                .with_context(|| format!("invalid HTTP server IP '{server_ip}'"))?,
        );
    }
    anyhow::ensure!(
        !addr.ip().is_loopback() && !addr.ip().is_unspecified() && addr.port() != 0,
        "clients cannot reach the enrollment listener at {addr}"
    );
    Ok(format!("http://{addr}"))
}

/// Stable auto-generated client name for a newly enrolled MAC.
fn client_name_from_mac(mac: &MacAddress) -> String {
    let slug: String = mac
        .as_str()
        .chars()
        .filter(char::is_ascii_hexdigit)
        .collect();
    format!("client-{slug}")
}

/// Enroll an unknown PXE client, then collect its hardware inventory before
/// an administrator enables it and assigns an image.
pub fn enroll_router(state: AppState) -> Router {
    let verification_router = Router::new()
        .route(
            "/api/pxe/installation-verifications",
            post(crate::api::handlers::installation::verify_normal_boot)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            crate::api::middleware::AuthRateLimiter::new(),
            rate_limit_installation_verification,
        ));
    Router::new()
        .route("/enroll/{mac}", get(enroll_client))
        .route("/inventory/{mac}", axum::routing::post(submit_inventory))
        .route(
            "/boot/network-diagnostics/{id}/run.txt",
            get(client_network_diagnostics::run_id),
        )
        .route(
            "/boot/network-diagnostics/{id}/report",
            post(client_network_diagnostics::report)
                .layer(axum::extract::DefaultBodyLimit::max(2048)),
        )
        .route("/boot/net-config/{mac}", get(client_network_config))
        .route("/boot/failed/{mac}", get(report_client_boot_failure))
        .route(
            "/boot/hardware/{mac}",
            post(submit_hardware).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/installer/{id}/{token}/report",
            axum::routing::post(crate::api::handlers::installation::report),
        )
        .route(
            "/api/installer/{id}/{token}/adaptation",
            post(crate::api::handlers::installation::adaptation)
                .layer(axum::extract::DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/installer/{id}/{token}/adaptation/drivers.zip",
            get(crate::api::handlers::installation::adaptation_bundle),
        )
        .route(
            "/api/installer/{id}/{token}/adaptation/cards/{card}/drivers.zip",
            get(crate::api::handlers::installation::saved_card_bundle),
        )
        .route(
            "/api/installer/{id}/{token}/servicer.exe",
            get(crate::api::handlers::installation::servicer_binary),
        )
        .route(
            "/api/installer/{id}/{token}/servicer-gui.exe",
            get(crate::api::handlers::installation::servicer_gui),
        )
        .route(
            "/api/installer/{id}/{token}/{*asset}",
            get(crate::api::handlers::installation::payload),
        )
        .merge(crate::api::routes::reporter_routes())
        .merge(verification_router)
        .with_state(state)
        // Applied to the body, so slow provisioning and downloads are unaffected.
        .layer(tower_http::timeout::RequestBodyTimeoutLayer::new(
            crate::api::middleware::BODY_IDLE_TIMEOUT,
        ))
        .layer(tower::limit::ConcurrencyLimitLayer::new(16))
}

async fn rate_limit_installation_verification(
    axum::extract::State(limiter): axum::extract::State<crate::api::middleware::AuthRateLimiter>,
    request: axum::http::Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?
        .0
        .ip();
    if !limiter.check(&peer.to_string()).await {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    Ok(next.run(request).await)
}

/// Record a boot failure only when the registered client is reporting from its
/// reserved address. The MAC and peer IP together bind this unauthenticated
/// endpoint to the client already known to the PXE server.
async fn report_client_boot_failure(
    State(state): State<AppState>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    Path(mac): Path<String>,
) -> StatusCode {
    let Ok(mac) = MacAddress::parse(&mac) else {
        return StatusCode::NOT_FOUND;
    };
    let repository = ClientRepository::new(state.db_pool.clone());
    let Ok(Some(client)) = repository.find_by_mac(&mac).await else {
        return StatusCode::NOT_FOUND;
    };
    if !client.enabled || !peer_matches_client_ip(&client.ip.to_string(), remote.ip()) {
        return StatusCode::NOT_FOUND;
    }
    match crate::application::client_boot::record_boot_failure(
        &state,
        client.id.as_str(),
        "iPXE reported boot failure",
    )
    .await
    {
        Ok(()) => StatusCode::OK,
        Err(error) => {
            error!(client_id = %client.id, %error, "failed to record iPXE boot failure");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

/// Hardware iPXE read just before booting. Only the client's own network card
/// may describe it, and the reply is never executed.
async fn submit_hardware(
    State(state): State<AppState>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    Path(mac): Path<String>,
    body: String,
) -> (StatusCode, &'static str) {
    let Ok(mac) = MacAddress::parse(&mac) else {
        return (StatusCode::NOT_FOUND, "");
    };
    let client = match ClientRepository::new(state.db_pool.clone())
        .find_by_mac(&mac)
        .await
    {
        Ok(Some(client)) if client.enabled => client,
        Ok(_) => return (StatusCode::NOT_FOUND, ""),
        Err(error) => {
            error!("failed to look up the client reporting hardware: {error:#}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "");
        }
    };
    if !peer_is_client(&client, remote.ip()).await {
        return (StatusCode::NOT_FOUND, "");
    }
    let hardware = crate::application::client_hardware::parse_form(&body);
    match crate::application::client_hardware::save(&state.db_pool, client.id.as_str(), &hardware)
        .await
    {
        Ok(()) => (StatusCode::OK, "ok\n"),
        Err(error) => {
            error!(client_id = %client.id, "failed to record client hardware: {error:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "")
        }
    }
}

pub struct EnrollServer {
    addr: SocketAddr,
    app: Router,
}

pub struct BoundEnrollServer {
    listener: tokio::net::TcpListener,
    app: Router,
}

impl EnrollServer {
    pub fn new(state: AppState, addr: SocketAddr) -> Self {
        Self {
            addr,
            app: enroll_router(state),
        }
    }

    pub async fn bind(self) -> anyhow::Result<BoundEnrollServer> {
        let listener = tokio::net::TcpListener::bind(self.addr)
            .await
            .map_err(|error| {
                anyhow::anyhow!("failed to bind enrollment server to {}: {error}", self.addr)
            })?;
        info!("Enrollment server bound to {}", listener.local_addr()?);
        Ok(BoundEnrollServer {
            listener,
            app: self.app,
        })
    }
}

impl BoundEnrollServer {
    pub async fn serve(
        self,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        info!(
            "Serving client enrollment on {}",
            self.listener.local_addr()?
        );
        axum::serve(
            self.listener,
            self.app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            while !*shutdown.borrow() {
                if shutdown.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .map_err(anyhow::Error::from)
    }
}

fn ipxe_response(script: String) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        script,
    )
        .into_response()
}

async fn release_nvme_export(state: &AppState, client_id: &str) -> anyhow::Result<()> {
    let id = crate::domain::ClientId::from_string(client_id.to_owned())?;
    state.application.nvmeof_boot.release_offline(&id).await?;
    Ok(())
}

/// Clear the boot loader's closed connections in the background, so they do not
/// slow down the OS that starts next. A failure only costs boot time.
fn forget_boot_loader_connections(peer: std::net::IpAddr) {
    let configured = std::env::var("DISKLESS_ENROLL_ADDR").ok();
    tokio::spawn(async move {
        let result = match enroll_address(configured.as_deref()) {
            Ok(addr) => {
                crate::infrastructure::iscsi::discard_boot_loader_connections(peer, addr.port())
                    .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            warn!(%peer, "could not discard closed boot loader connections: {error:#}");
        }
    });
}

/// Whether unknown MACs may currently self-register.
///
/// The window is lazy-expiring: no background job closes it, the check
/// itself enforces the deadline. `None` means closed.
pub fn enrollment_window_open(open_until: Option<i64>, now_unix: i64) -> bool {
    open_until.is_some_and(|until| now_unix < until)
}

/// A client created by [`register_pending_client`].
struct EnrolledClient {
    id: String,
    name: String,
    /// Whether the client joined the default group.
    grouped: bool,
    /// The image it is provisioned from: its group's, else the default image.
    image: Option<EnrollmentImage>,
}

/// The image a newly enrolled client boots.
struct EnrollmentImage {
    master: String,
    snapshot: String,
    /// Windows clients need the WinPE inventory (Boot NIC identity for
    /// driver preparation) before their first boot; Linux clients do not.
    windows: bool,
}

/// Register an unknown MAC as a disabled, unprovisioned client pinning its
/// current lease IP, in the default group when there is one. Returns `None`
/// when the MAC is already registered.
///
/// The record starts without an image so that assigning one goes through
/// the ordinary assignment path, which creates the storage;
/// [`provision_enrolled_client`] does that for the image returned here.
/// Registration itself is gated on the enrollment window by the caller.
async fn register_pending_client(
    state: &AppState,
    mac: MacAddress,
    source_ip: std::net::IpAddr,
) -> anyhow::Result<Option<EnrolledClient>> {
    let _client_guard = state.client_mutations.lock().await;
    let settings = state.settings.read().await.clone();

    let clients = ClientRepository::new(state.db_pool.clone());
    if clients.find_by_mac(&mac).await?.is_some() {
        return Ok(None);
    }

    let name = client_name_from_mac(&mac);
    let request = CreateClient {
        installer_media_id: None,
        enabled: None,
        name: name.clone(),
        mac: mac.to_string(),
        ip: source_ip.to_string(),
        // An image recorded here without storage would never be
        // provisioned: assignment only builds storage when the image changes.
        master: "pending".into(),
        snapshot: None,
        block_store: None,
        block_device: None,
        target_iqn: None,
        pxe_mode: PxeMode::Uefi,
        keep_writeback: true,
        use_game_disk: false,
        game_disks: Vec::new(),
        // Pool clients get credentials on first provisioning, not here.
        chap_enabled: false,
    };
    let mut client = crate::domain::Client::create(request)
        .map_err(|error| anyhow::anyhow!("invalid enrolled client: {error}"))?;
    // Barred from booting until it is provisioned and enabled, either by
    // `provision_enrolled_client` or by an administrator.
    client.enabled = false;

    clients.insert(&client).await?;
    let client_id = client.id.to_string();
    let grouped = join_default_group(&state.db_pool, &client_id).await;
    tracing::info!(
        client = %client.name,
        mac = %client.mac.as_str(),
        ip = %source_ip,
        grouped,
        "registered new client via PXE enrollment"
    );
    let image = match enrollment_image(&state.db_pool, &client_id, grouped).await {
        Ok(image) => image,
        Err(error) => {
            warn!(client = %client.name, "could not resolve the enrolled client's image: {error:#}");
            None
        }
    };

    // Pin the lease IP as a static reservation. Best-effort: a broken or
    // disabled DHCP stack must not prevent the client from appearing in the
    // UI. Retring on the next boot also self-heals transient failures.
    if settings.dhcp.enabled {
        let dhcp = crate::services::DhcpService::new(settings, state.db_pool.clone());
        if let Err(error) = dhcp.generate_client_configs().await {
            warn!(
                client = %client.name,
                "failed to write DHCP reservation for enrolled client: {error:#}"
            );
        } else if let Err(error) = dhcp.validate_config().await {
            warn!(
                client = %client.name,
                "DHCP configuration validation failed after enrollment: {error:#}"
            );
        } else if let Err(error) = dhcp.reload().await {
            warn!(
                client = %client.name,
                "failed to reload DHCP after enrollment: {error:#}"
            );
        }
    }

    if let Err(error) = state.refresh_client_ips().await {
        tracing::warn!(%error, "failed to refresh client IP cache after enrollment");
    }

    Ok(Some(EnrolledClient {
        id: client_id,
        name,
        grouped,
        image,
    }))
}

/// Put a new client in the default group. Returns whether it joined; a
/// failure leaves it ungrouped, which only loses the group's defaults.
async fn join_default_group(pool: &sqlx::SqlitePool, client_id: &str) -> bool {
    use crate::application::client_groups;
    let joined = async {
        let Some(group_id) = client_groups::default_group_id(pool).await? else {
            return anyhow::Ok(false);
        };
        client_groups::set_client_group(pool, client_id, Some(&group_id), true).await?;
        Ok(true)
    };
    joined.await.unwrap_or_else(|error| {
        warn!(
            client_id,
            "could not add enrolled client to the default group: {error:#}"
        );
        false
    })
}

/// The image an enrolled client should boot: its group's (which for the
/// default group falls back to the default image), else the default image.
async fn enrollment_image(
    pool: &sqlx::SqlitePool,
    client_id: &str,
    grouped: bool,
) -> anyhow::Result<Option<EnrollmentImage>> {
    use crate::application::client_groups;
    let image = if grouped {
        client_groups::member_defaults(pool, client_id)
            .await?
            .and_then(|defaults| defaults.image)
    } else {
        client_groups::default_image(pool).await?
    };
    let Some((master, snapshot)) = image else {
        return Ok(None);
    };
    let os_type: Option<String> =
        sqlx::query_scalar("SELECT os_type FROM images WHERE name = ? AND kind != 'snapshot'")
            .bind(&master)
            .fetch_optional(pool)
            .await?;
    Ok(Some(EnrollmentImage {
        windows: os_type.as_deref() == Some("windows"),
        master,
        snapshot,
    }))
}

/// Create a newly enrolled client's storage, then enable it. Returns whether
/// the client is ready to boot.
///
/// A grouped client takes its group's image, writeback policy and game
/// disks through the ordinary group sync; an ungrouped one is assigned the
/// default image. The work runs in a task holding the client's mutation
/// lock, so a dropped enrollment request cannot release the lock while
/// storage is being built. On failure the client stays disabled and
/// unassigned, and an administrator can assign an image as for any client.
async fn provision_enrolled_client(
    state: &AppState,
    id: String,
    name: &str,
    grouped: bool,
    EnrollmentImage {
        master, snapshot, ..
    }: EnrollmentImage,
) -> bool {
    let task_state = state.clone();
    let client_id = id.clone();
    let task = spawn_client_locked(state.client_mutations.clone(), id, None, async move {
        if grouped {
            crate::application::group_sync::sync_client_with_group(&task_state, &client_id, false)
                .await
                .context("failed to provision storage from the group image")?;
        } else {
            let request = crate::core::client::UpdateClientRequest {
                master: Some(master),
                snapshot: Some(snapshot),
                ..Default::default()
            };
            crate::api::handlers::clients::apply_assignment_locked(
                &task_state,
                &client_id,
                request,
            )
            .await
            .context("failed to provision storage from the default image")?;
        }
        let provisioned = task_state
            .application
            .clients
            .get_by_string(&client_id)
            .await?
            .and_then(|client| client.target_iqn)
            .is_some_and(|iqn| !iqn.trim().is_empty());
        anyhow::ensure!(provisioned, "no storage was created for the client");
        task_state
            .application
            .clients
            .set_enabled_flag(&client_id, true)
            .await
            .context("failed to enable the provisioned client")?;
        anyhow::Ok(())
    });
    match task.await {
        Ok(Ok(Ok(()))) => {
            tracing::info!(client = %name, "provisioned and enabled enrolled client");
            true
        }
        Ok(Ok(Err(error))) | Ok(Err(error)) => {
            error!(client = %name, "could not provision enrolled client: {error:#}");
            false
        }
        Err(error) => {
            error!(client = %name, "enrolled client provisioning task stopped: {error}");
            false
        }
    }
}

/// Read-only boot-network profile for a registered, enabled diskless client.
/// Only the client's own reserved source IP can retrieve it. Exposed on the
/// isolated PXE enrollment listener, never on the management API.
async fn client_network_config(
    State(state): State<AppState>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    Path(mac): Path<String>,
) -> Response {
    use axum::{http::StatusCode, Json};
    use serde_json::json;
    let Ok(mac) = MacAddress::parse(&mac) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let repository = ClientRepository::new(state.db_pool.clone());
    let Ok(Some(client)) = repository.find_by_mac(&mac).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !client.enabled || client.ip != remote.ip() || client.target_iqn.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let settings = state.settings.read().await;
    // Configuration comes from the same saved DHCP settings used for PXE.
    // Client-side logic checks the MAC *and* its existing IPv4 before touching
    // gateway or DNS, so a network transition will not reset the SAN NIC.
    let dns = [&settings.dhcp.dns_server1, &settings.dhcp.dns_server2]
        .into_iter()
        .filter(|value| value.parse::<std::net::Ipv4Addr>().is_ok())
        .collect::<Vec<_>>();
    Json(json!({
        "mac": client.mac.as_str().replace(':', ""),
        "ip": client.ip.to_string(),
        "gateway": settings.dhcp.gateway_ip,
        "dns": dns,
    }))
    .into_response()
}

async fn enroll_client(
    State(state): State<AppState>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    Path(mac): Path<String>,
) -> Response {
    let parsed = match MacAddress::parse(&mac) {
        Ok(parsed) => parsed,
        Err(error) => {
            warn!(mac = %mac, "rejected enrollment request with invalid MAC: {error}");
            return ipxe_response(crate::infrastructure::pxe::render_enrollment_invalid_mac());
        }
    };

    let clients = ClientRepository::new(state.db_pool.clone());
    let enroll_started = std::time::Instant::now();
    let enroll_mac = parsed.to_string();
    let script = match clients.find_by_mac(&parsed).await {
        Ok(Some(client)) => {
            // Binding gate: a disabled record never boots, even when it
            // is fully provisioned. This is what stops decommissioned
            // machines and lets admins quarantine a client instantly.
            if !client.enabled {
                tracing::info!(
                    client = %client.name,
                    mac = %parsed.as_str(),
                    "disabled client attempted to boot; denying"
                );
                crate::infrastructure::pxe::render_enrollment_disabled()
            } else if consume_inventory_boot_request(&state, &parsed).await {
                crate::infrastructure::pxe::render_inventory_boot()
            } else if let Some(run_id) = take_network_diagnostics(&state, &client, remote).await {
                crate::infrastructure::pxe::render_network_diagnostics_boot(&run_id)
            } else {
                // An installation session boots a client that has no image yet.
                let provisioning = (!client.master.trim().is_empty() && client.master != "pending")
                    || has_installation_session(&state, client.id.as_str()).await;
                let script = if provisioning
                    && !may_receive_credentials(&state, &client, remote.ip()).await
                {
                    // The boot script carries the CHAP secret or NVMe host ID. A MAC in the
                    // URL is not proof of identity: any machine can send one.
                    warn!(
                        client = %client.name,
                        peer = %remote.ip(),
                        "refused boot credentials: the request did not come from this client's network card"
                    );
                    crate::infrastructure::pxe::render_enrollment_wrong_peer()
                } else if provisioning {
                    let client_id = client.id.to_string();
                    let lock_client_id = client_id.clone();
                    let requesting_mac = parsed.to_string();
                    let task_state = state.clone();
                    let receive = spawn_client_locked(
                        task_state.client_mutations.clone(),
                        lock_client_id,
                        Some(std::time::Duration::from_secs(2)),
                        async move {
                            // An export left from the previous run would block
                            // changing the client's disk.
                            if let Err(error) = release_nvme_export(&task_state, &client_id).await {
                                warn!(
                                    client_id,
                                    "could not release the previous NVMe export: {error:#}"
                                );
                            }
                            // The client is not connected yet: take its
                            // group's settings and current game versions
                            // before its storage is made ready.
                            crate::application::group_sync::prepare_boot(&task_state, &client_id)
                                .await;
                            let result = crate::application::client_boot::ensure_client_boot_ready(
                                &task_state,
                                &client_id,
                                &requesting_mac,
                            )
                            .await;
                            if let Err(error) = &result {
                                if let Err(record_error) =
                                    crate::application::client_boot::record_boot_failure(
                                        &task_state,
                                        &client_id,
                                        &format!("{error:#}"),
                                    )
                                    .await
                                {
                                    error!(
                                    client_id,
                                    "failed to persist PXE readiness diagnostics: {record_error:#}"
                                );
                                }
                            }
                            result.map_err(|error| format!("{error:#}"))
                        },
                    );
                    match receive.await {
                        Ok(Ok(Ok(script))) => {
                            forget_boot_loader_connections(remote.ip());
                            script
                        }
                        Ok(Ok(Err(error))) => {
                            warn!(client = %client.name, "PXE storage readiness deferred: {error}");
                            crate::infrastructure::pxe::render_enrollment_retry()
                        }
                        Ok(Err(error)) => {
                            warn!(client = %client.name, "PXE storage readiness busy: {error}");
                            crate::infrastructure::pxe::render_enrollment_retry()
                        }
                        Err(error) => {
                            warn!(client = %client.name, "PXE storage readiness task stopped: {error}");
                            crate::infrastructure::pxe::render_enrollment_retry()
                        }
                    }
                } else {
                    tracing::info!(
                        client = %client.name,
                        mac = %parsed.as_str(),
                        "enrolled client is awaiting an image assignment"
                    );
                    crate::infrastructure::pxe::render_enrollment_pending()
                };
                crate::infrastructure::pxe::with_hardware_report(&script)
            }
        }
        Ok(None) => {
            // Unknown machines may only self-register inside an
            // admin-opened window. Outside it they cannot distinguish
            // "closed" from "nonexistent" beyond the reboot loop, unless an
            // administrator published a live-boot menu for unregistered
            // machines.
            let (window_open, live_menu) = {
                let settings = state.settings.read().await;
                (
                    enrollment_window_open(
                        settings.enrollment.open_until,
                        chrono::Utc::now().timestamp(),
                    ),
                    (settings.live_boot.enabled && !settings.live_boot.entries.is_empty()).then(
                        || {
                            crate::infrastructure::pxe::live_boot::render_live_boot_menu(
                                &settings.live_boot.entries,
                            )
                        },
                    ),
                )
            };
            if !window_open {
                tracing::info!(
                    mac = %parsed.as_str(),
                    "rejected enrollment outside the registration window"
                );
                live_menu.unwrap_or_else(crate::infrastructure::pxe::render_enrollment_closed)
            } else {
                match register_pending_client(&state, parsed, remote.ip()).await {
                    Ok(Some(EnrolledClient {
                        id,
                        name,
                        grouped,
                        image: Some(image),
                    })) => {
                        let windows = image.windows;
                        // A Windows client first boots WinPE to record its
                        // Boot NIC; WinPE then returns to this dispatcher,
                        // which boots the provisioned disk. A Linux client
                        // continues straight to its disk.
                        if provision_enrolled_client(&state, id, &name, grouped, image).await
                            && !windows
                        {
                            crate::infrastructure::pxe::render_enrollment_continue()
                        } else {
                            crate::infrastructure::pxe::render_inventory_boot()
                        }
                    }
                    Ok(_) => crate::infrastructure::pxe::render_inventory_boot(),
                    Err(error) => {
                        error!("failed to register enrolled client: {error:#}");
                        crate::infrastructure::pxe::render_enrollment_pending()
                    }
                }
            }
        }
        Err(error) => {
            error!("failed to look up client during enrollment: {error:#}");
            crate::infrastructure::pxe::render_enrollment_pending()
        }
    };

    tracing::info!(
        mac = %enroll_mac,
        elapsed_ms = enroll_started.elapsed().as_millis(),
        "PXE enrollment script served"
    );
    ipxe_response(script)
}

async fn has_installation_session(state: &AppState, client_id: &str) -> bool {
    crate::application::installation_service::InstallationService::new(state.clone())
        .repository
        .active(client_id)
        .await
        .map(|session| session.is_some())
        .unwrap_or_else(|error| {
            // Readiness reports the same failure and lets the client retry.
            warn!(
                client_id,
                "could not look up installation sessions: {error:#}"
            );
            true
        })
}

async fn take_network_diagnostics(
    state: &AppState,
    client: &crate::domain::Client,
    peer: SocketAddr,
) -> Option<String> {
    if client.ip != peer.ip().to_canonical() {
        return None;
    }
    match network_diagnostics::take(
        &state.db_pool,
        client.id.as_str(),
        client.mac.as_str(),
        &client.ip.to_string(),
        chrono::Utc::now().timestamp(),
    )
    .await
    {
        Ok(run) => run,
        Err(error) => {
            tracing::error!(client_id = %client.id, %error, "failed to dispatch network diagnostics");
            None
        }
    }
}

/// Inventory submitted from WinPE for an already registered client.
///
/// The request source must match that client's recorded PXE address. The MAC
/// is only a lookup key, and matching drivers still uses hardware IDs.
async fn submit_inventory(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(mac): Path<String>,
    Json(payload): Json<crate::infrastructure::pxe::NicInventoryPayload>,
) -> (StatusCode, Json<serde_json::Value>) {
    let parsed = match MacAddress::parse(&mac) {
        Ok(parsed) => parsed,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": "invalid MAC address"})),
            )
        }
    };
    let validated = match crate::infrastructure::pxe::parse_inventory_payload(&payload) {
        Ok(validated) => validated,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": error.to_string()})),
            )
        }
    };
    let client = client::id_and_ip_by_mac(&state.db_pool, parsed.as_str()).await;
    let client_id = match client {
        Ok(Some((client_id, Some(client_ip)))) if peer_matches_client_ip(&client_ip, peer.ip()) => {
            client_id
        }
        Ok(_) => {
            return (
                StatusCode::FORBIDDEN,
                Json(
                    serde_json::json!({"ok": false, "error": "inventory submission is not authorized for this client address"}),
                ),
            );
        }
        Err(error) => {
            error!("failed to authorize NIC inventory submission: {error:#}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"ok": false, "error": "failed to authorize inventory"})),
            );
        }
    };
    let observed_at = chrono::Utc::now().to_rfc3339();
    let stored = windows_hardware::upsert_nic_inventory(
        &state.db_pool,
        windows_hardware::NicInventory {
            mac: parsed.as_str(),
            client_id: &client_id,
            boot_nic_ids: &serde_json::to_string(&validated.boot_nic_ids).unwrap_or_default(),
            boot_nic_instance_id: validated.boot_nic_instance_id.as_deref(),
            secondary_ids: &serde_json::to_string(&validated.secondary_ids).unwrap_or_default(),
            architecture: &validated.architecture,
            firmware: &validated.firmware.to_string(),
            subvendor_id: validated.subvendor_id.as_deref().unwrap_or_default(),
            subdevice_id: validated.subdevice_id.as_deref().unwrap_or_default(),
            observed_at: &observed_at,
        },
    )
    .await;
    if let Err(error) = stored {
        error!("failed to store NIC inventory: {error:#}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": "failed to store inventory"})),
        );
    }
    tracing::info!(
        mac = %parsed.as_str(),
        client_id,
        peer_ip = %peer.ip(),
        boot_nics = validated.boot_nic_ids.len(),
        "stored preboot NIC inventory"
    );
    if validated.firmware != crate::infrastructure::pxe::FirmwareInterface::Unknown
        && !validated.architecture.is_empty()
    {
        if let Err(error) = state
            .hardware_identity_service()
            .observe(
                &client_id,
                &validated.boot_nic_ids,
                &validated.architecture,
                &validated.firmware.to_string(),
            )
            .await
        {
            tracing::warn!(client_id, %error, "hardware profile observation failed");
        }
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({"ok": true, "mac": parsed.as_str()})),
    )
}

/// Whether a request really comes from this client. The kernel's neighbour
/// table names the network card behind a local address, which still works when
/// another DHCP server handed out an unexpected one. A routed peer has no
/// entry and must use the client's reserved address.
async fn peer_is_client(client: &crate::domain::Client, peer: std::net::IpAddr) -> bool {
    let table = tokio::fs::read_to_string("/proc/net/arp")
        .await
        .unwrap_or_default();
    match neighbour_mac(&table, peer) {
        Some(mac) => mac == client.mac,
        None => peer_matches_client_ip(&client.ip.to_string(), peer),
    }
}

/// Whether this peer may have the client's boot script, which carries the CHAP
/// secret or the NVMe host ID when the client uses them.
async fn may_receive_credentials(
    state: &AppState,
    client: &crate::domain::Client,
    peer: std::net::IpAddr,
) -> bool {
    let nvme_enabled = state
        .settings
        .read()
        .await
        .client_features
        .enable_experimental_nvme_target;
    let nvme = nvme_enabled
        && state
            .application
            .nvmeof_boot
            .boots_over_nvme(&client.id)
            .await
            .unwrap_or_else(|error| {
                warn!(client = %client.name, "could not read the NVMe boot choice: {error:#}");
                true
            });
    // The NVMe port is open to the reserved address only, so a client that got
    // another one could not reach its disk.
    if nvme && !peer_matches_client_ip(&client.ip.to_string(), peer) {
        return false;
    }
    !(nvme || client.chap_enabled) || peer_is_client(client, peer).await
}

fn neighbour_mac(table: &str, peer: std::net::IpAddr) -> Option<MacAddress> {
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        let (address, mac) = (fields.first()?, fields.get(3)?);
        // An unresolved neighbour is listed with an all-zero address.
        if !peer_matches_client_ip(address, peer) || *mac == "00:00:00:00:00:00" {
            return None;
        }
        MacAddress::parse(mac).ok()
    })
}

fn peer_matches_client_ip(client_ip: &str, peer: std::net::IpAddr) -> bool {
    fn normalize(address: std::net::IpAddr) -> std::net::IpAddr {
        match address {
            std::net::IpAddr::V6(v6) => v6
                .to_ipv4_mapped()
                .map(std::net::IpAddr::V4)
                .unwrap_or(address),
            other => other,
        }
    }
    client_ip
        .parse::<std::net::IpAddr>()
        .is_ok_and(|client_ip| normalize(client_ip) == normalize(peer))
}

/// Consume the one-shot request before sending the client to WinPE. If it never
/// uploads inventory or fails to boot, its next request returns to normal PXE.
async fn consume_inventory_boot_request(state: &AppState, mac: &MacAddress) -> bool {
    client::consume_inventory_boot(&state.db_pool, mac.as_str())
        .await
        .ok()
        .is_some_and(|result| result.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::util::spawn_locked;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::{collections::HashMap, path::Path, sync::Mutex};
    use tower::ServiceExt;

    use crate::{
        application::storage_service::{GameMaster, StorageService},
        infrastructure::{
            image::{ImageBackend, ImageBackendInfo},
            iscsi::{
                ChapCredentials, IscsiLunState, IscsiProvisioner, IscsiTargetSpec, IscsiTargetState,
            },
        },
    };

    #[derive(Default)]
    struct FakeImage(Mutex<HashMap<String, String>>);

    impl ImageBackend for FakeImage {
        fn validate_unmounted(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn settle_device_changes(&self, _volumes: &[&str]) -> anyhow::Result<()> {
            Ok(())
        }
        fn clone_origin(&self, name: &str) -> anyhow::Result<Option<String>> {
            Ok(self.0.lock().unwrap().get(name).cloned())
        }
        fn exists(&self, name: &str) -> anyhow::Result<bool> {
            Ok(self.0.lock().unwrap().contains_key(name))
        }
        fn create_volume(&self, _: &str, _: u64) -> anyhow::Result<()> {
            Ok(())
        }
        fn destroy(&self, name: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().remove(name);
            Ok(())
        }
        fn rename(&self, _: &str, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        fn clone_image(&self, source: &str, destination: &str) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .insert(destination.into(), source.into());
            Ok(())
        }
        fn create_snapshot(&self, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn destroy_snapshot(&self, _: &str, _: &str) -> anyhow::Result<()> {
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
            anyhow::bail!("unused")
        }
        fn set_os_type(&self, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn image_parent(&self) -> anyhow::Result<String> {
            Ok("pool".into())
        }
    }

    #[derive(Default)]
    struct FakeIscsi {
        luns: Mutex<Vec<IscsiLunState>>,
        creates: Mutex<usize>,
        acl: Mutex<Option<String>>,
        chap_updates: Mutex<usize>,
    }

    impl IscsiProvisioner for FakeIscsi {
        fn create_target(&self, spec: &IscsiTargetSpec) -> anyhow::Result<()> {
            *self.creates.lock().unwrap() += 1;
            *self.luns.lock().unwrap() = spec
                .luns
                .iter()
                .map(|lun| IscsiLunState {
                    lun: lun.lun,
                    backstore: lun.backstore.clone(),
                    exists: true,
                    backstore_exists: true,
                    block_device_matches: true,
                })
                .collect();
            Ok(())
        }
        fn ensure_initiator_acl(&self, spec: &IscsiTargetSpec) -> anyhow::Result<()> {
            *self.acl.lock().unwrap() = spec.initiator_iqn.clone();
            Ok(())
        }
        fn remove_target(&self, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("unexpected removal")
        }
        fn remove_target_with_backstores(&self, _: &str, _: &[String]) -> anyhow::Result<()> {
            anyhow::bail!("unexpected removal")
        }
        fn target_exists(&self, _: &str) -> anyhow::Result<bool> {
            Ok(!self.luns.lock().unwrap().is_empty())
        }
        fn set_chap_auth(&self, _: &str, _: Option<&ChapCredentials>) -> anyhow::Result<()> {
            *self.chap_updates.lock().unwrap() += 1;
            Ok(())
        }
        fn list_target_luns(&self, _: &str) -> anyhow::Result<Vec<IscsiLunState>> {
            Ok(self.luns.lock().unwrap().clone())
        }
        fn inspect_target(&self, spec: &IscsiTargetSpec) -> anyhow::Result<IscsiTargetState> {
            let attached = self.luns.lock().unwrap().clone();
            let exists = !attached.is_empty();
            let luns = if exists {
                attached
            } else {
                spec.luns
                    .iter()
                    .map(|lun| IscsiLunState {
                        lun: lun.lun,
                        backstore: lun.backstore.clone(),
                        exists: false,
                        backstore_exists: false,
                        block_device_matches: false,
                    })
                    .collect()
            };
            Ok(IscsiTargetState::from_luns(
                spec.target_iqn.clone(),
                exists,
                luns,
                exists,
            ))
        }
        fn verify_named_file_lun_mappings(&self, spec: &IscsiTargetSpec) -> anyhow::Result<()> {
            if spec
                .luns
                .iter()
                .any(|lun| lun.backing == crate::infrastructure::iscsi::IscsiLunBacking::File)
            {
                anyhow::ensure!(
                    spec.initiator_iqn.is_some(),
                    "named file LUN mapping is missing"
                );
                anyhow::ensure!(
                    self.acl.lock().unwrap().as_deref() == spec.initiator_iqn.as_deref(),
                    "named file LUN mapping is missing"
                );
            }
            Ok(())
        }
        fn reconcile(&self, spec: &IscsiTargetSpec) -> anyhow::Result<()> {
            self.create_target(spec)
        }
    }

    async fn test_state() -> AppState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        AppState::for_tests(pool)
    }

    async fn post_inventory(
        state: &AppState,
        mac: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        post_inventory_from(state, mac, body, "192.0.2.50").await
    }

    async fn post_inventory_from(
        state: &AppState,
        mac: &str,
        body: serde_json::Value,
        peer_ip: &str,
    ) -> (StatusCode, serde_json::Value) {
        let app = enroll_router(state.clone());
        let peer: ConnectInfo<SocketAddr> = ConnectInfo(
            format!("{peer_ip}:68")
                .parse()
                .expect("test peer must parse"),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/inventory/{mac}"))
                    .extension(peer)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap_or_default();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::json!(null)),
        )
    }

    fn inventory_body() -> serde_json::Value {
        serde_json::json!({
            "boot_nic_ids": ["PCI\\VEN_8086&DEV_15F3"],
            "boot_nic_instance_id": r"PCI\VEN_8086&DEV_15F3\3&11583659&0&FE",
            "secondary_ids": ["PCI\\VEN_10EC&DEV_8168"],
            "architecture": "AMD64",
            "firmware": "uefi",
            "subvendor_id": "8086",
            "subdevice_id": "15F3",
        })
    }

    async fn get_enroll(state: &AppState, mac: &str) -> (StatusCode, String) {
        let app = enroll_router(state.clone());
        let peer: ConnectInfo<SocketAddr> =
            ConnectInfo("192.0.2.50:68".parse().expect("test peer must parse"));
        let response = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/enroll/{mac}"))
                    .extension(peer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap_or_default();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn a_client_reports_its_own_hardware_and_only_administrators_read_it() {
        let (state, app, admin, user) = crate::api::security_tests::setup().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('hw', 'hw', '02:00:00:00:00:0f', '192.0.2.50', 'pending', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let (_, script) = get_enroll(&state, "02000000000f").await;
        assert!(script.starts_with("#!ipxe\n"));
        assert!(script.contains(":4237/boot/hardware/${client-mac}##params=hw"));

        let view = |token: String| {
            let app = app.clone();
            async move {
                let request = Request::builder()
                    .uri("/api/clients/hw/hardware")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap();
                let response = app.oneshot(request).await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 65_536)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                (status, body)
            }
        };
        assert_eq!(view(user).await.0, StatusCode::FORBIDDEN);
        let (status, empty) = view(admin.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(empty["hardware"].is_null());

        for (peer, board, expected) in [
            ("192.0.2.50:68", "First", StatusCode::OK),
            ("192.0.2.50:68", "Second", StatusCode::OK),
            ("192.0.2.51:68", "Forged", StatusCode::NOT_FOUND),
        ] {
            let response = enroll_router(state.clone())
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/boot/hardware/02000000000f")
                        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(format!("board_product={board}")))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        let (_, stored) = view(admin).await;
        assert_eq!(stored["hardware"]["board_product"], "Second");
        assert!(stored["reported_at"].is_string());

        // A disabled machine is denied and is not asked for anything.
        sqlx::query("UPDATE clients SET enabled = 0")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let (_, script) = get_enroll(&state, "02000000000f").await;
        assert!(!script.contains("/boot/hardware/"));
    }

    #[tokio::test]
    async fn boot_failure_report_is_recorded_only_for_the_client_reserved_ip() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('report-client', 'report-client', '02:00:00:00:00:0d', '192.0.2.13', 'pool/master', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();

        for (peer_ip, expected) in [
            ("192.0.2.99", StatusCode::NOT_FOUND),
            ("192.0.2.13", StatusCode::OK),
        ] {
            let peer: ConnectInfo<SocketAddr> = ConnectInfo(
                format!("{peer_ip}:68")
                    .parse()
                    .expect("test peer must parse"),
            );
            let response = enroll_router(state.clone())
                .oneshot(
                    Request::builder()
                        .uri("/boot/failed/02:00:00:00:00:0d")
                        .extension(peer)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }

        let diagnostic: (i64, String) = sqlx::query_as(
            "SELECT failures, last_error FROM client_boot_failures WHERE client_id = 'report-client'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert_eq!(diagnostic, (1, "iPXE reported boot failure".into()));
    }

    #[tokio::test]
    async fn assigned_boot_creates_boot_and_selected_game_luns_before_returning_menu() {
        let mut state = test_state().await;
        let image = std::sync::Arc::new(FakeImage::default());
        let iscsi = std::sync::Arc::new(FakeIscsi::default());
        let storage =
            StorageService::new(image.clone(), iscsi.clone()).with_test_game_masters(vec![
                GameMaster {
                    dataset: "pool/games/game".into(),
                    disk_type: "game".into(),
                    size_bytes: Some(1024),
                },
            ]);
        std::sync::Arc::get_mut(&mut state.application)
            .expect("test application has one owner")
            .storage = std::sync::Arc::new(storage);
        let root = tempfile::tempdir().unwrap();
        let menu = root.path().join("clients/02000000000d.ipxe");
        std::fs::create_dir_all(menu.parent().unwrap()).unwrap();
        std::fs::write(&menu, "#!ipxe\necho custom menu\n").unwrap();
        state.settings.write().await.http.root_dir = root.path().display().to_string();
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, snapshot, writeback, block_device, block_store, target_iqn, keep_writeback, use_game_disk, enabled, created_at, updated_at) VALUES ('boot-game', 'client-boot-game', '02:00:00:00:00:0d', '192.0.2.13', 'pool/master', 'pool/master@ready', 'pool/clients/boot-game', '/dev/zvol/pool/clients/boot-game', 'block_boot_game', 'iqn.test:boot-game', 1, 1, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO client_game_disks(client_id, master_dataset) VALUES ('boot-game', 'pool/games/game')")
            .execute(&state.db_pool)
            .await
            .unwrap();

        let ((_, first), (_, second)) = tokio::join!(
            get_enroll(&state, "02:00:00:00:00:0d"),
            get_enroll(&state, "02:00:00:00:00:0d"),
        );

        assert!(first.contains("custom menu") || second.contains("custom menu"));
        for response in [&first, &second] {
            if !response.contains("custom menu") {
                assert!(response.contains("storage is not ready yet"));
            }
        }
        let (_, retry) = get_enroll(&state, "02:00:00:00:00:0d").await;
        assert!(retry.contains("custom menu"));
        assert!(image.exists("pool/clients/boot-game").unwrap());
        assert!(image.exists("pool/games/boot-game-game-games").unwrap());
        assert_eq!(*iscsi.creates.lock().unwrap(), 1);
        assert_eq!(iscsi.luns.lock().unwrap().len(), 2);
        assert_eq!(
            iscsi.acl.lock().unwrap().as_deref(),
            Some("iqn.2026-01.client:client.client-boot-game")
        );
        let reset: (Option<i64>, i64, i64, Option<String>) = sqlx::query_as(
            "SELECT offline_since, completed, failures, last_error FROM client_offline_resets WHERE client_id = 'boot-game'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert_eq!(reset, (None, 0, 0, None));
    }

    #[tokio::test]
    async fn active_super_session_without_installer_media_boots_the_working_clone() {
        let mut state = test_state().await;
        let image = std::sync::Arc::new(FakeImage::default());
        let iscsi = std::sync::Arc::new(FakeIscsi::default());
        let storage = StorageService::new(image, iscsi.clone());
        std::sync::Arc::get_mut(&mut state.application)
            .expect("test application has one owner")
            .storage = std::sync::Arc::new(storage);
        let root = tempfile::tempdir().unwrap();
        state.settings.write().await.http.root_dir = root.path().display().to_string();
        sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, created_at, updated_at) VALUES ('super-master', 'pool/master', 'master', 'linux', 50, '/dev/zvol/pool/master', 'raw', 'ready', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, block_device, block_store, target_iqn, mode, enabled, created_at, updated_at) VALUES ('super-boot', 'super-boot', '02:00:00:00:00:0e', '192.0.2.14', 'pool/master', '/dev/zvol/pool/master', 'block_super_boot', 'iqn.test:super-boot', 'super', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO super_sessions (id, client_id, prior_image_id, working_origin_snapshot, working_clone, installer_media_id, verification_only, state, created_at, updated_at) VALUES ('super-session', 'super-boot', 'super-master', 'pool/master@v1', 'pool/super-working-session1', NULL, 0, 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        *iscsi.luns.lock().unwrap() = vec![IscsiLunState {
            lun: 0,
            backstore: "super_super-working-session1".into(),
            exists: true,
            backstore_exists: true,
            block_device_matches: true,
        }];

        let script = crate::application::client_boot::ensure_client_boot_ready(
            &state,
            "super-boot",
            "02:00:00:00:00:0e",
        )
        .await
        .unwrap();

        assert!(script.contains("iqn.test:super-boot"), "{script}");
        assert!(
            !script.to_ascii_lowercase().contains("installer"),
            "{script}"
        );
        assert_eq!(*iscsi.creates.lock().unwrap(), 0);
        assert_eq!(iscsi.luns.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn boot_readiness_rejects_mac_rebound_before_storage_mutation() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, snapshot, writeback, block_device, block_store, target_iqn, keep_writeback, use_game_disk, enabled, created_at, updated_at) VALUES ('boot-rebound', 'client-rebound', '02:00:00:00:00:0d', '192.0.2.13', 'pool/master', 'pool/master@ready', 'pool/clients/rebound', '/dev/zvol/pool/clients/rebound', 'block_rebound', 'iqn.test:rebound', 1, 0, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();

        let error = crate::application::client_boot::ensure_client_boot_ready(
            &state,
            "boot-rebound",
            "02:00:00:00:00:fe",
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("reassigned"));
        let reset_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM client_offline_resets")
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(reset_rows, 0);
    }

    #[test]
    fn neighbour_table_names_the_card_behind_an_address() {
        let table = "IP address       HW type     Flags       HW address            Mask     Device\n\
                     192.0.2.50       0x1         0x2         02:00:00:00:00:0d     *        eth0\n\
                     192.0.2.51       0x1         0x0         00:00:00:00:00:00     *        eth0\n";
        let mac = |ip: &str| super::neighbour_mac(table, ip.parse().unwrap());
        assert_eq!(
            mac("192.0.2.50"),
            Some(MacAddress::parse("02:00:00:00:00:0d").unwrap())
        );
        assert_eq!(mac("::ffff:192.0.2.50"), mac("192.0.2.50"));
        assert_eq!(mac("192.0.2.51"), None);
        assert_eq!(mac("192.0.2.5"), None);
    }

    #[tokio::test]
    async fn a_stalled_upload_releases_its_slot() {
        let state = test_state().await;
        // Skip the wait. The handler reads the body before using the database.
        tokio::time::pause();
        let peer: ConnectInfo<SocketAddr> = ConnectInfo("192.0.2.50:68".parse().unwrap());
        let request = Request::builder()
            .method("POST")
            .uri("/inventory/02:00:00:00:00:0d")
            .extension(peer)
            .header("content-type", "application/json")
            .body(Body::from_stream(futures::stream::pending::<
                Result<axum::body::Bytes, std::io::Error>,
            >()))
            .unwrap();
        let response = tokio::time::timeout(
            crate::api::middleware::BODY_IDLE_TIMEOUT * 2,
            enroll_router(state).oneshot(request),
        )
        .await
        .expect("a silent body must not hold the request open")
        .unwrap();
        assert!(!response.status().is_success());
    }

    /// Images point their reporter at this listener; a missing route leaves
    /// booted clients without a console or driver report.
    #[tokio::test]
    async fn booted_clients_reach_every_reporter_route() {
        let state = test_state().await;
        for uri in [
            "/api/pxe/remote-console/ultravnc",
            "/api/pxe/remote-console/ultravnc/winvnc.exe",
            "/api/pxe/remote-console/register",
            "/api/pxe/network-drivers/reports",
        ] {
            // An unsupported method tells a missing route (404) from a handler
            // that does not know the client.
            let request = Request::delete(uri).body(Body::empty()).unwrap();
            let response = enroll_router(state.clone()).oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{uri}");
        }
    }

    #[tokio::test]
    async fn chap_credentials_are_refused_to_another_machine() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, target_iqn, chap_enabled, chap_user, chap_secret, created_at, updated_at) VALUES ('chap', 'chap', '02:00:00:00:00:cc', '192.0.2.77', 'pool/master', 1, 'iqn.test:chap', 1, 'synthetic-user', 'synthetic-password', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool).await.unwrap();
        // The test peer is 192.0.2.50, not the client's 192.0.2.77.
        let (_, script) = get_enroll(&state, "02:00:00:00:00:cc").await;
        assert!(script.contains("does not match"), "{script}");
        assert!(!script.contains("synthetic-password"));
    }

    #[tokio::test]
    async fn the_nvme_host_id_is_refused_to_another_machine() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, target_iqn, nvme_boot, created_at, updated_at) VALUES ('nvme', 'nvme', '02:00:00:00:00:cd', '192.0.2.77', 'pool/master', 1, 'iqn.test:nvme', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool).await.unwrap();
        let client = ClientRepository::new(state.db_pool.clone())
            .find_by_mac(&MacAddress::parse("02:00:00:00:00:cd").unwrap())
            .await
            .unwrap()
            .unwrap();
        let may = |peer: &str| {
            let (state, client) = (state.clone(), client.clone());
            let peer = peer.parse().unwrap();
            async move { may_receive_credentials(&state, &client, peer).await }
        };
        // Without the feature the script boots over iSCSI and has no secret.
        assert!(may("192.0.2.50").await);

        state
            .settings
            .write()
            .await
            .client_features
            .enable_experimental_nvme_target = true;
        assert!(may("192.0.2.77").await);
        assert!(!may("192.0.2.50").await);
        let (_, script) = get_enroll(&state, "02:00:00:00:00:cd").await;
        assert!(script.contains("does not match"), "{script}");
    }

    #[tokio::test]
    async fn busy_boot_returns_retry_without_late_provisioning() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('busy-boot', 'busy-boot', '02:00:00:00:00:ee', '192.0.2.16', 'pool/master', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool).await.unwrap();
        let guard = state.client_mutations.lock().await;
        let (_, script) = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            get_enroll(&state, "02:00:00:00:00:ee"),
        )
        .await
        .unwrap();
        assert!(!script.contains("chain --replace"));
        assert!(script.contains("sleep 10"));
        drop(guard);
        tokio::task::yield_now().await;
        let failures: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM client_boot_failures")
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(failures, 0);
    }

    #[tokio::test]
    async fn assigned_client_without_target_can_take_inventory_boot() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, inventory_boot_requested, enabled, created_at, updated_at) VALUES ('inventory-assigned', 'inventory-assigned', '02:00:00:00:00:ef', '192.0.2.15', 'pool/master', 1, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool).await.unwrap();
        let (_, script) = get_enroll(&state, "02:00:00:00:00:ef").await;
        assert!(script.contains("boot-inventory.wim"));
        let requested: i64 = sqlx::query_scalar(
            "SELECT inventory_boot_requested FROM clients WHERE id = 'inventory-assigned'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert_eq!(requested, 0);
    }

    #[tokio::test]
    async fn a_client_without_an_image_boots_its_installation_session() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('vm', 'build-vm', '52:54:00:00:00:01', '192.0.2.50', 'pending', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool).await.unwrap();
        let (_, waiting) = get_enroll(&state, "52:54:00:00:00:01").await;
        assert!(!waiting.contains("Image save is in progress"));

        sqlx::query("INSERT INTO installation_sessions (id, client_id, kind, recipe, target_iqn, source_ip, firmware, state, token, config_json, created_at, updated_at) VALUES ('s', 'vm', 'factory', 'windows', 'iqn.test:install', '192.0.2.50', 'uefi', 'saving', 't', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool).await.unwrap();
        let (_, script) = get_enroll(&state, "52:54:00:00:00:01").await;
        assert!(script.contains("Image save is in progress"), "{script}");
    }

    /// State with fake storage and no host side effects: DHCP is off and
    /// generated iPXE menus go to a temporary directory.
    async fn enrollment_state(
        root: &std::path::Path,
    ) -> (
        AppState,
        std::sync::Arc<FakeImage>,
        std::sync::Arc<FakeIscsi>,
    ) {
        let mut state = test_state().await;
        let image = std::sync::Arc::new(FakeImage::default());
        let iscsi = std::sync::Arc::new(FakeIscsi::default());
        std::sync::Arc::get_mut(&mut state.application)
            .expect("test application has one owner")
            // An explicit (empty) game list keeps discovery off the host's ZFS.
            .storage = std::sync::Arc::new(
            StorageService::new(image.clone(), iscsi.clone()).with_test_game_masters(Vec::new()),
        );
        {
            let mut settings = state.settings.write().await;
            settings.dhcp.enabled = false;
            settings.http.root_dir = root.display().to_string();
            settings.enrollment.open_until = Some(chrono::Utc::now().timestamp() + 600);
        }
        (state, image, iscsi)
    }

    /// Publish `pool/master@ready` as the default image.
    async fn seed_default_image(state: &AppState, image: &FakeImage, os_type: &str) {
        for (id, name, kind, parent) in [
            ("master", "pool/master", "master", None),
            ("snap", "ready", "snapshot", Some("master")),
        ] {
            sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, parent_id, is_default, created_at, updated_at) VALUES (?, ?, ?, ?, 50, '/dev/zvol/pool/master', 'raw', 'ready', ?, ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
                .bind(id)
                .bind(name)
                .bind(kind)
                .bind(os_type)
                .bind(parent)
                .bind(parent.is_none())
                .execute(&state.db_pool)
                .await
                .unwrap();
        }
        image.0.lock().unwrap().extend([
            ("pool/master".to_owned(), String::new()),
            ("pool/master@ready".to_owned(), String::new()),
        ]);
    }

    async fn enrolled(state: &AppState, mac: &str) -> crate::domain::Client {
        ClientRepository::new(state.db_pool.clone())
            .find_by_mac(&MacAddress::parse(mac).unwrap())
            .await
            .unwrap()
            .expect("client registered")
    }

    #[tokio::test]
    async fn enrollment_provisions_a_linux_default_image_and_continues_to_boot() {
        let root = tempfile::tempdir().unwrap();
        let (state, image, iscsi) = enrollment_state(root.path()).await;
        seed_default_image(&state, &image, "linux").await;

        let (status, first) = get_enroll(&state, "02:00:00:00:00:21").await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            first.contains("chain http://${next-server}:4237/enroll/${client-mac}"),
            "{first}"
        );
        assert!(!first.contains("boot-inventory.wim"));
        let client = enrolled(&state, "02:00:00:00:00:21").await;
        assert!(client.enabled);
        let group: Option<String> = sqlx::query_scalar(
            "SELECT g.name FROM clients c JOIN client_groups g ON g.id = c.group_id WHERE c.id = ?",
        )
        .bind(client.id.as_str())
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert_eq!(group.as_deref(), Some("Default"));
        assert_eq!(client.snapshot.as_deref(), Some("pool/master@ready"));
        assert!(client.target_iqn.is_some_and(|iqn| !iqn.is_empty()));
        assert_eq!(*iscsi.creates.lock().unwrap(), 1);

        // The chained request boots the provisioned disk without a reboot.
        let (_, chained) = get_enroll(&state, "02:00:00:00:00:21").await;
        assert!(chained.contains("sanboot"), "{chained}");
    }

    #[tokio::test]
    async fn enrollment_provisions_a_windows_default_image_then_takes_inventory() {
        let root = tempfile::tempdir().unwrap();
        let (state, image, iscsi) = enrollment_state(root.path()).await;
        seed_default_image(&state, &image, "windows").await;

        let (_, first) = get_enroll(&state, "02:00:00:00:00:23").await;

        assert!(first.contains("boot-inventory.wim"), "{first}");
        let client = enrolled(&state, "02:00:00:00:00:23").await;
        assert!(client.enabled);
        assert_eq!(client.snapshot.as_deref(), Some("pool/master@ready"));
        assert!(client.target_iqn.is_some_and(|iqn| !iqn.is_empty()));
        assert_eq!(*iscsi.creates.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn the_default_groups_own_image_decides_the_enrollment_boot() {
        let root = tempfile::tempdir().unwrap();
        let (state, image, iscsi) = enrollment_state(root.path()).await;
        seed_default_image(&state, &image, "linux").await;
        sqlx::raw_sql(
            "INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, created_at, updated_at)
             VALUES ('win', 'pool/win', 'master', 'windows', 50, '/dev/zvol/pool/win', 'raw', 'ready', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
             INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, parent_id, created_at, updated_at)
             VALUES ('win-v1', 'v1', 'snapshot', 'windows', 50, '/dev/zvol/pool/win', 'raw', 'ready', 'win', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
             UPDATE client_groups SET master = 'pool/win', snapshot = 'pool/win@v1' WHERE is_default = 1;",
        )
        .execute(&state.db_pool)
        .await
        .unwrap();
        image.0.lock().unwrap().extend([
            ("pool/win".to_owned(), String::new()),
            ("pool/win@v1".to_owned(), String::new()),
        ]);

        let (_, first) = get_enroll(&state, "02:00:00:00:00:24").await;

        assert!(first.contains("boot-inventory.wim"), "{first}");
        let client = enrolled(&state, "02:00:00:00:00:24").await;
        assert!(client.enabled);
        assert_eq!(client.snapshot.as_deref(), Some("pool/win@v1"));
        assert_eq!(*iscsi.creates.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn enrollment_without_a_default_image_waits_for_an_administrator() {
        let root = tempfile::tempdir().unwrap();
        let (state, _image, iscsi) = enrollment_state(root.path()).await;

        let (_, first) = get_enroll(&state, "02:00:00:00:00:22").await;

        assert!(first.contains("boot-inventory.wim"), "{first}");
        let client = enrolled(&state, "02:00:00:00:00:22").await;
        assert!(!client.enabled);
        assert_eq!(client.master, "pending");
        assert_eq!(*iscsi.creates.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn enroll_directs_flagged_client_to_inventory_then_pending() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('c2', 'client-c2', '02:00:00:00:00:0c', '192.0.2.12', 'pending', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let (_, plain) = get_enroll(&state, "02:00:00:00:00:0c").await;
        assert!(plain.contains("No master image has been assigned yet"));
        sqlx::query("UPDATE clients SET inventory_boot_requested = 1 WHERE id = 'c2'")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let (_, script) = get_enroll(&state, "02:00:00:00:00:0c").await;
        assert!(script.contains("boot-inventory.wim"));
        assert!(!script.contains("clients/${client-mac}.ipxe"));
        let (_, next_boot) = get_enroll(&state, "02:00:00:00:00:0c").await;
        assert!(next_boot.contains("No master image has been assigned yet"));
        let inventory_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM windows_nic_inventory")
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(inventory_count, 0);
    }

    #[tokio::test]
    async fn boot_failure_diagnostics_preserve_client_assignments_and_credentials() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, snapshot, writeback, block_device, block_store, target_iqn, keep_writeback, use_game_disk, chap_enabled, chap_user, chap_secret, created_at, updated_at) VALUES ('ready', 'client-ready', '02:00:00:00:00:0d', '192.0.2.13', 'pool/master', 'pool/master@ready', 'pool/clients/ready', '/dev/zvol/pool/clients/ready', 'block_ready', 'iqn.test:ready', 1, 1, 1, 'synthetic-user', 'synthetic-password', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();

        crate::application::client_boot::record_boot_failure(
            &state,
            "ready",
            "synthetic target failure",
        )
        .await
        .unwrap();
        crate::application::client_boot::record_boot_failure(
            &state,
            "ready",
            "synthetic target failure",
        )
        .await
        .unwrap();

        let diagnostic: (i64, String) = sqlx::query_as(
            "SELECT failures, last_error FROM client_boot_failures WHERE client_id = 'ready'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        let assignment: (String, String, String, String, String) = sqlx::query_as(
            "SELECT snapshot, writeback, block_device, target_iqn, chap_secret FROM clients WHERE id = 'ready'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert_eq!(diagnostic.0, 2);
        assert_eq!(diagnostic.1, "synthetic target failure");
        let reset_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM client_offline_resets WHERE client_id = 'ready'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert_eq!(reset_rows, 0);
        assert_eq!(
            assignment,
            (
                "pool/master@ready".into(),
                "pool/clients/ready".into(),
                "/dev/zvol/pool/clients/ready".into(),
                "iqn.test:ready".into(),
                "synthetic-password".into(),
            )
        );
    }

    #[tokio::test]
    async fn assigned_client_with_unrecoverable_pending_work_gets_retry_not_redirect() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, snapshot, writeback, block_device, block_store, target_iqn, created_at, updated_at) VALUES ('retry', 'client-retry', '02:00:00:00:00:0e', '192.0.2.14', 'pool/master', 'pool/master@ready', 'pool/clients/retry', '/dev/zvol/pool/clients/retry', 'block_retry', 'iqn.test:retry', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO client_offline_resets(client_id, fingerprint, operation) VALUES ('retry', 'old', '{}')")
            .execute(&state.db_pool)
            .await
            .unwrap();

        let (_, script) = get_enroll(&state, "02:00:00:00:00:0e").await;

        assert!(script.contains("storage is not ready yet"));
        assert!(script.contains("sleep 10"));
        assert!(!script.contains("clients/${client-mac}.ipxe"));
        let error: String = sqlx::query_scalar(
            "SELECT last_error FROM client_boot_failures WHERE client_id = 'retry'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert!(error.contains("missing field"));
    }

    #[tokio::test]
    async fn disabled_and_unknown_clients_do_not_start_storage_readiness() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('disabled', 'client-disabled', '02:00:00:00:00:0f', '192.0.2.15', 'pool/master', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();

        let (_, disabled) = get_enroll(&state, "02:00:00:00:00:0f").await;
        let (_, unknown) = get_enroll(&state, "02:00:00:00:00:10").await;

        assert!(disabled.contains("client disabled"));
        assert!(unknown.contains("enrollment closed"));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM client_offline_resets")
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn unregistered_client_gets_the_live_boot_menu_when_enabled() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('disabled', 'client-disabled', '02:00:00:00:00:0f', '192.0.2.15', 'pool/master', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        {
            let mut settings = state.settings.write().await;
            settings.live_boot.enabled = true;
            settings.live_boot.entries = vec![crate::core::config::LiveBootEntry {
                label: "Ubuntu Live".into(),
                kernel: "http://mirror/ubuntu/vmlinuz".into(),
                initrd: "http://mirror/ubuntu/initrd.img".into(),
                cmdline: "ip=dhcp".into(),
                ..Default::default()
            }];
        }

        let (_, unknown) = get_enroll(&state, "02:00:00:00:00:10").await;
        let (_, disabled) = get_enroll(&state, "02:00:00:00:00:0f").await;

        assert!(unknown.contains("menu Diskless Manager - Live Boot"));
        assert!(unknown.contains("kernel http://mirror/ubuntu/vmlinuz"));
        assert!(!unknown.contains("enrollment closed"));
        // A disabled record is a quarantine, not an unregistered machine.
        assert!(disabled.contains("client disabled"));
    }

    #[tokio::test]
    async fn boot_readiness_rejects_shared_target_but_allows_shared_master_volume() {
        let state = test_state().await;
        for (index, (id, target, backstore, snapshot, writeback, device)) in [
            (
                "a",
                "iqn.test:shared",
                "block_shared",
                Some("pool/master@ready"),
                Some("pool/clients/a"),
                "/dev/zvol/pool/clients/a",
            ),
            (
                "b",
                "iqn.test:shared",
                "block_other",
                Some("pool/other@ready"),
                Some("pool/clients/b"),
                "/dev/zvol/pool/clients/b",
            ),
            (
                "master-a",
                "iqn.test:master-a",
                "block_master_a",
                None,
                None,
                "/dev/zvol/pool/shared",
            ),
            (
                "master-b",
                "iqn.test:master-b",
                "block_master_b",
                None,
                None,
                "/dev/zvol/pool/shared",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query("INSERT INTO clients (id, name, mac, ip, master, snapshot, writeback, block_device, block_store, target_iqn, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
                .bind(id)
                .bind(format!("client-{id}"))
                .bind(format!("02:00:00:00:00:{:02x}", index + 20))
                .bind(format!("192.0.2.{}", index + 20))
                .bind(if snapshot.is_some() { "pool/master" } else { "pool/shared" })
                .bind(snapshot)
                .bind(writeback)
                .bind(device)
                .bind(backstore)
                .bind(target)
                .execute(&state.db_pool)
                .await
                .unwrap();
        }
        let clients = ClientRepository::new(state.db_pool.clone());
        let a = clients
            .find_by_id(&crate::domain::ClientId::from_string("a").unwrap())
            .await
            .unwrap()
            .unwrap();
        let master_a = clients
            .find_by_id(&crate::domain::ClientId::from_string("master-a").unwrap())
            .await
            .unwrap()
            .unwrap();

        let shared_target =
            crate::application::client_lifecycle::validate_boot_storage_owner(&state, &a).await;
        assert!(shared_target.is_err());
        crate::application::client_lifecycle::validate_boot_storage_owner(&state, &master_a)
            .await
            .expect("clients may share a configured master volume");
    }

    #[tokio::test]
    async fn cancelled_enrollment_waiter_does_not_release_worker_mutation_lock() {
        let lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let (done, finished) = tokio::sync::oneshot::channel();
        let worker_started = started.clone();
        let worker_release = release.clone();
        let waiter = spawn_locked(lock.clone(), None, async move {
            worker_started.notify_one();
            worker_release.notified().await;
            let _ = done.send(());
        });
        started.notified().await;
        drop(waiter);
        assert!(lock.try_lock().is_err());

        release.notify_one();
        finished.await.unwrap();
        tokio::task::yield_now().await;
        assert!(lock.try_lock().is_ok());
    }

    #[test]
    fn winpe_payload_paths_match_the_build_instructions() {
        let startnet =
            include_str!("../../../tools/windows-servicer/client-report/winpe-startnet.cmd");
        let build = include_str!("../../../tools/windows-servicer/client-report/BUILD-WINPE.md");

        assert!(startnet.contains(
            r#""%SYSTEMROOT%\System32\diskless-windows-servicer.exe" winpe-inventory "%SYSTEMROOT%\System32\diskless-server.txt""#
        ));
        assert_eq!(startnet.lines().last(), Some("wpeutil reboot"));
        assert!(!startnet.to_ascii_lowercase().contains("powershell"));
        assert!(build.contains(r"Windows\System32\diskless-server.txt"));
        assert!(build.contains(r"Windows\System32\startnet.cmd"));
    }

    #[tokio::test]
    async fn inventory_submit_stores_pending_record_by_mac() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('inventory-client', 'inventory-client', '02:00:00:00:00:09', '192.0.2.50', 'pending', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let (status, body) = post_inventory(&state, "02:00:00:00:00:09", inventory_body()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true);
        let row: (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT boot_nic_ids, client_id, boot_nic_instance_id FROM windows_nic_inventory WHERE mac = ?",
        )
        .bind("02:00:00:00:00:09")
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert!(row.0.contains("VEN_8086"));
        assert_eq!(row.1.as_deref(), Some("inventory-client"));
        assert_eq!(
            row.2.as_deref(),
            Some(r"PCI\VEN_8086&DEV_15F3\3&11583659&0&FE")
        );
    }

    #[tokio::test]
    async fn inventory_submit_rejects_unregistered_macs_and_unmatched_peer_addresses() {
        let state = test_state().await;
        let (status, _) = post_inventory(&state, "02:00:00:00:00:09", inventory_body()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, enabled, created_at, updated_at) VALUES ('inventory-client', 'inventory-client', '02:00:00:00:00:09', '192.0.2.50', 'pending', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        let (status, _) =
            post_inventory_from(&state, "02:00:00:00:00:09", inventory_body(), "192.0.2.51").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM windows_nic_inventory")
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn inventory_submit_rejects_invalid_mac_and_ids() {
        let state = test_state().await;
        let (status, _) = post_inventory(&state, "not-a-mac", inventory_body()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = post_inventory(
            &state,
            "02:00:00:00:00:0a",
            serde_json::json!({"boot_nic_ids": [], "secondary_ids": []}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM windows_nic_inventory")
            .fetch_one(&state.db_pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn inventory_boot_request_is_consumed_before_upload() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, created_at, updated_at) VALUES ('c1', 'client-c1', '02:00:00:00:00:0b', '192.0.2.50', 'pending', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE clients SET inventory_boot_requested = 1 WHERE id = 'c1'")
            .execute(&state.db_pool)
            .await
            .unwrap();
        assert!(
            consume_inventory_boot_request(
                &state,
                &MacAddress::parse("02:00:00:00:00:0b").unwrap()
            )
            .await
        );
        let (status, _) = post_inventory(&state, "02:00:00:00:00:0b", inventory_body()).await;
        assert_eq!(status, StatusCode::OK);
        let flag: i64 =
            sqlx::query_scalar("SELECT inventory_boot_requested FROM clients WHERE id = 'c1'")
                .fetch_one(&state.db_pool)
                .await
                .unwrap();
        assert_eq!(flag, 0);
        let client_id: Option<String> = sqlx::query_scalar(
            "SELECT client_id FROM windows_nic_inventory WHERE mac = '02:00:00:00:00:0b'",
        )
        .fetch_one(&state.db_pool)
        .await
        .unwrap();
        assert_eq!(client_id.as_deref(), Some("c1"));
    }

    #[tokio::test]
    async fn old_inventory_upload_does_not_clear_a_rearmed_boot_request() {
        let state = test_state().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, created_at, updated_at) VALUES ('c1', 'client-c1', '02:00:00:00:00:0b', '192.0.2.50', 'pending', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
            .execute(&state.db_pool)
            .await
            .unwrap();
        sqlx::query("UPDATE clients SET inventory_boot_requested = 1 WHERE id = 'c1'")
            .execute(&state.db_pool)
            .await
            .unwrap();
        assert!(
            consume_inventory_boot_request(
                &state,
                &MacAddress::parse("02:00:00:00:00:0b").unwrap()
            )
            .await
        );
        sqlx::query("UPDATE clients SET inventory_boot_requested = 1 WHERE id = 'c1'")
            .execute(&state.db_pool)
            .await
            .unwrap();

        let (status, _) = post_inventory(&state, "02:00:00:00:00:0b", inventory_body()).await;

        assert_eq!(status, StatusCode::OK);
        let flag: i64 =
            sqlx::query_scalar("SELECT inventory_boot_requested FROM clients WHERE id = 'c1'")
                .fetch_one(&state.db_pool)
                .await
                .unwrap();
        assert_eq!(flag, 1);
    }

    #[test]
    fn enroll_address_defaults_to_the_dedicated_listener() {
        assert_eq!(
            enroll_address(None).expect("default address should be valid"),
            "0.0.0.0:4237".parse().unwrap()
        );
    }

    #[test]
    fn enroll_address_accepts_an_explicit_bind_address() {
        assert_eq!(
            enroll_address(Some("0.0.0.0:4321")).expect("configured address should be valid"),
            "0.0.0.0:4321".parse().unwrap()
        );
    }

    #[test]
    fn enroll_address_rejects_invalid_configuration() {
        let error = enroll_address(Some("not-an-address")).expect_err("invalid address must fail");
        assert!(error.to_string().contains("not-an-address"));
    }

    #[test]
    fn client_url_follows_the_enrollment_listener() {
        for (configured, server_ip, expected) in [
            (None, "192.0.2.1", "http://192.0.2.1:4237"),
            (Some("0.0.0.0:4321"), "192.0.2.1", "http://192.0.2.1:4321"),
            (Some("192.0.2.7:4321"), "192.0.2.1", "http://192.0.2.7:4321"),
            (
                Some("[::]:4321"),
                "2001:db8::1",
                "http://[2001:db8::1]:4321",
            ),
        ] {
            assert_eq!(client_url(configured, server_ip).unwrap(), expected);
        }
        for (configured, server_ip) in [
            (None, ""),
            (None, "127.0.0.1"),
            (None, "0.0.0.0"),
            (Some("127.0.0.1:4237"), "192.0.2.1"),
            (Some("nonsense"), "192.0.2.1"),
        ] {
            assert!(client_url(configured, server_ip).is_err(), "{configured:?}");
        }
    }

    #[test]
    fn auto_names_are_derived_from_the_mac_address() {
        let mac = MacAddress::parse("AA:BB:CC:DD:EE:FF").expect("MAC should parse");
        assert_eq!(client_name_from_mac(&mac), "client-aabbccddeeff");
    }

    #[test]
    fn enrollment_window_is_closed_without_a_deadline() {
        assert!(!enrollment_window_open(None, 1_700_000_000));
    }

    #[test]
    fn enrollment_window_is_open_before_the_deadline() {
        assert!(enrollment_window_open(Some(1_700_000_600), 1_700_000_000));
    }

    #[test]
    fn enrollment_window_expires_at_the_deadline() {
        assert!(!enrollment_window_open(Some(1_700_000_600), 1_700_000_600));
        assert!(!enrollment_window_open(Some(1_700_000_600), 1_700_000_601));
    }
}
