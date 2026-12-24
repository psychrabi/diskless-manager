//! Add Diskless Client to an image as a new snapshot.
//!
//! The image is not edited in place: its newest snapshot is cloned, the tools
//! are written to the clone while it is offline, and only those changes are
//! added to the image as a snapshot. A failed run changes nothing.

use crate::{
    application::image_service::Publication,
    application::installation_service::InstallationService,
    core::image::{Image, ImageKind, OsType, UpdateImageRequest},
    infrastructure::{
        image::ImageBackend,
        pxe::{
            linux_client_tools,
            windows_client_tools::{self, ClientToolsOptions, ClientToolsSource},
        },
    },
    state::AppState,
};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use std::{net::Ipv4Addr, path::PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientToolsRequest {
    pub source_snapshot: String,
    pub snapshot_name: String,
    #[serde(default)]
    pub set_computer_name: bool,
    #[serde(default)]
    pub static_address: bool,
}

/// The files to add, found before the image is cloned.
enum Tools {
    Windows(ClientToolsSource, ClientToolsOptions),
    Linux(PathBuf),
}

impl Tools {
    fn install(&self, backend: &dyn ImageBackend, clone: &str, server_url: &str) -> Result<()> {
        match self {
            Self::Windows(files, options) => {
                windows_client_tools::install(backend, clone, files, server_url, *options)
            }
            Self::Linux(program) => {
                linux_client_tools::install(backend, clone, program, server_url)
            }
        }
    }
}

pub async fn add(state: &AppState, image_id: &str, request: ClientToolsRequest) -> Result<Image> {
    let images = &state.application.images;
    let source = images.get(image_id).await?;
    ensure!(
        source.kind != ImageKind::Snapshot && source.status == "ready",
        "choose a ready image and one of its snapshots"
    );
    let linux = source.os_type == OsType::Linux;
    ensure!(
        !linux || !(request.set_computer_name || request.static_address),
        "setting the computer name or a static address is available for Windows images only"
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
    let tools = tokio::task::spawn_blocking(move || {
        if linux {
            linux_client_tools::locate(&root).map(Tools::Linux)
        } else {
            ClientToolsSource::locate(&root).map(|files| Tools::Windows(files, options))
        }
    })
    .await
    .context("client tools lookup task failed")??;

    let release = request.snapshot_name.as_str();
    images
        .ensure_publishable(&source.id, &request.source_snapshot, release)
        .await?;
    let leaf = source.name.rsplit('/').next().unwrap_or(&source.name);
    let clone = images
        .clone_image(
            &source.id,
            &request.source_snapshot,
            &format!("{leaf}-{release}"),
        )
        .await?;
    let result = async {
        set_status(state, &clone.id, "preparing").await?;
        let backend = state.application.image_backend.clone();
        let name = clone.name.clone();
        tokio::task::spawn_blocking(move || tools.install(backend.as_ref(), &name, &server_url))
            .await
            .context("client tools task failed")??;
        match images
            .publish_into_source(&source.id, &request.source_snapshot, &clone.name, release)
            .await?
        {
            Publication::Added => Ok(()),
            Publication::Refused(reason) => {
                bail!("{} could not take the new snapshot: {reason}", source.name)
            }
        }
    }
    .await;
    // The working copy goes either way; after a success it is only wasted space.
    let cleanup = discard(state, &clone, release).await;
    match (result, cleanup) {
        (Ok(()), cleanup) => {
            if let Err(cleanup) = cleanup {
                tracing::warn!(image = %clone.name, "could not remove the working copy: {cleanup:#}");
            }
            images.get(&source.id).await
        }
        (Err(error), Ok(())) => Err(error),
        // A volume that could not be unmounted is busy, so ZFS refuses to destroy
        // it; the clone is then kept and marked for manual recovery.
        (Err(error), Err(cleanup)) => {
            if let Err(status) = set_status(state, &clone.id, "servicing-failed").await {
                tracing::warn!(image = %clone.name, "could not mark the failed clone: {status:#}");
            }
            Err(error.context(format!(
                "retained unfinished clone '{}', which could not be removed: {cleanup:#}",
                clone.name
            )))
        }
    }
}

/// Remove the working copy, including the snapshot publication left on it.
async fn discard(state: &AppState, clone: &Image, release: &str) -> Result<()> {
    let images = &state.application.images;
    images.remove_staged_snapshot(&clone.name, release).await?;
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
