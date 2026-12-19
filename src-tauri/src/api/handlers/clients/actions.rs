//! Client actions requested through `PUT /api/clients/{id}` with an
//! `action` field: power control, Super mode and writeback resets.
//!
//! [`super::update_client`] dispatches here while holding the client's
//! mutation lock. It has already refused every action except `shutdown` on
//! reserved storage, and every action except `wake`, `reboot` and `shutdown`
//! while a storage recovery is pending.

use axum::{http::StatusCode, Json};
use chrono::Utc;
use log::{error, info};
use serde_json::Value;
use std::process::Command;

use super::{
    build_storage_spec, client_internal_error, image_service, preserve_persisted_target_iqn,
    refresh_dhcp, select_super_snapshot, storage_from_client,
};
use crate::{
    api::error::{api_error, ApiResult},
    core::client::{Client, UpdateClientRequest},
    persistence::repositories::client,
    state::AppState,
};

pub(super) async fn wake_client(client: &Client) -> ApiResult<Json<Client>> {
    let mac = &client.mac;

    info!(
        "Attempting to send WOL packet to client {} ({})",
        client.name, mac
    );

    let mut wake_cmd = Command::new(crate::platform::wol_binary());
    wake_cmd.arg(mac);
    let result = crate::api::util::run_command(&mut wake_cmd).await;

    match result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);

            let stderr = String::from_utf8_lossy(&output.stderr);

            if output.status.success() {
                info!(
                    "Successfully sent WOL packet using wakeonlan to client {} ({}). Output: {}",
                    client.name, mac, stdout
                );

                return Ok(Json(client.clone()));
            }

            error!(
                "wakeonlan failed for client {} ({}). Status: {:?}, Stderr: {}",
                client.name, mac, output.status, stderr
            );
        }

        Err(e) => {
            error!("wakeonlan command not found or failed: {}", e);
        }
    }

    // Fallback to etherwake.
    let mut ether_cmd = Command::new("etherwake");
    ether_cmd.args(["-b", mac]);
    let ether_result = crate::api::util::run_command(&mut ether_cmd).await;

    match ether_result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);

            let stderr = String::from_utf8_lossy(&output.stderr);

            if output.status.success() {
                info!(
                    "Successfully sent WOL packet using etherwake to client {} ({}). Output: {}",
                    client.name, mac, stdout
                );

                return Ok(Json(client.clone()));
            }

            let error_msg = format!(
                "etherwake failed for client {} ({}): {}",
                client.name, mac, stderr
            );

            error!("{}", error_msg);

            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                error_msg,
                Value::Null,
            ))
        }

        Err(e) => {
            let error_msg = format!(
                "Failed to execute etherwake for client {} ({}): {}",
                client.name, mac, e
            );

            error!("{}", error_msg);

            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                error_msg,
                Value::Null,
            ))
        }
    }
}

pub(super) async fn reboot_client(state: &AppState, client: &Client) -> ApiResult<Json<Client>> {
    let ip = &client.ip;

    if ip.is_empty() {
        let error_msg = format!("IP address not found for '{}'", client.name);

        return Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_msg,
            Value::Null,
        ));
    }

    let master_os =
        crate::api::handlers::control::resolve_master_os(&state.db_pool, &client.master)
            .await
            .map_err(|error| api_error(StatusCode::BAD_REQUEST, error, Value::Null))?;
    let mut cmd = crate::api::handlers::control::build_power_command(
        "reboot",
        ip,
        &master_os,
        master_os == "windows",
        "diskless",
    );
    let output = crate::api::util::run_command(&mut cmd)
        .await
        .map_err(|error| {
            client_internal_error(&client.id, "Failed to run the power command", error)
        })?;
    if !output.status.success() {
        return Err(api_error(
            StatusCode::BAD_GATEWAY,
            format!(
                "Failed to reboot client: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
            Value::Null,
        ));
    }

    info!("Reboot command sent to {} ({})", client.name, ip);

    Ok(Json(client.clone()))
}

