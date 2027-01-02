use crate::persistence::repositories::sqlite_maintenance;
use axum::{
    body::Body,
    extract::DefaultBodyLimit,
    http::{Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Router,
};
use serde_json::json;
use std::time::Duration;

// API routes configuration
use crate::api::handlers::{
    alarms::{acknowledge_alarm, list_alarms},
    auth::{
        bootstrap_first_admin, check_admin_exists, login, update_admin_password,
        validate_auth_token,
    },
    backup::{create_backup, restore_backup},
    client_boot_diagnostics::get_boot_diagnostics,
    client_boot_loader::{get_client_boot_loader, set_client_boot_loader},
    client_chap::rotate_client_chap,
    client_delete::delete_client,
    client_enabled_update::update_client,
    client_groups::{
        create_client_group, delete_client_group, list_client_groups, set_client_group,
        update_client_group,
    },
    client_hardware::get_client_hardware,
    client_network_diagnostics,
    client_personalization::{delete_personalization, get_personalization, put_personalization},
    client_storage::delete_client_writeback,
    client_tools::add_client_tools,
    clients::{create_client, exit_legacy_super, request_inventory_boot},
    clients_v2::{get_client, get_client_boot_handoff, get_client_boot_history, list_clients},
    config::get_config,
    control::{
        cancel_operation, get_audit_events, get_audit_logs, get_scheduled_operations,
        reboot_client, shutdown_client,
    },
    dashboard::{get_client_io_metrics, get_client_overview, get_default_image},
    dhcp_reconciliation::{inspect_dhcp_reconciliation, repair_dhcp_reconciliation},
    disks::{create_pool, list_disks, pool_exists, rename_disk},
    game_disks::{
        activate_game_disk_version, discard_game_disk_update, save_game_disk_update,
        start_game_disk_update,
    },
    image_copy::{cancel_copy, copy_image, list_copies},
    images::{
        apply_snapshot, clone_image, create_image, create_snapshot, delete_image, delete_snapshot,
        get_driver_readiness, get_image, get_image_health, get_image_info, get_snapshots,
        import_existing_images, import_image, list_images, list_masters, rename_image,
        resize_image, rollback_snapshot, set_default_image, update_image, verify_image,
    },
    license::{activate_license_handler, get_license_info_handler},
    linux_image_builder::{
        build as build_linux_image, list_operations as list_linux_image_operations,
        preflight as preflight_linux_image,
    },
    logs::{clear_all_logs, clear_logs, get_logs, list_log_dates},
    network_drivers::{
        import as import_network_driver, import_common as import_common_network_drivers,
        list as list_network_drivers, rebuild as rebuild_network_drivers,
        remove as remove_network_driver, status as network_driver_status,
        submit_report as submit_network_driver_report,
    },
    nvmeof::{inspect_nvmeof_boot, prepare_nvmeof_boot, remove_nvmeof_boot},
    pxe::{manage_pxe, proxy_status, select_network_drivers},
    reconciliation::{
        inspect_storage_reconciliation, list_pending_client_recoveries,
        repair_storage_reconciliation, retry_pending_client_recovery,
    },
    services::{
        configure_service, disable_service_boot, enable_service_boot, get_service_config,
        get_service_status, install_service, list_services, restart_all_services, restart_manager,
        restart_service, start_all_services, start_service, stop_all_services, stop_service,
    },
    setup::{complete_setup, get_setup_status},
    ssh::{execute_ssh_command, get_windows_system_info, test_ssh_connection},
    storage_dormant::{get_dormant_cleanup_plan, run_dormant_cleanup},
    storage_maintenance::{get_maintenance_status, start_maintenance, stop_maintenance},
    storage_retention::{get_retention_plan, run_retention},
    storage_spares::list_storage_spares,
    super_client::{
        delete_media, discard_super, enter_super, list_media, list_windows_editions,
        record_verification, save_super, set_media_default, super_status, upload_media,
    },
    system::{
        apply_network_settings, check_dependencies, check_privileged_access, clear_cache,
        close_enrollment, detect_server_network, get_firewall_status, get_interface_ip,
        get_network_interfaces, get_ram_usage, get_server_status, get_settings, get_system_info,
        get_zfs_arcstat, initialize_server, open_enrollment, save_settings,
        setup_privileged_access,
    },
    system_health::get_system_health,
    system_reconciliation::inspect_system_reconciliation_handler,
    users::{create_user, delete_user, get_user, list_users, update_user, update_user_password},
    windows_servicing::{
        capabilities as windows_servicing_capabilities, list_boot_tests,
        list_revisions as list_driver_revisions, prepare_image as prepare_windows_image,
        prepare_image_managed as prepare_windows_image_managed,
        prepare_image_remote as prepare_windows_image_remote,
        prepare_image_remote_catalog as prepare_windows_image_remote_catalog,
        prepare_windows_assignment, remote_capabilities as windows_servicing_remote_capabilities,
        start_boot_test,
    },
    ws::ws_metrics_handler,
    zfs::{
        create_dataset, delete_dataset, get_zpool_stats, list_datasets, list_game_disks,
        list_zpools,
    },
};
use crate::api::middleware::{cors_layer, rate_limit_auth, require_auth, AuthRateLimiter};
use crate::state::AppState;
use tower::limit::ConcurrencyLimitLayer;
use tower_http::trace::TraceLayer;

/// Paths served by the API/WS routers (with JSON 404s). Everything else
/// falls through to the bundled frontend.
fn is_api_or_ws_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/") || path == "/ws" || path.starts_with("/ws/")
}

