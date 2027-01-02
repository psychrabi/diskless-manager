use crate::persistence::repositories::{client::count_clients, image::count_available_images};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Mutex, OnceLock};

use crate::api::error::{api_error, internal_status, ApiResult};
use crate::state::AppState;

/// Snapshot of cumulative ARC counters used to derive per-interval hit rates.
struct ArcCounterSample {
    hits: u64,
    misses: u64,
    demand_data_hits: u64,
    demand_data_misses: u64,
}

static LAST_ARC_SAMPLE: OnceLock<Mutex<Option<ArcCounterSample>>> = OnceLock::new();

pub async fn get_system_info(
    State(_state): State<AppState>,
) -> Result<Json<crate::commands::system::SystemInfo>, StatusCode> {
    // Call the existing Tauri command function directly - it doesn't need state
    crate::commands::system::get_system_info()
        .await
        .map(Json)
        .map_err(internal_status("Failed to read system information"))
}

pub async fn get_server_status(
    State(state): State<AppState>,
) -> Result<Json<crate::commands::system::ServerStatus>, StatusCode> {
    let settings = state.settings.read().await.clone();
    let mut active_settings = settings;
    active_settings.iscsi.backend = state.application.iscsi_backend;
    let service_manager =
        crate::services::ServiceManager::new(active_settings, state.db_pool.clone());
    let service_names = ["dhcp", "tftp", "iscsi", "nfs", "samba", "http"];
    let mut services_running = 0;
    for name in service_names {
        if service_manager
            .status(name)
            .await
            .is_ok_and(|status| status.running)
        {
            services_running += 1;
        }
    }

    let clients_count = count_clients(&state.db_pool)
        .await
        .map_err(internal_status("Failed to count clients"))?;

    let images_count = count_available_images(&state.db_pool)
        .await
        .map_err(internal_status("Failed to count images"))?;

    let status = crate::commands::system::ServerStatus {
        initialized: true,
        iscsi_backend: state.application.iscsi_backend,
        services_running,
        services_total: service_names.len() as u32,
        clients_count: clients_count as u32,
        images_count: images_count as u32,
    };

    Ok(Json(status))
}

