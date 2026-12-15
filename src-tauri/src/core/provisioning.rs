use crate::config::get_config;
use crate::domain::provisioning::TargetIqn;

fn configured_target_prefix(config: &crate::config::RuntimeConfig) -> String {
    let settings = get_config(config).settings;

    settings
        .get("iscsi")
        .and_then(|iscsi| iscsi.get("target_prefix"))
        .and_then(|value| value.as_str())
        .or_else(|| {
            settings
                .get("iscsi_target_prefix")
                .and_then(|value| value.as_str())
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("iqn.2024-01.com.diskless")
        .to_string()
}

/// Storage resources calculated for a diskless client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientStoragePaths {
    /// ZFS dataset used for the client's boot/writeback volume.
    pub dataset: String,

    /// iSCSI Qualified Name assigned to the client.
    pub target_iqn: String,

    /// LIO/targetcli backstore owned by the client.
    pub backstore: String,
}

impl ClientStoragePaths {
    /// Derive the iSCSI names without querying live ZFS state.
    ///
    /// The dataset is left empty; storage provisioning resolves it.
    pub fn for_client(config: &crate::config::RuntimeConfig, client_id: &str) -> Self {
        let target_iqn = TargetIqn::for_client_name(&configured_target_prefix(config), client_id);

        Self {
            dataset: String::new(),
            target_iqn: target_iqn.as_str().to_string(),
            backstore: format!("block_{}", client_id.to_lowercase()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ClientStoragePaths;
    use crate::config::RuntimeConfig;

    #[test]
    fn client_storage_paths_build_expected_target_iqn() {
        let paths = ClientStoragePaths::for_client(&RuntimeConfig::default(), "client_1");

        assert_eq!(paths.target_iqn, "iqn.2024-01.com.diskless:client.client_1");
        assert!(paths.dataset.is_empty());
    }

    #[test]
    fn client_storage_paths_build_expected_backstore() {
        let paths = ClientStoragePaths::for_client(&RuntimeConfig::default(), "CLIENT_1");

        assert_eq!(paths.backstore, "block_client_1");
    }
}