fn request_timeout_for(path: &str) -> Duration {
    match path {
        "/api/images/linux-builder/preflight" | "/api/images/linux-builder/build" => {
            Duration::from_secs(3900)
        }
        "/api/pxe/manage"
        | "/api/pxe/windows/prepare-image"
        | "/api/pxe/windows/prepare-image/remote"
        | "/api/pxe/windows/prepare-image/remote/catalog"
        | "/api/pxe/windows/prepare-image/managed" => Duration::from_secs(3900),
        "/api/images/upload" | "/api/images/import" => Duration::from_secs(3900),
        "/api/installer-media/upload" => Duration::from_secs(900),
        path if path.starts_with("/api/clients/") && path.ends_with("/legacy-super/exit") => {
            Duration::from_secs(900)
        }
        path if path.starts_with("/api/clients/") && path.contains("/super/") => {
            Duration::from_secs(900)
        }
        path if path.starts_with("/api/images/") && path.ends_with("/client-tools") => {
            Duration::from_secs(900)
        }
        _ => Duration::from_secs(300),
    }
}

async fn await_request(timeout: Duration, task: tokio::task::JoinHandle<Response>) -> Response {
    // Dropping a JoinHandle detaches work; its mutation guards stay owned by the task.
    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            tracing::error!(%error, "API request task failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
    }
}