pub async fn initialize_server(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let settings = state.settings.read().await.clone();
    for directory in [
        std::path::Path::new(&settings.tftp.root_dir),
        std::path::Path::new(&settings.iscsi.targets_dir),
        std::path::Path::new(&settings.nfs.exports_dir),
        std::path::Path::new(&settings.samba.share_path),
        std::path::Path::new(&settings.storage.images_dir),
        std::path::Path::new(&settings.storage.snapshots_dir),
    ] {
        tokio::fs::create_dir_all(directory)
            .await
            .map_err(|error| {
                tracing::error!(%error, "Failed to initialize server directory");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
    }

    Ok(Json(
        serde_json::json!({ "message": "Server initialized successfully" }),
    ))
}

pub async fn check_dependencies(
) -> Result<Json<Vec<crate::commands::system::DependencyStatus>>, StatusCode> {
    crate::commands::system::check_dependencies()
        .await
        .map(Json)
        .map_err(internal_status("Failed to check dependencies"))
}

pub async fn clear_cache() -> Result<Json<serde_json::Value>, StatusCode> {
    use std::process::Stdio;
    use tokio::{io::AsyncWriteExt, process::Command};

    let sync = Command::new("sync")
        .status()
        .await
        .map_err(internal_status("Failed to run sync"))?;
    if !sync.success() {
        return Err(internal_status("sync failed before dropping caches")(sync));
    }

    let mut child = Command::new("sudo")
        .args(["-n", "tee", "/proc/sys/vm/drop_caches"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(internal_status("Failed to start cache drop"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    stdin
        .write_all(b"3\n")
        .await
        .map_err(internal_status("Failed to request cache drop"))?;
    drop(stdin);
    let status = child
        .wait()
        .await
        .map_err(internal_status("Failed to wait for cache drop"))?;

    if status.success() {
        Ok(Json(
            serde_json::json!({ "message": "Cache cleared successfully" }),
        ))
    } else {
        Err(internal_status("Cache drop failed")(status))
    }
}

pub async fn get_network_interfaces() -> Result<Json<Vec<String>>, StatusCode> {
    crate::commands::system::get_network_interfaces()
        .await
        .map(Json)
        .map_err(internal_status("Failed to list network interfaces"))
}

pub async fn get_interface_ip(
    Path(name): Path<String>,
) -> Result<Json<Option<String>>, StatusCode> {
    crate::commands::system::get_interface_ip(name)
        .await
        .map(Json)
        .map_err(internal_status("Failed to read interface address"))
}

pub async fn detect_server_network(
) -> Result<Json<crate::commands::system::NetworkDetection>, StatusCode> {
    crate::commands::system::detect_server_network()
        .await
        .map(Json)
        .map_err(internal_status("Failed to detect server network"))
}

pub async fn apply_network_settings(
    State(state): State<AppState>,
) -> ApiResult<Json<serde_json::Value>> {
    let _client_guard = state.client_mutations.lock().await;
    let mut settings = state.settings.read().await.clone();
    let server = &settings.server;
    let invalid = |message| api_error(StatusCode::BAD_REQUEST, message, serde_json::Value::Null);
    let interface = server
        .interface
        .first()
        .ok_or_else(|| invalid("Select a server interface"))?;
    let ip = &server.ip_address;
    let mask = &server.netmask;
    let gateway = &server.gateway;
    let dns = &server.dns;
    let prefix = validate_static_network(interface, ip, mask, gateway, dns).map_err(invalid)?;
    let device = std::path::Path::new("/sys/class/net").join(interface);
    if !tokio::fs::try_exists(&device)
        .await
        .map_err(network_apply_error)?
    {
        return Err(invalid("The selected network interface does not exist"));
    }
    match tokio::fs::symlink_metadata(device.join("master")).await {
        Ok(_) => {
            return Err(invalid(
                "Set the address on the bridge or bond instead of its member interface",
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(network_apply_error(error)),
    }

    let duplicate_check_unavailable = match crate::utils::network::duplicate_ipv4(interface, ip)
        .await
    {
        Ok(false) => false,
        Ok(true) => {
            return Err(api_error(
                StatusCode::CONFLICT,
                format!("{ip} is already in use on {interface}"),
                serde_json::json!({ "interface": interface, "ip_address": ip }),
            ))
        }
        Err(error) => {
            tracing::warn!(%interface, %ip, %error, "Could not check for a duplicate IPv4 address");
            true
        }
    };

    crate::platform::apply_static_network_config(interface, ip, prefix, gateway, dns)
        .await
        .map_err(network_apply_error)?;

    // Update related service configurations with the new static IP
    settings.tftp.server_ip = ip.clone();
    settings.http.server_ip = ip.clone();

    // Update DHCP settings
    settings.dhcp.next_server_ip = ip.clone();
    settings.dhcp.boot_server_ip = ip.clone();
    settings.dhcp.subnet_mask = mask.clone();
    settings.dhcp.gateway_ip = gateway.clone();

    // Calculate subnet and broadcast based on IP and Mask
    if let Ok(subnet) = crate::utils::network::calculate_network(ip, mask) {
        settings.dhcp.subnet_ip = subnet;
    }
    if let Ok(broadcast) = crate::utils::network::calculate_broadcast(ip, mask) {
        settings.dhcp.broadcast_ip = broadcast;
    }

    commit_settings(&state, settings.clone())
        .await
        .map_err(network_apply_error)?;

    // Regenerate and reload all services with the backend active at startup.
    let mut active_settings = settings;
    active_settings.iscsi.backend = state.application.iscsi_backend;
    let service_manager =
        crate::services::ServiceManager::new(active_settings, state.db_pool.clone());
    service_manager
        .generate_all_configs()
        .await
        .map_err(network_apply_error)?;
    service_manager
        .restart_all()
        .await
        .map_err(network_apply_error)?;

    let message = if duplicate_check_unavailable {
        "Network settings applied and services updated. The duplicate IPv4 check was unavailable."
    } else {
        "Network settings applied and services updated successfully"
    };
    Ok(Json(serde_json::json!({ "message": message })))
}

pub async fn get_settings(
    State(state): State<AppState>,
) -> Result<Json<crate::core::config::Settings>, StatusCode> {
    let settings = state.settings.read().await;
    Ok(Json(settings.clone()))
}

pub async fn save_settings(
    State(state): State<AppState>,
    Json(mut settings): Json<crate::core::config::Settings>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let _client_guard = state.client_mutations.lock().await;
    {
        let current = state.settings.read().await;
        settings.enrollment.open_until = current.enrollment.open_until;
        settings.follow_server_address(&current.server.ip_address);
    }
    settings.validate().map_err(|error| {
        tracing::warn!(error = %error, "rejected unsafe settings");
        StatusCode::BAD_REQUEST
    })?;

    commit_settings(&state, settings).await?;

    Ok(Json(
        serde_json::json!({ "message": "Settings saved successfully" }),
    ))
}

/// Persist `settings` and publish them to the running server.
///
/// Every settings handler in this module writes through here. The serialized
/// settings are merged into the stored configuration so keys kept only there,
/// such as `zpool_name`, survive. The database is written first; the runtime
/// snapshot and in-memory settings change only after it succeeds.
async fn commit_settings(
    state: &AppState,
    settings: crate::core::config::Settings,
) -> Result<(), StatusCode> {
    let mut config = crate::config::get_config(&state.config);
    let updated =
        serde_json::to_value(&settings).map_err(internal_status("Failed to serialize settings"))?;
    match (config.settings.as_object_mut(), updated.as_object()) {
        (Some(stored), Some(updated)) => {
            for (key, value) in updated {
                stored.insert(key.clone(), value.clone());
            }
        }
        _ => config.settings = updated,
    }
    crate::config::write_config(&state.db_pool, &config)
        .await
        .map_err(internal_status("Failed to persist settings"))?;
    crate::config::set_config(&state.config, &config);

    *state.settings.write().await = settings;
    Ok(())
}

/// Request body for opening the enrollment window.
#[derive(Debug, serde::Deserialize)]
pub struct OpenEnrollmentRequest {
    /// Window length in minutes. Defaults to the configured
    /// `enrollment.window_minutes`. Clamped to 1..=60.
    pub minutes: Option<u32>,
}

/// Open the PXE enrollment window for self-registering unknown machines.
///
/// Admitted machines land disabled (pool) until enabled and provisioned.
/// There is no permanent auto-register: the window always expires.
pub async fn open_enrollment(
    State(state): State<AppState>,
    Json(request): Json<OpenEnrollmentRequest>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let _client_guard = state.client_mutations.lock().await;

    let default_minutes = state.settings.read().await.enrollment.window_minutes;
    let minutes = request.minutes.unwrap_or(default_minutes).clamp(1, 60);
    let open_until = chrono::Utc::now().timestamp() + i64::from(minutes) * 60;

    let mut settings = state.settings.read().await.clone();
    settings.enrollment.open_until = Some(open_until);
    commit_settings(&state, settings).await?;

    tracing::info!(
        open_until = open_until,
        minutes = minutes,
        "enrollment window opened"
    );
    Ok(Json(serde_json::json!({
        "message": format!("Enrollment opened for {} minutes", minutes),
        "open_until": open_until,
        "window_minutes": minutes,
    })))
}

/// Close the PXE enrollment window immediately.
///
/// Unknown machines are denied from this point on; already-registered
/// (even pending) records are unaffected.
pub async fn close_enrollment(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let _client_guard = state.client_mutations.lock().await;

    let mut settings = state.settings.read().await.clone();
    settings.enrollment.open_until = None;
    commit_settings(&state, settings).await?;

    tracing::info!("enrollment window closed");
    Ok(Json(serde_json::json!({
        "message": "Enrollment closed",
        "open_until": serde_json::Value::Null,
    })))
}

/// Firewall status for boot-required traffic.
///
/// Read-only: changing firewall rules needs privileges the app is not
/// granted, so missing entries are reported with the exact commands for
/// the administrator instead of being applied.
pub async fn get_firewall_status(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let nfs_managed = state.settings.read().await.nfs.enabled;
    // firewalld service names covering the boot and data planes.
    let mut required = vec!["dhcp", "tftp", "http", "samba", "iscsi-target"];
    if nfs_managed {
        required.push("nfs");
    }

    let running_output = tokio::process::Command::new("firewall-cmd")
        .arg("--state")
        .output()
        .await;
    let running = running_output
        .map(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "running"
        })
        .unwrap_or(false);

    let mut active: Vec<String> = Vec::new();
    if running {
        if let Ok(output) = tokio::process::Command::new("firewall-cmd")
            .args(["--list-services"])
            .output()
            .await
        {
            if output.status.success() {
                active = String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .map(str::to_string)
                    .collect();
            }
        }
    }

    let missing: Vec<String> = required
        .iter()
        .filter(|service| !active.iter().any(|entry| entry == *service))
        .map(|service| service.to_string())
        .collect();
    let fix_commands: Vec<String> = missing
        .iter()
        .map(|service| {
            format!(
                "sudo firewall-cmd --permanent --add-service={} && sudo firewall-cmd --reload",
                service
            )
        })
        .collect();

    Ok(Json(serde_json::json!({
        "firewall_running": running,
        "required_services": required,
        "active_services": active,
        "missing_services": missing,
        "fix_commands": fix_commands,
    })))
}

pub async fn setup_privileged_access(
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match crate::commands::system::setup_privileged_access().await {
        Ok(msg) => Ok(Json(serde_json::json!({ "message": msg }))),
        Err(message) => {
            log::warn!("{message}");
            Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "message": message })),
            ))
        }
    }
}

pub async fn check_privileged_access() -> Result<Json<serde_json::Value>, StatusCode> {
    let authorized = crate::commands::system::is_privileged_access_configured();
    let message = if authorized {
        "Privileged access is already configured"
    } else {
        "Privileged access has not been granted yet"
    };
    Ok(Json(
        serde_json::json!({ "authorized": authorized, "message": message }),
    ))
}

fn network_apply_error(error: impl std::fmt::Display) -> (StatusCode, Json<serde_json::Value>) {
    tracing::error!(%error, "Failed to apply server network settings");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to apply server network settings",
        serde_json::Value::Null,
    )
}

fn validate_static_network(
    interface: &str,
    ip: &str,
    mask: &str,
    gateway: &str,
    dns: &[String],
) -> Result<u32, &'static str> {
    if interface.is_empty()
        || interface.len() > 15
        || matches!(interface, "." | "..")
        || !interface
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err("Invalid server network interface name");
    }
    let mask = u32::from(
        mask.parse::<Ipv4Addr>()
            .map_err(|_| "Invalid IPv4 subnet mask")?,
    );
    let prefix = mask.leading_ones();
    if prefix == 0 || mask != u32::MAX << (32 - prefix) {
        return Err("The IPv4 subnet mask must be contiguous with a nonzero prefix");
    }
    for address in [ip, gateway] {
        let address = address
            .parse::<Ipv4Addr>()
            .map_err(|_| "Server address and gateway must be IPv4 addresses")?;
        let first = address.octets()[0];
        if first == 0 || first >= 224 || address.is_loopback() || address.is_link_local() {
            return Err("Server address and gateway must be usable LAN addresses");
        }
        let host = u32::from(address) & !mask;
        if prefix <= 30 && (host == 0 || host == !mask) {
            return Err("Server address and gateway must be host addresses");
        }
    }
    if dns.iter().any(|address| address.parse::<IpAddr>().is_err()) {
        return Err("DNS servers must be IP addresses");
    }
    Ok(prefix)
}