pub(super) async fn shutdown_client(state: &AppState, client: &Client) -> ApiResult<Json<Client>> {
    let ip = &client.ip;

    if ip.is_empty() {
        let error_msg = format!("IP address not found for '{}'", client.name);

        return Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_msg,
            Value::Null,
        ));
    }

    let master_os =
        crate::api::handlers::control::resolve_master_os(&state.db_pool, &client.master)
            .await
            .map_err(|error| api_error(StatusCode::BAD_REQUEST, error, Value::Null))?;
    let mut cmd = crate::api::handlers::control::build_power_command(
        "shutdown",
        ip,
        &master_os,
        master_os == "windows",
        "diskless",
    );
    let output = crate::api::util::run_command(&mut cmd)
        .await
        .map_err(|error| {
            client_internal_error(&client.id, "Failed to run the power command", error)
        })?;
    if !output.status.success() {
        return Err(api_error(
            StatusCode::BAD_GATEWAY,
            format!(
                "Failed to shutdown client: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
            Value::Null,
        ));
    }

    info!("Shutdown command sent to {} ({})", client.name, ip);

    Ok(Json(client.clone()))
}

pub(super) async fn toggle_super_mode(
    state: &AppState,
    claims: &crate::types::Claims,
    client: &Client,
    request: &UpdateClientRequest,
) -> ApiResult<Json<Client>> {
    let Some(make_super) = request.make_super else {
        return Ok(Json(client.clone()));
    };

    if !claims.is_admin() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "Only administrators can change Super mode",
            Value::Null,
        ));
    }
    if make_super {
        return Err(api_error(StatusCode::CONFLICT, "Use the managed Super session API; the legacy toggle can export a shared image as writable storage", Value::Null));
    }
    if client.is_super_mode() {
        return Err(api_error(
            StatusCode::CONFLICT,
            "Use the administrator-only legacy Super exit operation and select a snapshot",
            Value::Null,
        ));
    }
    let settings = state.settings.read().await;

    let master = client.master.trim().to_string();

    if master.is_empty() || master == "pending" {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!(
                "Cannot toggle Super mode for '{}': no master image configured",
                client.name
            ),
            Value::Null,
        ));
    }

    // The assignment decides what "currently super" means. A
    // client that boots a snapshot clone has no direct image
    // writes to return, and rebuilding its storage anyway would
    // discard the clone it is meant to keep.
    if !client.is_super_client() {
        return Err(api_error(StatusCode::CONFLICT, format!(
                                            "Cannot disable Super mode for '{}': it boots a snapshot clone, not an image directly. Nothing was changed.",
                                            client.name
                                    ), Value::Null));
    }

    if crate::utils::network::is_online(&client.ip).await {
        return Err(api_error(
            StatusCode::CONFLICT,
            format!(
                "Cannot toggle Super mode for '{}': client must be offline",
                client.name
            ),
            Value::Null,
        ));
    }

    let mut client = client.clone();

    {
        // -------------------------------------------------------
        // Disable Super mode: revert the client to a snapshot
        // clone of the master.
        // -------------------------------------------------------
        info!(
            "Disabling Super mode for client '{}' using master '{}'",
            client.name, master
        );

        let image = image_service(state).get(&master).await.map_err(|e| {
            client_internal_error(&client.id, "Failed to look up the master image", e)
        })?;

        let snapshots = image_service(state)
            .snapshots(&image.id)
            .await
            .map_err(|e| {
                client_internal_error(&client.id, "Failed to list the master's snapshots", e)
            })?;

        let snapshot_image =
            select_super_snapshot(&snapshots, &master, request.snapshot.as_deref())
                .map_err(|error| api_error(StatusCode::BAD_REQUEST, error, Value::Null))?;

        let Some(snapshot_image) = snapshot_image else {
            return Err(api_error(StatusCode::BAD_REQUEST, format!(
                                                    "Cannot disable Super mode for '{}': no snapshots found for master '{}'. Client remains in Super mode.",
                                                    client.name, master
                                            ), Value::Null));
        };

        let snapshot_source = format!("{}@{}", master, snapshot_image.name);

        let current_storage = storage_from_client(&state.config, &settings, &client)
            .await
            .map_err(|error| {
                client_internal_error(
                    &client.id,
                    "Failed to read the client's current storage",
                    error,
                )
            })?;

        if let Err(error) = state
            .application
            .storage
            .destroy_client_storage(&current_storage)
        {
            tracing::warn!(
                "Failed to remove existing storage before disabling Super mode for '{}': {}",
                client.name,
                error
            );
        }

        let mut spec = build_storage_spec(
            &state.config,
            &settings,
            &client.id,
            &client.name,
            &master,
            Some(&snapshot_source),
            client.use_game_disk.unwrap_or(false),
        )
        .await
        .map_err(|error| api_error(StatusCode::BAD_REQUEST, error, Value::Null))?;

        preserve_persisted_target_iqn(&mut spec, &client);

        // A super-mode rebuild must not silently drop target
        // authentication.
        spec.chap = crate::core::reconciliation::ensure_chap_credentials(
            &state.db_pool,
            &client.id,
            &client.name,
            client.chap_enabled.unwrap_or(false),
        )
        .await
        .map_err(|error| {
            client_internal_error(&client.id, "Failed to resolve CHAP credentials", error)
        })?;

        let storage = state
            .application
            .storage
            .create_client_storage(&spec)
            .map_err(|error| {
                client_internal_error(
                    &client.id,
                    "Failed to rebuild client storage from the snapshot",
                    error,
                )
            })?;

        client.mode = None;
        client.master = master;
        client.snapshot = Some(snapshot_source.clone());
        client.block_device = Some(format!("/dev/zvol/{}", storage.dataset()));
        client.block_store = Some(storage.backstore().to_string());
        client.target_iqn = Some(storage.target_iqn().to_string());

        info!(
            "Super mode disabled for client '{}': storage rebuilt from snapshot '{}'",
            client.name, snapshot_source
        );
    }

    client.updated_at = Utc::now();

    client.last_modified = Some(client.updated_at.format("%Y-%m-%d %H:%M:%S").to_string());

    client::persist_client_runtime_state(&client, &state.db_pool)
        .await
        .map_err(|e| client_internal_error(&client.id, "Failed to save the Super mode state", e))?;

    info!(
        "Super mode state saved for client '{}': mode={:?}, device={}",
        client.name,
        client.mode,
        client.block_device.as_deref().unwrap_or_default()
    );

    drop(settings);

    if let Err(e) = state.refresh_client_ips().await {
        tracing::warn!("Failed to refresh client IPs cache: {}", e);
    }

    let settings = state.settings.read().await;

    refresh_dhcp(state, &settings, "toggling super mode").await;

    Ok(Json(client))
}