/// Whether a request's handlers call synchronous ZFS/system integration code
/// directly and must therefore run on the blocking pool.
///
/// Client, ZFS, and system handlers still call the storage backend inline.
/// Image handlers (`/api/images`, `/api/masters`) deliberately stay on the
/// async worker: `ImageService` already moves its ZFS work onto the blocking
/// pool through `run_blocking`, and running the request there too would
/// occupy two blocking threads per image operation, the nesting
/// `run_blocking` warns can starve the pool. The disk, service, and
/// reconciliation handlers use Tokio processes and async repositories.
/// Sending a message waits for the client without touching storage, so it must
/// not hold a blocking thread meanwhile.
fn runs_on_blocking_pool(path: &str) -> bool {
    if path.ends_with("/diskless-client/message") {
        return false;
    }
    ["/api/clients", "/api/zfs", "/api/system"]
        .iter()
        .any(|prefix| {
            path == *prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
}

async fn apply_request_timeout(request: Request<Body>, next: Next) -> Response {
    let path = request.uri().path();
    // Cancel an incomplete upload on timeout or disconnect. Once conversion
    // starts, its blocking worker owns both staging and the mutation lock.
    if path == "/api/images/upload" {
        return match tokio::time::timeout(request_timeout_for(path), next.run(request)).await {
            Ok(response) => response,
            Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
        };
    }
    let timeout = request_timeout_for(path);
    let task = if runs_on_blocking_pool(path) {
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || runtime.block_on(next.run(request)))
    } else {
        tokio::spawn(next.run(request))
    };
    await_request(timeout, task).await
}

/// Routes a booted client's own software uses. They are served by the
/// management listener and by the client-facing enrollment listener, because
/// the management port is not reachable from clients by default.
///
/// Client driver reports carry no bearer token (no shared credential
/// lives in the common image); trust comes from the active iSCSI
/// session peer binding verified in the handler.
pub(crate) fn reporter_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/pxe/network-drivers/reports",
            post(submit_network_driver_report),
        )
        // Console registration is bound to the client's live iSCSI session in
        // the handler, like driver reports. The UltraVNC files hold no secret.
        .route(
            "/api/pxe/remote-console/register",
            post(crate::api::handlers::remote_console::register),
        )
        .route(
            "/api/pxe/remote-console/ultravnc",
            get(crate::api::handlers::remote_console::ultravnc_manifest),
        )
        .route(
            "/api/pxe/remote-console/ultravnc/{name}",
            get(crate::api::handlers::remote_console::ultravnc_file),
        )
        .route(
            "/api/pxe/diskless-client/check-in",
            post(crate::api::handlers::diskless_client::check_in)
                .layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/pxe/diskless-client/message-receipt",
            post(crate::api::handlers::diskless_client::confirm_message)
                .layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route(
            "/api/pxe/diskless-client/download",
            get(crate::api::handlers::diskless_client::download),
        )
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
}