#[cfg(test)]
#[test]
fn rejects_unusable_static_network_settings() {
    let validate =
        |interface, ip, mask, gateway| validate_static_network(interface, ip, mask, gateway, &[]);
    assert_eq!(
        validate("br0", "192.0.2.5", "255.255.255.0", "192.0.2.1"),
        Ok(24)
    );
    for ip in [
        "127.0.0.1",
        "169.254.1.1",
        "224.0.0.1",
        "0.1.2.3",
        "240.1.2.3",
        "192.0.2.255",
        "192.0.2.0",
    ] {
        assert!(validate("br0", ip, "255.255.255.0", "192.0.2.1").is_err());
    }
    assert!(validate("../eth0", "192.0.2.5", "255.255.255.0", "192.0.2.1").is_err());
    assert!(validate("br0", "192.0.2.5", "255.0.255.0", "192.0.2.1").is_err());
    assert!(validate("br0", "192.0.2.5", "255.255.255.0", "255.255.255.255").is_err());
}

// ============================================================================
// Additional System Handlers
// ============================================================================

#[derive(Debug, Serialize, Deserialize)]
pub struct RamUsageResponse {
    pub total: u64,
    pub available: u64,
    pub used: u64,
    pub percent: f64,
}

pub async fn get_ram_usage(
    State(_state): State<AppState>,
) -> Result<Json<RamUsageResponse>, StatusCode> {
    let meminfo = tokio::fs::read_to_string("/proc/meminfo")
        .await
        .map_err(|error| {
            tracing::error!(%error, "Failed to read /proc/meminfo");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(Json(parse_meminfo(&meminfo)))
}

pub(super) fn meminfo_kib(meminfo: &str, name: &str) -> Option<u64> {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
        .and_then(|value| value.split_whitespace().next()?.parse().ok())
}

/// Build RAM usage from `/proc/meminfo`, whose values are in KiB.
fn parse_meminfo(meminfo: &str) -> RamUsageResponse {
    let field = |name| meminfo_kib(meminfo, name).unwrap_or(0).saturating_mul(1024);
    let total = field("MemTotal");
    let available = field("MemAvailable");
    let used = total.saturating_sub(available);
    let percent = if total > 0 {
        (used as f64 / total as f64) * 100.0
    } else {
        0.0
    };
    RamUsageResponse {
        total,
        available,
        used,
        percent,
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ArcStatResponse {
    pub size: u64,
    pub max_size: u64,
    pub used_percent: f64,
    pub hits: u64,
    pub misses: u64,
    pub hit_ratio: f64,
    pub demand_data_hit_ratio: f64,
    pub l2_size: u64,
    pub l2_hits: u64,
    pub l2_misses: u64,
    pub l2_hit_ratio: f64,
    pub interval_hit_ratio: f64,
    pub interval_demand_hit_ratio: f64,
    pub interval_warming_up: bool,
}

pub async fn get_zfs_arcstat(
    State(_state): State<AppState>,
) -> Result<Json<ArcStatResponse>, StatusCode> {
    use std::fs;

    let empty = || ArcStatResponse {
        size: 0,
        max_size: 0,
        used_percent: 0.0,
        hits: 0,
        misses: 0,
        hit_ratio: 0.0,
        demand_data_hit_ratio: 0.0,
        l2_size: 0,
        l2_hits: 0,
        l2_misses: 0,
        l2_hit_ratio: 0.0,
        interval_hit_ratio: 0.0,
        interval_demand_hit_ratio: 0.0,
        interval_warming_up: true,
    };

    // Try to get ARC stats from /proc/spl/kstat/zfs/arcstats
    match fs::read_to_string("/proc/spl/kstat/zfs/arcstats") {
        Ok(content) => {
            let mut size = 0u64;
            let mut max_size = 0u64;
            let mut hits = 0u64;
            let mut misses = 0u64;
            let mut demand_data_hits = 0u64;
            let mut demand_data_misses = 0u64;
            let mut l2_size = 0u64;
            let mut l2_hits = 0u64;
            let mut l2_misses = 0u64;

            for line in content.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 3 {
                    match parts[0] {
                        "size" => size = parts[2].parse().unwrap_or(0),
                        "c_max" => max_size = parts[2].parse().unwrap_or(0),
                        "hits" => hits = parts[2].parse().unwrap_or(0),
                        "misses" => misses = parts[2].parse().unwrap_or(0),
                        "demand_data_hits" => demand_data_hits = parts[2].parse().unwrap_or(0),
                        "demand_data_misses" => demand_data_misses = parts[2].parse().unwrap_or(0),
                        "l2_size" => l2_size = parts[2].parse().unwrap_or(0),
                        "l2_hits" => l2_hits = parts[2].parse().unwrap_or(0),
                        "l2_misses" => l2_misses = parts[2].parse().unwrap_or(0),
                        _ => {}
                    }
                }
            }

            let ratio = |hits: u64, misses: u64| -> f64 {
                if hits + misses > 0 {
                    (hits as f64 / (hits + misses) as f64) * 100.0
                } else {
                    0.0
                }
            };

            let used_percent = if max_size > 0 {
                (size as f64 / max_size as f64) * 100.0
            } else {
                0.0
            };

            let interval = {
                let lock = LAST_ARC_SAMPLE.get_or_init(|| Mutex::new(None));
                let mut sample = lock.lock().unwrap_or_else(|e| e.into_inner());
                let current = ArcCounterSample {
                    hits,
                    misses,
                    demand_data_hits,
                    demand_data_misses,
                };
                let interval = sample.as_ref().map(|prev| {
                    (
                        ratio(
                            hits.saturating_sub(prev.hits),
                            misses.saturating_sub(prev.misses),
                        ),
                        ratio(
                            demand_data_hits.saturating_sub(prev.demand_data_hits),
                            demand_data_misses.saturating_sub(prev.demand_data_misses),
                        ),
                    )
                });
                *sample = Some(current);
                interval
            };
            let (interval_hit_ratio, interval_demand_hit_ratio) = interval.unwrap_or((0.0, 0.0));
            let interval_warming_up = interval.is_none();

            Ok(Json(ArcStatResponse {
                size,
                max_size,
                used_percent,
                hits,
                misses,
                hit_ratio: ratio(hits, misses),
                demand_data_hit_ratio: ratio(demand_data_hits, demand_data_misses),
                l2_size,
                l2_hits,
                l2_misses,
                l2_hit_ratio: ratio(l2_hits, l2_misses),
                interval_hit_ratio,
                interval_demand_hit_ratio,
                interval_warming_up,
            }))
        }
        Err(_) => {
            // Return default values if ARC stats not available
            Ok(Json(empty()))
        }
    }
}

#[cfg(test)]
mod settings_persistence_tests {
    use super::*;

    async fn state_with_pool_named(dir: &std::path::Path, pool_name: &str) -> AppState {
        let pool = crate::test_support::migrated_memory_pool().await;
        let state = AppState {
            data_dir: dir.to_owned(),
            ..AppState::for_tests(pool)
        };
        let config = crate::types::AppConfig {
            settings: serde_json::json!({ "zpool_name": pool_name }),
            ..Default::default()
        };
        crate::config::write_config(&state.db_pool, &config)
            .await
            .unwrap();
        crate::config::set_config(&state.config, &config);
        state
    }

    #[tokio::test]
    async fn enrollment_toggles_keep_the_configured_zfs_pool() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_pool_named(dir.path(), "tank").await;

        let _ = open_enrollment(
            State(state.clone()),
            Json(OpenEnrollmentRequest { minutes: Some(5) }),
        )
        .await
        .unwrap();
        assert_eq!(crate::config::get_zpool_name(&state.config), "tank");

        let _ = close_enrollment(State(state.clone())).await.unwrap();
        assert_eq!(crate::config::get_zpool_name(&state.config), "tank");
        assert!(state.settings.read().await.enrollment.open_until.is_none());
    }

    #[tokio::test]
    async fn saving_stale_settings_does_not_reopen_enrollment() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_pool_named(dir.path(), "tank").await;
        let _ = open_enrollment(
            State(state.clone()),
            Json(OpenEnrollmentRequest { minutes: Some(5) }),
        )
        .await
        .unwrap();
        let mut stale = state.settings.read().await.clone();
        assert!(stale.enrollment.open_until.is_some());
        let _ = close_enrollment(State(state.clone())).await.unwrap();
        stale.enrollment.window_minutes = 15;

        let _ = save_settings(State(state.clone()), Json(stale))
            .await
            .unwrap();

        let live = state.settings.read().await;
        assert_eq!(live.enrollment.window_minutes, 15);
        assert!(live.enrollment.open_until.is_none());
        let stored = crate::config::read_config_db(&state.db_pool).await.unwrap();
        assert!(stored.settings["enrollment"]["open_until"].is_null());
    }

    #[tokio::test]
    async fn committed_settings_are_stored_only_in_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_pool_named(dir.path(), "tank").await;
        let mut settings = state.settings.read().await.clone();
        settings.server.ip_address = "192.0.2.50".into();

        commit_settings(&state, settings).await.unwrap();

        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert_eq!(state.settings.read().await.server.ip_address, "192.0.2.50");
        let stored = crate::config::read_config_db(&state.db_pool).await.unwrap();
        assert_eq!(stored.settings["zpool_name"], "tank");
        assert_eq!(stored.settings["server"]["ip_address"], "192.0.2.50");
    }
}

