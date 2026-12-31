use crate::{
    core::config::Settings,
    domain::{
        storage::{ClientStorage, ClientStorageSpec, StorageSource, StorageVolume},
        Client,
    },
};

fn target_iqn(settings: &Settings, client_name: &str, persisted: Option<&str>) -> String {
    persisted
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "{}:client.{}",
                settings.iscsi.target_prefix,
                client_name.trim().to_lowercase()
            )
        })
}

pub async fn storage_spec_for_values(
    config: &crate::config::RuntimeConfig,
    settings: &Settings,
    client_id: impl Into<String>,
    client_name: &str,
    master: &str,
    snapshot: Option<&str>,
    use_game_disk: bool,
) -> Result<ClientStorageSpec, String> {
    let client_name = client_name.trim();
    if client_name.is_empty() {
        return Err("Client name cannot be empty".to_string());
    }
    if master.trim().is_empty() {
        return Err("Master image cannot be empty".to_string());
    }

    let backstore = format!("block_{}", client_name.to_lowercase());
    let target_iqn = format!(
        "{}:client.{}",
        settings.iscsi.target_prefix,
        client_name.to_lowercase()
    );

    let (source, dataset) = match snapshot.map(str::trim).filter(|value| !value.is_empty()) {
        Some(snapshot) => (
            StorageSource::Snapshot(snapshot.to_string()),
            crate::infrastructure::zfs::legacy::get_writeback_or_default_dataset_async(
                config,
                client_name,
            )
            .await,
        ),
        None => {
            crate::validation::validate_managed_dataset(
                master,
                &crate::config::get_zpool_name(config),
            )
            .map_err(|error| format!("Invalid master dataset: {error}"))?;
            (
                StorageSource::ExistingVolume(master.to_string()),
                master.to_string(),
            )
        }
    };

    Ok(ClientStorageSpec {
        installer_iso: None,
        client_id: client_id.into(),
        client_name: client_name.to_string(),
        source,
        dataset,
        backstore,
        target_iqn,
        lun: 0,
        use_game_disk,
        game_disks: Vec::new(),
        chap: None,
    })
}

/// The disk a snapshot-backed client really boots from.
///
/// Saving a Super session can move a client to a disk that is not named after
/// it, so the recorded disk wins; the name-derived one is only a fallback for
/// records that never stored a disk.
fn recorded_dataset(pool: &str, client: &Client) -> Result<Option<String>, String> {
    let Some(dataset) = client
        .writeback
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    crate::validation::validate_managed_dataset(dataset, pool)
        .map_err(|error| format!("Invalid recorded client disk: {error}"))?;
    if dataset == client.master.trim() {
        return Err("The recorded client disk is its master image".to_string());
    }
    Ok(Some(dataset.to_string()))
}

/// Rebuild a client's storage from its record, for operations that act on the
/// storage it already has (such as deletion).
pub async fn storage_from_client(
    config: &crate::config::RuntimeConfig,
    settings: &Settings,
    client: &Client,
) -> Result<ClientStorage, String> {
    let mut spec = storage_spec_for_values(
        config,
        settings,
        client.id.to_string(),
        &client.name,
        &client.master,
        client.snapshot.as_deref(),
        client.use_game_disk,
    )
    .await?;

    if spec.owns_dataset() {
        if let Some(dataset) = recorded_dataset(&crate::config::get_zpool_name(config), client)? {
            spec.dataset = dataset;
        }
    }
    spec.target_iqn = target_iqn(settings, &client.name, client.target_iqn.as_deref());

    Ok(ClientStorage {
        client_id: spec.client_id.clone(),
        source: spec.source.clone(),
        volume: StorageVolume::new(
            spec.dataset.clone(),
            spec.block_device(),
            spec.backstore.clone(),
            spec.target_iqn.clone(),
            spec.lun,
        ),
        use_game_disk: spec.use_game_disk,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(master: &str, snapshot: Option<&str>, writeback: Option<&str>) -> Client {
        let mut client = Client::create(crate::domain::client::CreateClient {
            name: "PC001".into(),
            mac: "02:00:00:00:00:01".into(),
            ip: "192.0.2.10".into(),
            master: master.into(),
            snapshot: snapshot.map(Into::into),
            enabled: None,
            block_store: None,
            block_device: None,
            target_iqn: None,
            pxe_mode: Default::default(),
            keep_writeback: true,
            use_game_disk: false,
            game_disks: Vec::new(),
            chap_enabled: false,
            installer_media_id: None,
        })
        .unwrap();
        client.writeback = writeback.map(Into::into);
        client
    }

    async fn map(client: &Client) -> Result<ClientStorage, String> {
        storage_from_client(
            &crate::config::RuntimeConfig::default(),
            &Settings::default(),
            client,
        )
        .await
    }

    fn pool() -> String {
        crate::config::get_zpool_name(&crate::config::RuntimeConfig::default())
    }

    #[tokio::test]
    async fn the_recorded_disk_wins_over_the_disk_named_after_the_client() {
        let master = format!("{}/images/win", pool());
        let snapshot = format!("{master}@release");
        let disk = format!("{}/clients/release-writeback-abc", pool());

        let storage = map(&client(&master, Some(&snapshot), Some(&disk)))
            .await
            .unwrap();
        assert_eq!(storage.dataset(), disk);
        assert_eq!(
            storage.volume.block_device,
            std::path::PathBuf::from(format!("/dev/zvol/{disk}"))
        );

        let unrecorded = map(&client(&master, Some(&snapshot), None)).await.unwrap();
        assert!(unrecorded.dataset().ends_with("/PC001-disk"));
    }

    #[tokio::test]
    async fn a_recorded_disk_that_is_not_a_client_disk_is_refused() {
        let master = format!("{}/images/win", pool());
        let snapshot = format!("{master}@release");

        for disk in [master.as_str(), "elsewhere/PC001-disk"] {
            assert!(map(&client(&master, Some(&snapshot), Some(disk)))
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn a_client_on_the_image_itself_never_owns_its_recorded_disk() {
        let master = format!("{}/images/win", pool());
        let disk = format!("{}/clients/PC001-disk", pool());

        let storage = map(&client(&master, None, Some(&disk))).await.unwrap();
        assert_eq!(storage.dataset(), master);
        assert!(!storage.owns_dataset());
    }
}