pub fn create_app(state: AppState) -> Router {
    let cors = cors_layer();
    let rate_limiter = AuthRateLimiter::new();
    let media_body_limit = state
        .settings
        .try_read()
        .expect("settings are available while constructing the API router")
        .installer_media
        .request_body_limit();

    // Periodically purge stale rate-limit entries.
    {
        let limiter = rate_limiter.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                limiter.cleanup().await;
            }
        });
    }

    // Health check checks DB connectivity.
    let health_pool = state.db_pool.clone();
    let public_router = Router::new()
        .route(
            "/health",
            get(move || {
                let pool = health_pool.clone();
                async move {
                    match sqlite_maintenance::check_connection(&pool).await {
                        Ok(_) => (StatusCode::OK, "OK").into_response(),
                        Err(_) => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            axum::Json(json!({ "error": "database unavailable" })),
                        )
                            .into_response(),
                    }
                }
            }),
        )
        .route("/api/auth/login", post(login))
        .route("/api/auth/validate", post(validate_auth_token))
        .route("/api/auth/bootstrap", post(bootstrap_first_admin))
        .route("/api/auth/admin/exists", get(check_admin_exists))
        .merge(reporter_routes())
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(state.clone());

    let ws_router = Router::new()
        .route("/ws/metrics", axum::routing::get(ws_metrics_handler))
        .route(
            "/ws/winpe-console/{id}",
            get(crate::api::handlers::installation::console_socket),
        )
        .route(
            "/ws/client-console/{id}",
            get(crate::api::handlers::remote_console::socket),
        )
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_auth,
        ));

    let api_router = Router::new()
        .merge(crate::api::handlers::hardware_identity::router())
        .route(
            "/api/clients/{id}/installation-sessions",
            get(crate::api::handlers::installation::list)
                .post(crate::api::handlers::installation::create)
                .delete(crate::api::handlers::installation::clear),
        )
        .route(
            "/api/network-cards",
            get(crate::api::handlers::saved_network_cards::list)
                .post(crate::api::handlers::saved_network_cards::save),
        )
        .route(
            "/api/network-cards/{id}",
            delete(crate::api::handlers::saved_network_cards::remove),
        )
        .route(
            "/api/server-image-build",
            get(crate::api::handlers::server_image_build::status)
                .post(crate::api::handlers::server_image_build::start),
        )
        .route(
            "/api/clients/{id}/installation-preview",
            post(crate::api::handlers::installation::preview),
        )
        .route(
            "/api/installation-sessions/{id}/cancel",
            post(crate::api::handlers::installation::cancel),
        )
        .route(
            "/api/installation-sessions/{id}/close-recovery",
            post(crate::api::handlers::installation::close_recovery),
        )
        .route(
            "/api/installation-sessions/{id}/close",
            post(crate::api::handlers::installation::close_recovery),
        )
        .route(
            "/api/installation-sessions/{id}/retry-cleanup",
            post(crate::api::handlers::installation::close_recovery),
        )
        .route(
            "/api/installation-sessions/{id}/retry",
            post(crate::api::handlers::installation::retry),
        )
        .route(
            "/api/installation-sessions/{id}/console",
            get(crate::api::handlers::installation::console_credentials),
        )
        .route(
            "/api/remote-consoles",
            get(crate::api::handlers::remote_console::list),
        )
        .route(
            "/api/clients/{id}/console",
            get(crate::api::handlers::remote_console::credentials),
        )
        .merge(client_routes())
        .merge(image_routes(media_body_limit))
        .merge(installer_media_routes(media_body_limit))
        .merge(system_routes())
        .merge(network_driver_routes())
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_auth,
        ));

    // Serve the bundled frontend; extensionless unknown paths fall through
    // to index.html for client-side routing, while missing assets keep a
    // real 404. FRONTEND_DIR defaults to the Vite output next to the
    // source tree.
    let frontend_dir = std::env::var("FRONTEND_DIR").unwrap_or_else(|_| "../dist".to_string());
    let static_files = tower_http::services::ServeDir::new(&frontend_dir);
    let index_file = tower_http::services::ServeFile::new(format!("{frontend_dir}/index.html"));

    let api = Router::new()
        .merge(public_router)
        .merge(ws_router)
        .merge(api_router);

    Router::new()
        .merge(api)
        .fallback(move |request: axum::extract::Request| async move {
            use tower::ServiceExt;
            if is_api_or_ws_path(request.uri().path()) {
                return (
                    StatusCode::NOT_FOUND,
                    axum::Json(json!({ "error": "route not found" })),
                )
                    .into_response();
            }
            // tower-http keeps ServeDir's 404 status on the index fallback,
            // so route directories to index.html explicitly for a clean 200.
            let is_asset = request
                .uri()
                .path()
                .rsplit('/')
                .next()
                .is_some_and(|segment| segment.contains('.'));
            let response = if is_asset {
                static_files
                    .oneshot(request)
                    .await
                    .expect("static file service is infallible")
                    .map(axum::body::Body::new)
            } else {
                index_file
                    .oneshot(request)
                    .await
                    .expect("static file service is infallible")
                    .map(axum::body::Body::new)
            };
            response
        })
        .layer(tower_http::timeout::RequestBodyTimeoutLayer::new(
            crate::api::middleware::BODY_IDLE_TIMEOUT,
        ))
        .layer(cors)
        .layer(axum::middleware::from_fn_with_state(
            rate_limiter,
            rate_limit_auth,
        ))
        .layer(TraceLayer::new_for_http())
        .layer(ConcurrencyLimitLayer::new(100))
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .layer(axum::middleware::from_fn(apply_request_timeout))
        .layer(axum::middleware::from_fn(
            crate::api::error::normalize_api_errors,
        ))
        .with_state(state)
}