#[cfg(test)]
mod tests {
    use super::{count_available_images, parse_meminfo};

    #[test]
    fn ram_usage_is_derived_from_meminfo_kib_values() {
        let usage = parse_meminfo(
            "MemTotal:        8000 kB\nMemFree:  100 kB\nMemAvailableX: 1 kB\nMemAvailable:    2000 kB\n",
        );
        assert_eq!(usage.total, 8000 * 1024);
        assert_eq!(usage.available, 2000 * 1024);
        assert_eq!(usage.used, 6000 * 1024);
        assert!((usage.percent - 75.0).abs() < f64::EPSILON);
        assert_eq!(parse_meminfo("").percent, 0.0);
    }

    #[tokio::test]
    async fn dashboard_http_count_matches_public_image_library() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let (state, app, admin, _) = crate::api::security_tests::setup().await;
        let now = chrono::Utc::now().to_rfc3339();
        for (id, kind, status, parent) in [
            ("public-a", "master", "ready", None),
            ("public-b", "master", "ready", None),
            ("draft", "master", "draft", None),
            ("verification", "master", "verifying", None),
            ("servicing", "clone", "ready", Some("public-a")),
            ("failed", "clone", "servicing-failed", Some("public-a")),
            ("snapshot", "snapshot", "ready", Some("public-a")),
        ] {
            sqlx::query("INSERT INTO images (id, name, kind, os_type, size_gb, path, format, status, parent_id, created_at, updated_at) VALUES (?, ?, ?, 'windows', 50, ?, 'raw', ?, ?, ?, ?)")
                .bind(id).bind(format!("tank/image/{id}")).bind(kind)
                .bind(format!("/dev/zvol/tank/image/{id}")).bind(status).bind(parent)
                .bind(&now).bind(&now).execute(&state.db_pool).await.unwrap();
        }
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/system/status")
                    .header("authorization", format!("Bearer {admin}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let status = serde_json::from_slice::<serde_json::Value>(&body).unwrap();
        assert_eq!(status["images_count"], 2);
    }

    #[tokio::test]
    async fn available_images_are_public_masters_only() {
        let pool = crate::test_support::memory_pool().await;
        sqlx::query("CREATE TABLE images (kind TEXT NOT NULL, status TEXT NOT NULL)")
            .execute(&pool)
            .await
            .expect("create images table");
        for (kind, status) in [
            ("master", "ready"),
            ("master", "ready"),
            ("master", "draft"),
            ("master", "verifying"),
            ("clone", "ready"),
            ("clone", "servicing-failed"),
            ("snapshot", "ready"),
        ] {
            sqlx::query("INSERT INTO images (kind, status) VALUES (?, ?)")
                .bind(kind)
                .bind(status)
                .execute(&pool)
                .await
                .expect("insert image row");
        }

        assert_eq!(
            count_available_images(&pool).await.expect("count images"),
            2
        );
    }
}