pub(super) async fn reset_client_writeback(
    state: &AppState,
    client: &Client,
) -> ApiResult<Json<Client>> {
    info!("Reset writeback for client: {}", client.name);

    let snapshot = match client.snapshot.as_deref() {
        Some(value) if !value.trim().is_empty() => value,

        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "Cannot reset writeback: client has no snapshot configured",
                Value::Null,
            ));
        }
    };

    let settings = state.settings.read().await;

    let mut spec = build_storage_spec(
        &state.config,
        &settings,
        &client.id,
        &client.name,
        &client.master,
        Some(snapshot),
        client.use_game_disk.unwrap_or(false),
    )
    .await
    .map_err(|error| api_error(StatusCode::BAD_REQUEST, error, Value::Null))?;

    preserve_persisted_target_iqn(&mut spec, client);

    let current = storage_from_client(&state.config, &settings, client)
        .await
        .map_err(|error| {
            client_internal_error(
                &client.id,
                "Failed to read the client's current storage",
                error,
            )
        })?;

    state
        .application
        .storage
        .reset_client_storage(&current, &spec)
        .map_err(|error| {
            client_internal_error(&client.id, "Failed to reset client storage", error)
        })?;

    info!("Successfully reset writeback for client '{}'", client.name);

    Ok(Json(client.clone()))
}

pub(super) async fn reset_client_clean(
    state: &AppState,
    client: &Client,
) -> ApiResult<Json<Client>> {
    info!("Reset to clean state for client: {}", client.name);

    let settings = state.settings.read().await;

    let source = client
        .snapshot
        .as_deref()
        .filter(|value| !value.trim().is_empty());

    let mut spec = build_storage_spec(
        &state.config,
        &settings,
        &client.id,
        &client.name,
        &client.master,
        source,
        client.use_game_disk.unwrap_or(false),
    )
    .await
    .map_err(|error| api_error(StatusCode::BAD_REQUEST, error, Value::Null))?;

    preserve_persisted_target_iqn(&mut spec, client);

    let current = storage_from_client(&state.config, &settings, client)
        .await
        .map_err(|error| {
            client_internal_error(
                &client.id,
                "Failed to read the client's current storage",
                error,
            )
        })?;

    state
        .application
        .storage
        .reset_client_storage(&current, &spec)
        .map_err(|error| {
            client_internal_error(&client.id, "Failed to reset client storage", error)
        })?;

    info!("Successfully reset client '{}' to clean state", client.name);

    Ok(Json(client.clone()))
}