fn client_routes() -> Router<AppState> {
    Router::new()
        .route("/api/clients", get(list_clients).post(create_client))
        .route(
            "/api/groups",
            get(list_client_groups).post(create_client_group),
        )
        .route(
            "/api/groups/{id}",
            put(update_client_group).delete(delete_client_group),
        )
        .route("/api/clients/{id}/group", put(set_client_group))
        .route(
            "/api/clients/{id}/boot-loader",
            get(get_client_boot_loader).put(set_client_boot_loader),
        )
        .route(
            "/api/clients/{id}",
            get(get_client).put(update_client).delete(delete_client),
        )
        .route(
            "/api/clients/{id}/boot-history",
            get(get_client_boot_history),
        )
        .route(
            "/api/clients/{id}/boot-handoff",
            get(get_client_boot_handoff),
        )
        .route(
            "/api/clients/{id}/boot-diagnostics",
            get(get_boot_diagnostics),
        )
        .route("/api/clients/{id}/hardware", get(get_client_hardware))
        .route(
            "/api/clients/{id}/diskless-client",
            get(crate::api::handlers::diskless_client::get)
                .put(crate::api::handlers::diskless_client::configure),
        )
        .route(
            "/api/clients/{id}/diskless-client/message",
            post(crate::api::handlers::diskless_client::send_message),
        )
        .route(
            "/api/clients/{id}/network-diagnostics-boot",
            post(client_network_diagnostics::queue),
        )
        .route(
            "/api/clients/{id}/windows-personalization",
            get(get_personalization)
                .put(put_personalization)
                .delete(delete_personalization),
        )
        .route("/api/clients/{id}/super/status", get(super_status))
        .route("/api/clients/{id}/super/enter", post(enter_super))
        .route("/api/clients/{id}/super/save", post(save_super))
        .route("/api/clients/{id}/super/discard", post(discard_super))
        .route(
            "/api/clients/{id}/nvmeof",
            get(inspect_nvmeof_boot).delete(remove_nvmeof_boot),
        )
        .route(
            "/api/clients/{id}/nvmeof/prepare",
            post(prepare_nvmeof_boot),
        )
        .route(
            "/api/clients/{id}/legacy-super/exit",
            post(exit_legacy_super),
        )
        .route("/api/clients/{id}/shutdown", post(shutdown_client))
        .route(
            "/api/clients/{id}/inventory-boot",
            post(request_inventory_boot),
        )
        .route("/api/clients/{id}/chap/rotate", post(rotate_client_chap))
        .route(
            "/api/clients/{id}/writeback/delete",
            post(delete_client_writeback),
        )
        .route("/api/clients/{id}/reboot", post(reboot_client))
        .route(
            "/api/operations/{operation_id}/cancel",
            post(cancel_operation),
        )
        .route("/api/audit-logs", get(get_audit_logs))
        .route("/api/audit-events", get(get_audit_events))
        .route("/api/scheduled-operations", get(get_scheduled_operations))
}

fn image_routes(media_body_limit: usize) -> Router<AppState> {
    Router::new()
        .route("/api/images", get(list_images).post(create_image))
        .route(
            "/api/images/linux-builder/preflight",
            post(preflight_linux_image),
        )
        .route("/api/images/linux-builder/build", post(build_linux_image))
        .route(
            "/api/images/linux-builder/operations",
            get(list_linux_image_operations),
        )
        .route("/api/masters", get(list_masters))
        .route(
            "/api/images/{id}",
            get(get_image).put(update_image).delete(delete_image),
        )
        .route(
            "/api/images/{id}/ssh",
            get(crate::api::handlers::image_ssh::get).put(crate::api::handlers::image_ssh::put),
        )
        .route("/api/images/{id}/rename", put(rename_image))
        .route("/api/images/import", post(import_image))
        .route(
            "/api/images/upload",
            post(crate::api::handlers::image_upload::upload)
                .layer(DefaultBodyLimit::max(media_body_limit)),
        )
        .route("/api/images/import-scan", post(import_existing_images))
        .route("/api/images/{id}/clone", post(clone_image))
        .route("/api/images/copies", get(list_copies))
        .route("/api/images/copies/{job_id}/cancel", post(cancel_copy))
        .route("/api/images/{id}/copy", post(copy_image))
        .route("/api/images/{id}/client-tools", post(add_client_tools))
        .route(
            "/api/images/{id}/snapshots",
            post(create_snapshot).get(get_snapshots),
        )
        .route(
            "/api/images/{id}/snapshots/{snapshot_name}",
            delete(delete_snapshot),
        )
        .route(
            "/api/images/{id}/snapshots/{snapshot_name}/apply",
            post(apply_snapshot),
        )
        .route(
            "/api/images/{id}/snapshots/{snapshot_name}/rollback",
            post(rollback_snapshot),
        )
        .route("/api/images/{id}/info", get(get_image_info))
        .route("/api/images/{id}/health", get(get_image_health))
        .route(
            "/api/images/{id}/driver-readiness",
            get(get_driver_readiness),
        )
        .route("/api/images/{id}/resize", post(resize_image))
        .route("/api/images/{id}/verify", post(verify_image))
        .route("/api/images/{id}/set-default", post(set_default_image))
        .route("/api/dashboard/default-image", get(get_default_image))
}

