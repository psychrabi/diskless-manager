//! Publish a Windows image with the client tools added.
//!
//! The source image is never edited: a chosen snapshot is cloned, the tools
//! are written to the clone while it is offline, and the clone is snapshotted
//! and published as a new image. A failed run publishes nothing.

use crate::{
    application::installation_service::InstallationService,
    core::image::{Image, ImageKind, OsType, UpdateImageRequest},
    infrastructure::pxe::windows_client_tools::{self, ClientToolsOptions, ClientToolsSource},
    state::AppState,
};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{net::Ipv4Addr, path::PathBuf};

pub const SNAPSHOT: &str = "client-tools";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientToolsRequest {
    pub source_snapshot: String,
    pub new_name: String,
    #[serde(default)]
    pub set_computer_name: bool,
    #[serde(default)]
    pub static_address: bool,
}

pub async fn add(state: &AppState, image_id: &str, request: ClientToolsRequest) -> Result<Image> {
    let images = &state.application.images;
    let source = images.get(image_id).await?;
    ensure!(
        source.os_type == OsType::Windows
            && source.kind != ImageKind::Snapshot
            && source.status == "ready",
        "choose a ready Windows image and one of its snapshots"
    );
    let settings = state.settings.read().await.clone();
    let gateway = request
        .static_address
        .then(|| settings.dhcp.gateway_ip.parse::<Ipv4Addr>())
        .transpose()
        .context("a static address needs an IPv4 gateway in the DHCP settings")?;
    let options = ClientToolsOptions {
        set_computer_name: request.set_computer_name,
        static_address_gateway: gateway,
    };
    let server_url = InstallationService::installer_api_base(&settings);
    let root = PathBuf::from(&settings.http.root_dir);
    let files = tokio::task::spawn_blocking(move || ClientToolsSource::locate(&root))
        .await
        .context("client tools lookup task failed")??;

    let clone = images
        .clone_image(&source.id, &request.source_snapshot, &request.new_name)
        .await?;
    let result = async {
        set_status(state, &clone.id, "preparing").await?;
        let backend = state.application.image_backend.clone();
        let name = clone.name.clone();
        tokio::task::spawn_blocking(move || {
            windows_client_tools::install(backend.as_ref(), &name, &files, &server_url, options)
        })
        .await
        .context("client tools task failed")??;
        images.create_snapshot(&clone.id, SNAPSHOT).await?;
        images.publish_serviced_clone(&clone.id).await
    }
    .await;
    let Err(error) = result else { return result };
    // A volume that could not be unmounted is busy, so ZFS refuses to destroy
    // it; the clone is then kept and marked for manual recovery.
    Err(match discard(state, &clone).await {
        Ok(()) => error,
        Err(cleanup) => {
            if let Err(status) = set_status(state, &clone.id, "servicing-failed").await {
                tracing::warn!(image = %clone.name, "could not mark the failed clone: {status:#}");
            }
            error.context(format!(
                "retained unfinished clone '{}', which could not be removed: {cleanup:#}",
                clone.name
            ))
        }
    })
}

/// Remove an unpublished clone, including the snapshot a late failure left.
async fn discard(state: &AppState, clone: &Image) -> Result<()> {
    let images = &state.application.images;
    for snapshot in images.snapshots(&clone.id).await? {
        images.delete(&snapshot.id).await?;
    }
    images.delete(&clone.id).await
}

async fn set_status(state: &AppState, id: &str, status: &str) -> Result<()> {
    state
        .application
        .images
        .update(
            id,
            UpdateImageRequest {
                name: None,
                os_type: None,
                description: None,
                status: Some(status.into()),
            },
        )
        .await?;
    Ok(())
}