fn installer_media_routes(media_body_limit: usize) -> Router<AppState> {
    Router::new()
        .route("/api/installer-media", get(list_media))
        .route(
            "/api/installer-media/upload",
            post(upload_media).layer(DefaultBodyLimit::max(media_body_limit)),
        )
        .route("/api/installer-media/{id}/default", post(set_media_default))
        .route(
            "/api/installer-media/{id}/windows-editions",
            get(list_windows_editions),
        )
        .route(
            "/api/installer-media/{id}/verification",
            post(record_verification),
        )
        .route("/api/installer-media/{id}", delete(delete_media))
}

fn system_routes() -> Router<AppState> {
    Router::new()
        .route("/api/config", get(get_config))
        .route("/api/license/info", get(get_license_info_handler))
        .route("/api/disks", get(list_disks))
        .route("/api/disks/pool/exists", get(pool_exists))
        .route("/api/system/dependencies", get(check_dependencies))
        .route("/api/services", get(list_services))
        .route("/api/services/{name}/status", get(get_service_status))
        .route("/api/services/{name}/start", post(start_service))
        .route("/api/services/{name}/stop", post(stop_service))
        .route("/api/services/{name}/restart", post(restart_service))
        .route(
            "/api/services/{name}/boot/enable",
            post(enable_service_boot),
        )
        .route(
            "/api/services/{name}/boot/disable",
            post(disable_service_boot),
        )
        .route("/api/services/all/start", post(start_all_services))
        .route("/api/services/all/stop", post(stop_all_services))
        .route("/api/services/all/restart", post(restart_all_services))
        .route("/api/system/restart-manager", post(restart_manager))
        .route("/api/services/{name}/config", get(get_service_config))
        .route("/api/services/{name}/configure", post(configure_service))
        .route("/api/services/install", post(install_service))
        .route("/api/system/info", get(get_system_info))
        .route("/api/system/status", get(get_server_status))
        .route("/api/system/setup", get(get_setup_status))
        .route("/api/system/setup/complete", post(complete_setup))
        .route("/api/system/backup", get(create_backup))
        .route(
            "/api/system/restore",
            post(restore_backup).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/api/system/initialize", post(initialize_server))
        .route("/api/system/cache/clear", post(clear_cache))
        .route(
            "/api/system/network/interfaces",
            get(get_network_interfaces),
        )
        .route(
            "/api/system/network/interfaces/{name}/ip",
            get(get_interface_ip),
        )
        .route("/api/system/network/detect", post(detect_server_network))
        .route("/api/system/network/apply", post(apply_network_settings))
        .route("/api/system/settings", get(get_settings).put(save_settings))
        .route("/api/system/firewall", get(get_firewall_status))
        .route("/api/system/enrollment/open", post(open_enrollment))
        .route("/api/system/enrollment/close", post(close_enrollment))
        .route(
            "/api/system/privileged-access",
            get(check_privileged_access).post(setup_privileged_access),
        )
        .route("/api/system/ram-usage", get(get_ram_usage))
        .route("/api/system/health", get(get_system_health))
        .route("/api/system/zfs-arcstat", get(get_zfs_arcstat))
        .route("/api/system/storage/spares", get(list_storage_spares))
        .route("/api/system/storage/retention", get(get_retention_plan))
        .route("/api/system/storage/retention/run", post(run_retention))
        .route("/api/system/storage/dormant", get(get_dormant_cleanup_plan))
        .route("/api/system/storage/dormant/run", post(run_dormant_cleanup))
        .route(
            "/api/system/storage/maintenance",
            get(get_maintenance_status),
        )
        .route(
            "/api/system/storage/maintenance/start",
            post(start_maintenance),
        )
        .route(
            "/api/system/storage/maintenance/stop",
            post(stop_maintenance),
        )
        .route("/api/alarms", get(list_alarms))
        .route("/api/alarms/{id}/acknowledge", post(acknowledge_alarm))
        .route(
            "/api/system/reconciliation",
            get(inspect_system_reconciliation_handler),
        )
        .route(
            "/api/system/reconciliation/storage",
            get(inspect_storage_reconciliation),
        )
        .route(
            "/api/system/reconciliation/storage/{id}",
            post(repair_storage_reconciliation),
        )
        .route(
            "/api/system/reconciliation/recoveries",
            get(list_pending_client_recoveries),
        )
        .route(
            "/api/system/reconciliation/recoveries/{id}/retry",
            post(retry_pending_client_recovery),
        )
        .route(
            "/api/system/reconciliation/dhcp",
            get(inspect_dhcp_reconciliation),
        )
        .route(
            "/api/system/reconciliation/dhcp/{id}",
            post(repair_dhcp_reconciliation),
        )
        .route("/api/disks/{name}/rename", put(rename_disk))
        .route("/api/disks/pool", post(create_pool))
        .route("/api/zfs/pools", get(list_zpools))
        .route("/api/zfs/pools/stats", get(get_zpool_stats))
        .route("/api/zfs/datasets", get(list_datasets).post(create_dataset))
        .route("/api/zfs/game-disks", get(list_game_disks))
        .route("/api/game-disks/update", post(start_game_disk_update))
        .route("/api/game-disks/save", post(save_game_disk_update))
        .route("/api/game-disks/discard", post(discard_game_disk_update))
        .route("/api/game-disks/activate", post(activate_game_disk_version))
        .route("/api/zfs/datasets/{*dataset}", delete(delete_dataset))
        .route("/api/dashboard/clients", get(get_client_overview))
        .route(
            "/api/dashboard/clients/io-metrics",
            get(get_client_io_metrics),
        )
        .route("/api/logs", get(get_logs).delete(clear_logs))
        .route("/api/logs/dates", get(list_log_dates))
        .route("/api/logs/all", delete(clear_all_logs))
        .route("/api/license/activate", post(activate_license_handler))
        .route("/api/users", get(list_users).post(create_user))
        .route(
            "/api/users/{id}",
            get(get_user).put(update_user).delete(delete_user),
        )
        .route("/api/users/{id}/password", put(update_user_password))
        .route("/api/auth/admin/password", put(update_admin_password))
        .route("/api/ssh/test-connection", post(test_ssh_connection))
        .route("/api/ssh/execute-command", post(execute_ssh_command))
        .route("/api/ssh/system-info", post(get_windows_system_info))
}

fn network_driver_routes() -> Router<AppState> {
    Router::new()
        .route("/api/pxe/manage", get(proxy_status).post(manage_pxe))
        .route(
            "/api/pxe/network-drivers",
            get(list_network_drivers).post(import_network_driver),
        )
        .route(
            "/api/pxe/network-drivers/common",
            post(import_common_network_drivers),
        )
        .route(
            "/api/pxe/network-drivers/status",
            get(network_driver_status),
        )
        .route(
            "/api/pxe/network-drivers/rebuild",
            post(rebuild_network_drivers),
        )
        .route(
            "/api/pxe/network-drivers/select",
            post(select_network_drivers),
        )
        .route(
            "/api/pxe/network-drivers/{id}",
            delete(remove_network_driver),
        )
        .route(
            "/api/pxe/windows/servicing",
            get(windows_servicing_capabilities),
        )
        .route("/api/pxe/windows/revisions", get(list_driver_revisions))
        .route(
            "/api/pxe/windows/boot-tests",
            get(list_boot_tests).post(start_boot_test),
        )
        .route(
            "/api/pxe/windows/prepare-image",
            post(prepare_windows_image),
        )
        .route(
            "/api/pxe/windows/servicing/remote",
            post(windows_servicing_remote_capabilities),
        )
        .route(
            "/api/pxe/windows/prepare-image/remote",
            post(prepare_windows_image_remote),
        )
        .route(
            "/api/pxe/windows/prepare-image/managed",
            post(prepare_windows_image_managed),
        )
        .route(
            "/api/pxe/windows/prepare-assignment",
            post(prepare_windows_assignment),
        )
        .route(
            "/api/pxe/windows/prepare-image/remote/catalog",
            post(prepare_windows_image_remote_catalog),
        )
}

#[cfg(test)]
mod tests {
    use super::{is_api_or_ws_path, request_timeout_for};
    use axum::response::IntoResponse;
    use std::time::Duration;

    #[test]
    fn spa_fallback_covers_only_non_api_paths() {
        for path in ["/api", "/api/clients", "/ws", "/ws/metrics"] {
            assert!(is_api_or_ws_path(path), "{path}");
        }
        for path in ["/", "/clients", "/images", "/login", "/api-docs"] {
            assert!(!is_api_or_ws_path(path), "{path}");
        }
    }

    #[test]
    fn windows_image_preparation_gets_time_for_dism_servicing() {
        assert_eq!(
            request_timeout_for("/api/pxe/windows/prepare-image/remote/catalog"),
            Duration::from_secs(3900)
        );
        assert_eq!(
            request_timeout_for("/api/pxe/windows/prepare-image/managed"),
            Duration::from_secs(3900)
        );
        assert_eq!(
            request_timeout_for("/api/clients"),
            Duration::from_secs(300)
        );
        assert_eq!(
            request_timeout_for("/api/clients/client-1/legacy-super/exit"),
            Duration::from_secs(900)
        );
        assert_eq!(
            request_timeout_for("/api/images/linux-builder/preflight"),
            Duration::from_secs(3900)
        );
        assert_eq!(
            request_timeout_for("/api/images/linux-builder/build"),
            Duration::from_secs(3900)
        );
    }
    #[test]
    fn only_inline_storage_requests_run_on_the_blocking_pool() {
        for path in [
            "/api/clients",
            "/api/clients/pc/identity",
            "/api/zfs/pools",
            "/api/system/settings",
        ] {
            assert!(super::runs_on_blocking_pool(path), "{path}");
        }
        // ImageService schedules its own blocking work; see runs_on_blocking_pool.
        for path in [
            "/api/clientsx",
            "/api/clients/pc/diskless-client/message",
            "/api/images",
            "/api/images/img/rename",
            "/api/masters",
            "/api/disks",
            "/api/services",
            "/api/logs",
        ] {
            assert!(!super::runs_on_blocking_pool(path), "{path}");
        }
    }

    #[tokio::test]
    async fn request_timeout_keeps_the_mutation_lock_until_work_finishes() {
        let lock = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        let guard = lock.clone().lock_owned().await;
        let finish = std::sync::Arc::new(tokio::sync::Notify::new());
        let worker_finish = finish.clone();
        let task = tokio::spawn(async move {
            let _guard = guard;
            worker_finish.notified().await;
            axum::http::StatusCode::OK.into_response()
        });
        let response = super::await_request(Duration::from_millis(1), task).await;
        assert_eq!(response.status(), axum::http::StatusCode::REQUEST_TIMEOUT);
        assert!(lock.try_lock().is_err());
        finish.notify_one();
        let _guard = tokio::time::timeout(Duration::from_secs(1), lock.lock())
            .await
            .unwrap();
    }
}
