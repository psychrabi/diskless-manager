use crate::{
    domain::storage::{
        ClientStorage, ClientStorageSpec, StorageReconcileResult, StorageSource, StorageState,
        StorageVolume,
    },
    infrastructure::{
        image::ImageBackend,
        iscsi::{
            ChapCredentials, IscsiLunSpec, IscsiProvisionResult, IscsiProvisioner, IscsiTargetSpec,
        },
    },
};
use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::sync::Arc;

mod offline_assignment;
pub use offline_assignment::OfflineAssignment;
mod offline_replacement;
pub use offline_replacement::OfflineReplacement;
mod offline_deletion;
pub use offline_deletion::OfflineDeletion;
pub use offline_deletion::{DeletionSafety, OwnedGameClone};
mod saved_changes;
pub use saved_changes::CloneBaseline;

/// Application-level storage orchestration.
///
/// `StorageService` knows what needs to happen for a diskless client,
/// but does not know how ZFS or targetcli implement the operation.
///
/// Infrastructure dependencies are injected through the constructor:
///
/// ```text
/// StorageService
///     │
///     ├── ImageBackend
///     │      └── ZfsImageBackend
///     │
///     └── IscsiProvisioner
///            └── TargetCliProvisioner
/// ```
#[derive(Clone)]
pub struct StorageService {
    config: crate::config::RuntimeConfig,
    image_backend: Arc<dyn ImageBackend>,
    iscsi: Arc<dyn IscsiProvisioner>,
    #[cfg(test)]
    test_game_masters: Option<Vec<GameMaster>>,
    #[cfg(test)]
    test_game_clones: Option<Arc<std::sync::Mutex<Vec<GameCloneRecord>>>>,
    /// In-memory ZFS user properties, keyed by `(dataset, property)`.
    #[cfg(test)]
    test_props: Arc<std::sync::Mutex<std::collections::HashMap<(String, String), String>>>,
}

/// A game "master" volume: an administrator-managed ZVOL holding game
/// installs that per-client writable clones are created from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameMaster {
    /// Full dataset name, e.g. `diskless/games/steam-games`.
    pub dataset: String,
    /// ZFS `org.diskless:type` value (`game` or `game_disk`).
    pub disk_type: String,
    /// Volume size in bytes, when reported by `zfs list`.
    pub size_bytes: Option<u64>,
}

/// A persisted per-client game clone discovered on the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameCloneRecord {
    /// Master dataset recorded at clone time.
    pub master_dataset: String,
    /// Owning client id (`org.diskless:client`).
    pub client_id: String,
    /// Full clone dataset.
    pub clone_dataset: String,
    /// The clone is the working copy of an open game-disk update session.
    pub update_session: bool,
}

/// A published version of a game disk that client clones are created from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GameVersion {
    /// Snapshot clones are created from, e.g. `pool/games/steam-gv-170@diskless-game-base`.
    pub snapshot: String,
    pub label: String,
    /// Creation time in seconds since the Unix epoch, when known.
    pub created: Option<i64>,
    pub current: bool,
}

/// Whether `snapshot` is a version of game master `master`: its original
/// base snapshot or the base snapshot of one of its saved version datasets.
pub fn is_game_version_snapshot(master: &str, snapshot: &str) -> bool {
    let Some((dataset, name)) = snapshot.split_once('@') else {
        return false;
    };
    if name != StorageService::GAME_BASE_SNAPSHOT {
        return false;
    }
    dataset == master
        || dataset
            .strip_prefix(master)
            .and_then(|rest| rest.strip_prefix(StorageService::GAME_VERSION_INFIX))
            .is_some_and(|stamp| !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit()))
}

/// Milliseconds since `stage` was last sampled, resetting the sample point.
fn stage_ms(stage: &mut std::time::Instant) -> u128 {
    let ms = stage.elapsed().as_millis();
    *stage = std::time::Instant::now();
    ms
}

/// Make a client id safe for use in ZFS dataset and backstore names.
fn sanitize_client_id(client_id: &str) -> String {
    let sanitized: String = client_id
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if matches!(c, 'a'..='z' | '0'..='9' | '-' | '_' | '.' | ':') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "client".to_string()
    } else {
        sanitized
    }
}

/// Deterministic per-client clone dataset for a game master.
///
/// `("client-01", "diskless/games/steam")` becomes
/// `"diskless/games/client-01-steam-games"`. A master basename that
/// already ends in `-games` (the on-disk naming for created masters)
/// is stripped first so the suffix is never doubled.
/// Backstore names an installation session creates for its target
/// (`iqn…:install.<short>`): the writable draft LUN and the read-only media
/// LUN. Used to remove backstores whose target was already deleted.
fn session_owned_backstores(target_iqn: &str) -> Vec<String> {
    match target_iqn.rsplit_once(":install.") {
        Some((_, short)) if !short.is_empty() => {
            vec![format!("install_{short}"), format!("install_media_{short}")]
        }
        _ => Vec::new(),
    }
}

pub fn game_clone_dataset(client_id: &str, master: &str) -> String {
    let parent = master.rfind('/').map(|index| &master[..index]);
    let mut base = master.rsplit('/').next().unwrap_or(master);
    base = base.strip_suffix("-games").unwrap_or(base);
    let client = sanitize_client_id(client_id);
    match parent {
        Some(parent) if !parent.is_empty() => {
            format!("{parent}/{client}-{base}-games")
        }
        _ => format!("{client}-{base}-games"),
    }
}

/// Resolve the effective game masters for a client.
///
/// An explicit non-empty stored selection wins (intersected with
/// discovered masters so deleted masters drop out). An empty stored
/// selection combined with the master switch resolves to all
/// discovered masters; a cleared switch resolves to none. Output is
/// sorted so LUN numbering is stable.
pub fn resolve_game_selection(
    use_game_disk: bool,
    stored: &[String],
    discovered: &[String],
) -> Vec<String> {
    let mut selected: Vec<String> = if stored.is_empty() {
        if !use_game_disk {
            return Vec::new();
        }
        discovered.to_vec()
    } else {
        stored
            .iter()
            .filter(|master| discovered.contains(master))
            .cloned()
            .collect()
    };
    selected.sort();
    selected.dedup();
    selected
}

/// Parse `zfs list -H -p -o name,volsize,org.diskless:type` output into
/// game masters.
///
/// Only volumes tagged `game` or `game_disk` qualify. Untagged volumes are
/// never masters, even under a `games` parent: per-client clones live there
/// too, and an untagged clone offered as a master would be cloned onto other
/// clients. Tag a legacy master with `zfs set org.diskless:type=game`.
fn parse_game_masters(output: &str) -> Vec<GameMaster> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let dataset = fields.next()?.trim();
            let size = fields.next().map(str::trim).unwrap_or_default();
            let disk_type = fields.next().map(str::trim).unwrap_or_default();
            if dataset.is_empty() {
                return None;
            }
            if !matches!(disk_type, "game" | "game_disk") {
                return None;
            }
            Some(GameMaster {
                dataset: dataset.to_string(),
                disk_type: disk_type.to_string(),
                size_bytes: size.parse::<u64>().ok(),
            })
        })
        .collect()
}

impl StorageService {
    pub fn new(image_backend: Arc<dyn ImageBackend>, iscsi: Arc<dyn IscsiProvisioner>) -> Self {
        Self::with_config(
            image_backend,
            iscsi,
            crate::config::RuntimeConfig::default(),
        )
    }

    pub fn with_config(
        image_backend: Arc<dyn ImageBackend>,
        iscsi: Arc<dyn IscsiProvisioner>,
        config: crate::config::RuntimeConfig,
    ) -> Self {
        Self {
            config,
            image_backend,
            iscsi,
            #[cfg(test)]
            test_game_masters: None,
            #[cfg(test)]
            test_game_clones: None,
            #[cfg(test)]
            test_props: Arc::default(),
        }
    }

    #[cfg(test)]
    pub fn with_test_game_masters(mut self, masters: Vec<GameMaster>) -> Self {
        self.test_game_masters = Some(masters);
        self.test_game_clones = Some(Arc::new(std::sync::Mutex::new(Vec::new())));
        self
    }

    /// Return a shared handle to the startup-selected iSCSI provisioner.
    pub fn iscsi_provisioner(&self) -> Arc<dyn IscsiProvisioner> {
        Arc::clone(&self.iscsi)
    }

    pub fn validate_unmounted(&self, dataset: &str) -> Result<()> {
        self.image_backend
            .validate_unmounted(dataset)
            .with_context(|| format!("storage volume '{dataset}' must be unmounted"))
    }

    pub(crate) fn verify_windows_super_candidate(&self, dataset: &str) -> Result<()> {
        crate::infrastructure::pxe::windows_super_candidate::verify_super_candidate(
            self.image_backend.as_ref(),
            dataset,
        )
    }

    pub fn clone_origin(&self, dataset: &str) -> Result<Option<String>> {
        self.image_backend.clone_origin(dataset)
    }

    /// Presence check for a dataset. Query failures stay errors so callers
    /// never read unknown storage state as "absent".
    pub fn volume_exists(&self, dataset: &str) -> Result<bool> {
        self.image_backend
            .exists(dataset)
            .with_context(|| format!("failed to inspect storage volume '{dataset}'"))
    }

    /// Batched presence check; unknown state fails the whole query.
    pub fn check_volume_presence(&self, datasets: &[String]) -> Result<Vec<bool>> {
        self.image_backend
            .check_presence(datasets)
            .context("failed to inspect storage volumes")
    }

    /// ZFS snapshot on a game master that per-client clones are created from.
    ///
    /// Created on demand when the first client clone is provisioned. ZFS
    /// refuses to destroy a snapshot with dependent clones, which protects
    /// the base while clones exist.
    pub const GAME_BASE_SNAPSHOT: &'static str = "diskless-game-base";

    /// ZFS property value tagging a per-client game clone.
    pub const GAME_CLONE_TYPE: &'static str = "client_game";

    /// ZFS property value tagging a saved game-disk version dataset.
    pub const GAME_VERSION_TYPE: &'static str = "game_version";

    /// Separates a master's name from the timestamp of a version dataset:
    /// `pool/games/steam-games-gv-1700000000`.
    pub const GAME_VERSION_INFIX: &'static str = "-gv-";

    /// Master property naming the version snapshot new clones are created
    /// from. Absent means the original base snapshot.
    const GAME_CURRENT_PROP: &'static str = "org.diskless:game-current";
    /// Clone property marking the working copy of an open update session.
    const GAME_UPDATE_PROP: &'static str = "org.diskless:game-update";
    /// `<guid>:<written>` of a clone before any client could reach it.
    const GAME_BASELINE_PROP: &'static str = "org.diskless:fresh";
    const GAME_LABEL_PROP: &'static str = "org.diskless:label";

    fn zfs_set_props(&self, dataset: &str, properties: &[(&str, &str)]) -> Result<()> {
        #[cfg(test)]
        {
            let mut props = self
                .test_props
                .lock()
                .map_err(|_| anyhow::anyhow!("test property lock poisoned"))?;
            for (name, value) in properties {
                props.insert((dataset.to_string(), name.to_string()), value.to_string());
            }
            Ok(())
        }
        #[cfg(not(test))]
        {
            // The image backend has no generic property setter; tag datasets
            // the same way the dataset API tags masters (sudo -n zfs set).
            let assignments: Vec<String> = properties
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect();
            let output = std::process::Command::new("sudo")
                .args(["-n", "zfs", "set"])
                .args(&assignments)
                .arg(dataset)
                .output()
                .with_context(|| format!("failed to set properties on '{dataset}'"))?;
            if !output.status.success() {
                bail!(
                    "failed to set properties on '{dataset}' ({}): {}",
                    assignments.join(", "),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(())
        }
    }

    /// Read a ZFS user property; unset (`-`) is `None`.
    fn zfs_get_prop(&self, dataset: &str, property: &str) -> Result<Option<String>> {
        #[cfg(test)]
        {
            Ok(self
                .test_props
                .lock()
                .map_err(|_| anyhow::anyhow!("test property lock poisoned"))?
                .get(&(dataset.to_string(), property.to_string()))
                .cloned())
        }
        #[cfg(not(test))]
        {
            use crate::infrastructure::command::run_command_output_no_sudo;
            let output =
                run_command_output_no_sudo(["zfs", "get", "-H", "-o", "value", property, dataset])
                    .map_err(|error| {
                        anyhow::anyhow!("failed to read '{property}' of '{dataset}': {error}")
                    })?;
            let value = output.trim();
            Ok((!value.is_empty() && value != "-").then(|| value.to_string()))
        }
    }

    /// The version snapshot new clones of `master` are created from.
    ///
    /// A master that never published a version uses its original base
    /// snapshot, created on demand. A recorded version that is not a version
    /// of this master is an error rather than a silent fallback.
    pub fn current_game_snapshot(&self, master: &str) -> Result<String> {
        match self.zfs_get_prop(master, Self::GAME_CURRENT_PROP)? {
            Some(snapshot) => {
                anyhow::ensure!(
                    is_game_version_snapshot(master, &snapshot),
                    "game disk '{master}' records an invalid current version '{snapshot}'"
                );
                Ok(snapshot)
            }
            None => self.ensure_game_base_snapshot(master),
        }
    }

    fn open_game_update(&self, master: &str) -> Result<Option<GameCloneRecord>> {
        Ok(self
            .list_game_clones()?
            .into_iter()
            .find(|record| record.update_session && record.master_dataset == master))
    }

    /// Whether `client_id` owns the working copy of an open update session.
    pub fn client_has_game_update(&self, client_id: &str) -> Result<bool> {
        Ok(self
            .list_game_clones()?
            .iter()
            .any(|record| record.update_session && record.client_id == client_id))
    }

    /// Detach a client's game LUN for `master` so its clone can be replaced.
    fn detach_game_lun(
        &self,
        client_id: &str,
        target_iqn: Option<&str>,
        master: &str,
    ) -> Result<()> {
        let Some(target_iqn) = target_iqn.filter(|iqn| !iqn.trim().is_empty()) else {
            return Ok(());
        };
        if !self.iscsi.target_exists(target_iqn)? {
            return Ok(());
        }
        let backstore = Self::game_backstore_name(client_id, master);
        if self
            .iscsi
            .list_target_backstores(target_iqn)?
            .contains(&backstore)
        {
            self.iscsi
                .remove_target_with_backstores(target_iqn, &[backstore])
                .with_context(|| format!("failed to detach game LUN from '{target_iqn}'"))?;
        }
        Ok(())
    }

    fn set_update_session(&self, clone: &str, open: bool) -> Result<()> {
        self.zfs_set_props(
            clone,
            &[(Self::GAME_UPDATE_PROP, if open { "on" } else { "off" })],
        )?;
        #[cfg(test)]
        if let Some(records) = &self.test_game_clones {
            for record in records
                .lock()
                .map_err(|_| anyhow::anyhow!("test clone registry lock poisoned"))?
                .iter_mut()
                .filter(|record| record.clone_dataset == clone)
            {
                record.update_session = open;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn forget_test_clone(&self, clone: &str) {
        if let Some(records) = &self.test_game_clones {
            records
                .lock()
                .expect("test clone registry lock")
                .retain(|record| record.clone_dataset != clone);
        }
    }

    /// Open an update session: `client_id` gets a fresh writable copy of the
    /// current version that survives its reboots until Save or Discard.
    ///
    /// The caller holds the client's mutation lock and has confirmed the
    /// client has no active iSCSI session. The LUN is attached again by the
    /// client's next boot.
    pub fn start_game_update(
        &self,
        client_id: &str,
        target_iqn: Option<&str>,
        master: &str,
    ) -> Result<()> {
        if let Some(open) = self.open_game_update(master)? {
            bail!(
                "game disk '{master}' already has an update session on client '{}'",
                open.client_id
            );
        }
        let clone = game_clone_dataset(client_id, master);
        self.detach_game_lun(client_id, target_iqn, master)?;
        if self.image_backend.exists(&clone)? {
            // Whatever the client changed in ordinary use is not part of the
            // version being built.
            self.image_backend.destroy(&clone)?;
            #[cfg(test)]
            self.forget_test_clone(&clone);
        }
        self.ensure_game_clone(client_id, master)?;
        self.set_update_session(&clone, true)
    }

    /// Publish the open update session as the new current version.
    ///
    /// The working copy is renamed into a version dataset, so nothing is
    /// copied. If a step after the rename fails, the version still exists
    /// and can be made current with [`Self::activate_game_version`].
    pub fn save_game_update(
        &self,
        target_iqn: Option<&str>,
        master: &str,
        label: &str,
        timestamp: i64,
    ) -> Result<String> {
        let open = self
            .open_game_update(master)?
            .with_context(|| format!("game disk '{master}' has no open update session"))?;
        let version = format!("{master}{}{timestamp}", Self::GAME_VERSION_INFIX);
        anyhow::ensure!(
            !self.image_backend.exists(&version)?,
            "game version '{version}' already exists"
        );
        self.detach_game_lun(&open.client_id, target_iqn, master)?;
        self.image_backend
            .rename(&open.clone_dataset, &version)
            .with_context(|| format!("failed to publish update of game disk '{master}'"))?;
        #[cfg(test)]
        self.forget_test_clone(&open.clone_dataset);
        self.zfs_set_props(
            &version,
            &[
                ("org.diskless:type", Self::GAME_VERSION_TYPE),
                ("org.diskless:master", master),
                (Self::GAME_UPDATE_PROP, "off"),
                (Self::GAME_LABEL_PROP, label),
            ],
        )?;
        self.image_backend
            .create_snapshot(&version, Self::GAME_BASE_SNAPSHOT)?;
        let snapshot = format!("{version}@{}", Self::GAME_BASE_SNAPSHOT);
        self.zfs_set_props(master, &[(Self::GAME_CURRENT_PROP, &snapshot)])?;
        Ok(snapshot)
    }

    /// Throw away the open update session's working copy.
    pub fn discard_game_update(&self, target_iqn: Option<&str>, master: &str) -> Result<()> {
        let open = self
            .open_game_update(master)?
            .with_context(|| format!("game disk '{master}' has no open update session"))?;
        self.detach_game_lun(&open.client_id, target_iqn, master)?;
        self.image_backend.destroy(&open.clone_dataset)?;
        #[cfg(test)]
        self.forget_test_clone(&open.clone_dataset);
        Ok(())
    }

    /// Every version of `master`, oldest first, starting with the original.
    pub fn list_game_versions(&self, master: &str) -> Result<Vec<GameVersion>> {
        let current = self.current_game_snapshot(master)?;
        let mut versions = vec![(
            format!("{master}@{}", Self::GAME_BASE_SNAPSHOT),
            "Original".to_string(),
            None,
        )];
        #[cfg(test)]
        {
            let props = self
                .test_props
                .lock()
                .map_err(|_| anyhow::anyhow!("test property lock poisoned"))?;
            let mut saved: Vec<_> = props
                .iter()
                .filter(|((_, name), value)| name == "org.diskless:master" && *value == master)
                .map(|((dataset, _), _)| dataset.clone())
                .collect();
            saved.sort();
            for dataset in saved {
                let label = props
                    .get(&(dataset.clone(), Self::GAME_LABEL_PROP.to_string()))
                    .cloned()
                    .unwrap_or_default();
                versions.push((
                    format!("{dataset}@{}", Self::GAME_BASE_SNAPSHOT),
                    label,
                    None,
                ));
            }
        }
        #[cfg(not(test))]
        {
            use crate::infrastructure::command::run_command_output_no_sudo;
            let pool = crate::config::get_zpool_name(&self.config);
            let output = run_command_output_no_sudo([
                "zfs",
                "list",
                "-H",
                "-p",
                "-t",
                "volume",
                "-s",
                "creation",
                "-o",
                "name,org.diskless:type,org.diskless:master,creation,org.diskless:label",
                "-r",
                &pool,
            ])
            .map_err(|error| anyhow::anyhow!("failed to list game versions: {error}"))?;
            for line in output.lines() {
                let fields: Vec<&str> = line.split('\t').map(str::trim).collect();
                let [dataset, disk_type, owner, created, label] = fields[..] else {
                    continue;
                };
                if disk_type != Self::GAME_VERSION_TYPE || owner != master {
                    continue;
                }
                let label = if label == "-" { "" } else { label };
                versions.push((
                    format!("{dataset}@{}", Self::GAME_BASE_SNAPSHOT),
                    label.to_string(),
                    created.parse().ok(),
                ));
            }
        }
        Ok(versions
            .into_iter()
            .filter(|(snapshot, _, _)| is_game_version_snapshot(master, snapshot))
            .map(|(snapshot, label, created)| GameVersion {
                current: snapshot == current,
                snapshot,
                label,
                created,
            })
            .collect())
    }

    /// Make an existing version the one new client clones are created from.
    pub fn activate_game_version(&self, master: &str, snapshot: &str) -> Result<()> {
        anyhow::ensure!(
            self.list_game_versions(master)?
                .iter()
                .any(|version| version.snapshot == snapshot),
            "'{snapshot}' is not a version of game disk '{master}'"
        );
        self.zfs_set_props(master, &[(Self::GAME_CURRENT_PROP, snapshot)])
    }

    /// Destroy a client's game clones that were created from an older
    /// version, so provisioning recreates them from the current one.
    ///
    /// Only for a client that discards its changes and has no active iSCSI
    /// session. The working copy of an update session is never touched.
    pub fn refresh_stale_game_clones(
        &self,
        client_id: &str,
        target_iqn: Option<&str>,
        masters: &[String],
    ) -> Result<()> {
        let owned = self.list_game_clones()?;
        for master in masters {
            let clone = game_clone_dataset(client_id, master);
            let Some(record) = owned.iter().find(|record| {
                record.client_id == client_id
                    && record.master_dataset == *master
                    && record.clone_dataset == clone
            }) else {
                continue;
            };
            if record.update_session || !self.image_backend.exists(&clone)? {
                continue;
            }
            let current = self.current_game_snapshot(master)?;
            if self.image_backend.clone_origin(&clone)?.as_deref() == Some(current.as_str()) {
                continue;
            }
            tracing::info!(client_id, clone = %clone, version = %current, "replacing game clone from an older version");
            self.detach_game_lun(client_id, target_iqn, master)?;
            self.image_backend.destroy(&clone)?;
            #[cfg(test)]
            self.forget_test_clone(&clone);
        }
        Ok(())
    }

    /// Discover all ZFS game-master volumes.
    ///
    /// Only volumes tagged `game`/`game_disk` are masters; see
    /// [`parse_game_masters`].
    pub fn discover_game_masters(&self) -> Result<Vec<GameMaster>> {
        #[cfg(test)]
        if let Some(masters) = &self.test_game_masters {
            return Ok(masters.clone());
        }
        use crate::config::get_zpool_name;
        use crate::infrastructure::command::run_command_output_no_sudo;

        let zpool = get_zpool_name(&self.config);
        let output = run_command_output_no_sudo([
            "zfs",
            "list",
            "-H",
            "-p",
            "-t",
            "volume",
            "-o",
            "name,volsize,org.diskless:type",
            "-r",
            &zpool,
        ])
        .map_err(|error| anyhow::anyhow!("failed to list ZFS game disks: {}", error))?;

        Ok(parse_game_masters(&output))
    }

    /// List every per-client game clone on the pool with its owner.
    pub fn list_game_clones(&self) -> Result<Vec<GameCloneRecord>> {
        #[cfg(test)]
        if let Some(records) = &self.test_game_clones {
            return Ok(records
                .lock()
                .map_err(|_| anyhow::anyhow!("test clone registry lock poisoned"))?
                .clone());
        }
        use crate::config::get_zpool_name;
        use crate::infrastructure::command::run_command_output_no_sudo;

        let zpool = get_zpool_name(&self.config);
        let output = run_command_output_no_sudo([
            "zfs",
            "list",
            "-H",
            "-t",
            "volume",
            "-o",
            "name,org.diskless:type,org.diskless:client,org.diskless:master,org.diskless:game-update",
            "-r",
            &zpool,
        ])
        .map_err(|error| anyhow::anyhow!("failed to list ZFS game clones: {}", error))?;

        Ok(output
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                let dataset = fields.next()?.trim();
                let disk_type = fields.next().map(str::trim).unwrap_or_default();
                let client = fields.next().map(str::trim).unwrap_or_default();
                let master = fields.next().map(str::trim).unwrap_or_default();
                let update = fields.next().map(str::trim).unwrap_or_default();
                if dataset.is_empty()
                    || disk_type != Self::GAME_CLONE_TYPE
                    || client.is_empty()
                    || client == "-"
                    || master.is_empty()
                    || master == "-"
                {
                    return None;
                }
                Some(GameCloneRecord {
                    master_dataset: master.to_string(),
                    client_id: client.to_string(),
                    clone_dataset: dataset.to_string(),
                    update_session: update == "on",
                })
            })
            .collect())
    }

    /// Stable LIO backstore name for a client's clone of a master.
    pub fn game_backstore_name(client_id: &str, master: &str) -> String {
        let base = master
            .rsplit('/')
            .next()
            .unwrap_or(master)
            .strip_suffix("-games")
            .unwrap_or_else(|| master.rsplit('/').next().unwrap_or(master));
        let sanitize = |value: &str| {
            value
                .chars()
                .map(|c| {
                    if matches!(c, 'A'..='Z' | 'a'..='z' | '0'..='9' | '_') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        };
        format!(
            "game_{}_{}",
            sanitize(&sanitize_client_id(client_id)),
            sanitize(base)
        )
    }

    /// Build the desired writable game LUN specs for resolved masters.
    ///
    /// LUN numbering follows the sorted master order so it is stable
    /// across provisions.
    pub fn build_game_luns(client_id: &str, masters: &[String]) -> Vec<IscsiLunSpec> {
        let mut sorted = masters.to_vec();
        sorted.sort();
        sorted
            .iter()
            .enumerate()
            .map(|(index, master)| {
                let clone = game_clone_dataset(client_id, master);
                IscsiLunSpec::new(
                    (index + 1) as u32,
                    Self::game_backstore_name(client_id, master),
                    format!("/dev/zvol/{clone}"),
                )
            })
            .collect()
    }

    /// Build the temporary Super target: writable working image at LUN 0 and,
    /// for verification-only sessions, a read-only installer ISO at LUN 2.
    /// Game disks are omitted while the session owns the client target.
    pub fn build_super_session_iscsi_spec(
        spec: &ClientStorageSpec,
        installer_iso: Option<PathBuf>,
    ) -> Result<IscsiTargetSpec> {
        let mut luns = vec![IscsiLunSpec::new(0, &spec.backstore, spec.block_device())];
        if let Some(installer_iso) = installer_iso {
            luns.push(IscsiLunSpec::readonly_file(
                2,
                format!("installer_{}", sanitize_client_id(&spec.client_id)),
                installer_iso,
            ));
        }
        let mut target = IscsiTargetSpec::with_luns(&spec.target_iqn, luns)?;
        target.initiator_iqn = Some(spec.initiator_iqn());
        target.chap = spec.chap.clone();
        Ok(target)
    }

    pub fn super_session_working_backstore(working_clone: &str) -> String {
        let working_name = working_clone.rsplit('/').next().unwrap_or(working_clone);
        format!("super_{working_name}")
    }

    pub fn super_session_backstores(
        client_id: &str,
        working_clone: &str,
        include_installer: bool,
    ) -> Vec<String> {
        let mut backstores = vec![Self::super_session_working_backstore(working_clone)];
        if include_installer {
            backstores.push(format!("installer_{}", sanitize_client_id(client_id)));
        }
        backstores
    }

    pub fn verify_super_session_target(&self, desired: &IscsiTargetSpec) -> Result<()> {
        self.iscsi.verify_named_file_lun_mappings(desired)?;
        let actual = self.iscsi.list_target_luns(&desired.target_iqn)?;
        anyhow::ensure!(
            actual.len() == desired.luns.len()
                && desired.luns.iter().all(|expected| {
                    actual
                        .iter()
                        .any(|lun| lun.lun == expected.lun && lun.backstore == expected.backstore)
                }),
            "Super-session target must expose exactly the expected LUNs"
        );
        anyhow::ensure!(
            self.iscsi.inspect_target(desired)?.is_ready(),
            "Super-session target is incomplete"
        );
        Ok(())
    }

    pub fn create_owned_session_target(&self, desired: &IscsiTargetSpec) -> Result<()> {
        anyhow::ensure!(
            !self.iscsi.target_exists(&desired.target_iqn)?,
            "session target already exists"
        );
        self.iscsi
            .create_target_transaction(desired)
            .context("failed to create owned session target")?;
        self.iscsi.verify_named_file_lun_mappings(desired)?;
        let verification = (|| -> Result<()> {
            let actual = self.iscsi.list_target_luns(&desired.target_iqn)?;
            anyhow::ensure!(
                actual.len() == desired.luns.len()
                    && desired.luns.iter().all(|expected| actual
                        .iter()
                        .any(|lun| lun.lun == expected.lun && lun.backstore == expected.backstore)),
                "session target does not expose exactly the requested LUNs"
            );
            anyhow::ensure!(
                self.iscsi.inspect_target(desired)?.is_ready(),
                "session target is incomplete"
            );
            Ok(())
        })();
        verification?;
        Ok(())
    }

    pub fn verify_owned_session_target(&self, desired: &IscsiTargetSpec) -> Result<()> {
        self.iscsi.verify_named_file_lun_mappings(desired)?;
        let actual = self.iscsi.list_target_luns(&desired.target_iqn)?;
        anyhow::ensure!(
            actual.len() == desired.luns.len()
                && desired.luns.iter().all(|expected| actual
                    .iter()
                    .any(|lun| lun.lun == expected.lun && lun.backstore == expected.backstore)),
            "session target does not expose exactly the expected LUNs"
        );
        anyhow::ensure!(
            self.iscsi.inspect_target(desired)?.is_ready(),
            "session target is incomplete"
        );
        Ok(())
    }

    pub fn session_target_exists(&self, target_iqn: &str) -> Result<bool> {
        self.iscsi.target_exists(target_iqn)
    }

    /// Remove a session-owned target together with the LUN backstores created
    /// for it. A leftover backstore holds the session's zvol open, so its draft
    /// image could never be destroyed afterwards (ZFS reports "dataset is
    /// busy"). Backstore names are derived from the session IQN because a
    /// previous partial cleanup can leave them without their target.
    pub fn remove_owned_session_target(&self, target_iqn: &str) -> Result<()> {
        anyhow::ensure!(
            !crate::infrastructure::iscsi::target_has_active_sessions(target_iqn)?,
            "session target still has active initiators"
        );
        let exists = self.iscsi.target_exists(target_iqn)?;
        let mut backstores = self.iscsi.list_target_backstores(target_iqn)?;
        if !exists {
            backstores.extend(session_owned_backstores(target_iqn));
            backstores.sort_unstable();
            backstores.dedup();
        }
        if !backstores.is_empty() {
            self.iscsi
                .remove_target_with_backstores(target_iqn, &backstores)
                .context("failed to remove session-owned LUN backstores")?;
        }
        if exists {
            self.iscsi
                .remove_target(target_iqn)
                .context("failed to remove session-owned target")?;
        }
        Ok(())
    }

    /// Replace the client's current target with an isolated Super-session target.
    /// The old target object is removed while its normal and game backstores remain owned by the client.
    pub fn create_super_session_target(
        &self,
        spec: &ClientStorageSpec,
        installer_iso: Option<PathBuf>,
    ) -> Result<()> {
        self.image_backend
            .validate_unmounted(&spec.dataset)
            .context("Super working image must be unmounted before export")?;
        self.iscsi
            .remove_target(&spec.target_iqn)
            .context("failed to remove the prior client target")?;
        let target = Self::build_super_session_iscsi_spec(spec, installer_iso)?;
        self.iscsi
            .create_target_transaction(&target)
            .context("failed to create the Super-session target")?;
        self.verify_super_session_target(&target)
            .context("Super-session target did not reach the requested LUN state")
    }

    /// Refuse to replace a target unless every current LUN matches this client's normal storage.
    pub fn validate_client_target_for_replacement(&self, spec: &ClientStorageSpec) -> Result<()> {
        self.validate_spec(spec)?;
        if !self.iscsi.target_exists(&spec.target_iqn)? {
            return Ok(());
        }
        let desired = self.desired_iscsi_spec(spec)?;
        let actual = self.iscsi.list_target_luns(&spec.target_iqn)?;
        anyhow::ensure!(
            actual.len() == desired.luns.len()
                && desired.luns.iter().all(|expected| {
                    actual
                        .iter()
                        .any(|lun| lun.lun == expected.lun && lun.backstore == expected.backstore)
                }),
            "existing client target contains unexpected or missing LUN mappings"
        );
        self.iscsi.verify_named_file_lun_mappings(&desired)?;
        anyhow::ensure!(
            self.iscsi.inspect_target(&desired)?.is_ready(),
            "existing client target does not match its assigned storage"
        );
        Ok(())
    }

    /// Accept only the expected LUN subset left by an interrupted Super target creation.
    pub fn validate_super_session_target_for_replacement(
        &self,
        desired: &IscsiTargetSpec,
    ) -> Result<()> {
        if !self.iscsi.target_exists(&desired.target_iqn)? {
            return Ok(());
        }
        let actual = self.iscsi.list_target_luns(&desired.target_iqn)?;
        anyhow::ensure!(
            actual.len() <= desired.luns.len(),
            "existing Super-session target contains unexpected LUN mappings"
        );
        let mut present = desired.clone();
        present.luns.clear();
        for lun in actual {
            let expected = desired
                .lun(lun.lun)
                .filter(|expected| expected.backstore == lun.backstore)
                .context("existing Super-session target contains unexpected LUN mappings")?;
            anyhow::ensure!(
                lun.exists && lun.backstore_exists,
                "existing Super-session target contains an invalid LUN mapping"
            );
            anyhow::ensure!(
                !present.luns.iter().any(|mapped| mapped.lun == lun.lun),
                "existing Super-session target contains duplicate LUN mappings"
            );
            present.luns.push(expected.clone());
        }
        if present.luns.is_empty() {
            // The target may have been created immediately before an interrupted LUN transaction.
            return Ok(());
        }
        self.iscsi.verify_named_file_lun_mappings(&present)?;
        let state = self.iscsi.inspect_target(&present)?;
        anyhow::ensure!(
            state.exists
                && state.luns.len() == present.luns.len()
                && state.luns.iter().all(|lun| lun.is_ready()),
            "existing Super-session target contains an invalid LUN mapping"
        );
        Ok(())
    }

    /// Remove the target and backstores uniquely owned by one Super session.
    /// Normal client and game backstores are intentionally left untouched.
    pub fn remove_super_session_target(
        &self,
        target_iqn: &str,
        owned_backstores: &[String],
    ) -> Result<()> {
        self.iscsi
            .remove_target_with_backstores(target_iqn, owned_backstores)
            .context("failed to remove session-owned target resources")
    }

    fn set_game_clone_props(&self, client_id: &str, master: &str, clone: &str) -> Result<()> {
        self.zfs_set_props(
            clone,
            &[
                ("org.diskless:type", Self::GAME_CLONE_TYPE),
                ("org.diskless:client", client_id),
                ("org.diskless:master", master),
                (Self::GAME_UPDATE_PROP, "off"),
            ],
        )
    }

    /// Ensure the original base snapshot of a master, its first version.
    ///
    /// Snapshot creation is idempotent; an existing snapshot is reused so
    /// established clones keep their origin.
    fn ensure_game_base_snapshot(&self, master: &str) -> Result<String> {
        self.image_backend
            .create_snapshot(master, Self::GAME_BASE_SNAPSHOT)
            .with_context(|| format!("failed to ensure game base snapshot for '{master}'"))?;
        Ok(format!("{master}@{}", Self::GAME_BASE_SNAPSHOT))
    }

    /// Ensure a client's writable clone of a master exists and return it.
    pub fn ensure_game_clone(&self, client_id: &str, master: &str) -> Result<String> {
        let clone = game_clone_dataset(client_id, master);
        if !self
            .image_backend
            .exists(&clone)
            .with_context(|| format!("failed to inspect game clone '{clone}'"))?
        {
            let snapshot = self.current_game_snapshot(master)?;
            self.image_backend
                .clone_image(&snapshot, &clone)
                .with_context(|| {
                    format!("failed to clone game master '{master}' for client '{client_id}'")
                })?;
            self.set_game_clone_props(client_id, master, &clone)?;
            self.record_game_baseline(&clone);
            #[cfg(test)]
            if let Some(records) = &self.test_game_clones {
                records
                    .lock()
                    .expect("test clone registry lock")
                    .push(GameCloneRecord {
                        master_dataset: master.to_string(),
                        client_id: client_id.to_string(),
                        clone_dataset: clone.clone(),
                        update_session: false,
                    });
            }
        }
        if !self
            .image_backend
            .verify(&clone)
            .with_context(|| format!("failed to verify game clone '{clone}'"))?
        {
            bail!("game clone is unavailable after provisioning: '{clone}'");
        }
        Ok(clone)
    }

    /// Enforce (or clear with `None`) one-way CHAP on a live target.
    ///
    /// Applies immediately to new logins; existing sessions are
    /// unaffected. Skips targets that were never provisioned (their first
    /// provision enforces). Used by auth flips and secret rotation to
    /// avoid a full storage rebuild.
    pub fn set_target_chap(&self, target_iqn: &str, chap: Option<&ChapCredentials>) -> Result<()> {
        if !self.iscsi.target_exists(target_iqn)? {
            return Ok(());
        }
        self.iscsi
            .set_chap_auth(target_iqn, chap)
            .with_context(|| format!("failed to apply CHAP change on target '{target_iqn}'"))
    }

    /// Remove every `game_*` LUN/backstore on a target that is not desired.
    ///
    /// Only backstores starting with `game_` are touched; the boot
    /// backstore (`block_*`) and anything else are left intact. This both
    /// migrates legacy shared read-only attachments and enforces
    /// deselection.
    pub fn prune_game_luns(&self, target_iqn: &str, desired_backstores: &[String]) -> Result<()> {
        let stale: Vec<String> = self
            .iscsi
            .list_target_backstores(target_iqn)?
            .into_iter()
            .filter(|backstore| {
                backstore.starts_with("game_") && !desired_backstores.contains(backstore)
            })
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        tracing::info!(
            target_iqn = %target_iqn,
            backstores = ?stale,
            "pruning stale game LUNs"
        );
        self.iscsi
            .remove_target_with_backstores(target_iqn, &stale)
            .with_context(|| format!("failed to prune game LUNs from target '{target_iqn}'"))?;
        Ok(())
    }

    /// Detach and destroy every game clone owned by a client.
    ///
    /// Used by client deletion and full game disablement. LUNs and
    /// backstores are removed before the datasets so no dangling
    /// references survive. Failures to remove already-absent resources
    /// are tolerated by the underlying idempotent calls.
    pub fn destroy_client_game_clones(
        &self,
        client_id: &str,
        target_iqn: Option<&str>,
    ) -> Result<()> {
        if let Some(target_iqn) = target_iqn {
            // Prune with an empty desired set: every game LUN goes away.
            self.prune_game_luns(target_iqn, &[])?;
        }
        let owned: Vec<GameCloneRecord> = self
            .list_game_clones()?
            .into_iter()
            .filter(|record| record.client_id == client_id)
            .collect();
        for record in owned {
            if self.image_backend.exists(&record.clone_dataset)? {
                tracing::info!(
                    client_id = %client_id,
                    clone = %record.clone_dataset,
                    "destroying per-client game clone"
                );
                self.image_backend.destroy(&record.clone_dataset)?;
            }
        }
        Ok(())
    }

    /// Remove a deleted client's iSCSI target once nothing is attached to it.
    ///
    /// Call after the client's own disks were detached. A target that still
    /// has a LUN is kept, because that LUN belongs to something else.
    pub fn remove_empty_client_target(&self, target_iqn: &str) -> Result<()> {
        if target_iqn.trim().is_empty() || !self.iscsi.target_exists(target_iqn)? {
            return Ok(());
        }
        let attached = self.iscsi.list_target_backstores(target_iqn)?;
        if !attached.is_empty() {
            tracing::warn!(
                target_iqn = %target_iqn,
                backstores = ?attached,
                "keeping the deleted client's iSCSI target: other disks are attached"
            );
            return Ok(());
        }
        self.iscsi
            .remove_target(target_iqn)
            .with_context(|| format!("failed to remove empty iSCSI target '{target_iqn}'"))
    }

    /// Synchronize game attachments without touching the boot clone.
    ///
    /// Used when only the game configuration changed: missing clones are
    /// created, desired LUNs are (re-)exposed, stale LUNs are pruned, and
    /// clone datasets that are no longer selected are destroyed. The boot
    /// LUN is never modified.
    ///
    /// `chap` must mirror the target's enforcement: `create_target`
    /// reconfigures the portal, and a `None` here would silently drop
    /// authentication.
    pub fn sync_game_storage(
        &self,
        client_id: &str,
        client_name: &str,
        target_iqn: &str,
        masters: &[String],
        chap: Option<&ChapCredentials>,
    ) -> Result<()> {
        for master in masters {
            self.ensure_game_clone(client_id, master)?;
        }
        let luns = Self::build_game_luns(client_id, masters);
        let desired: Vec<String> = luns.iter().map(|lun| lun.backstore.clone()).collect();
        // Prune before exposing: stale LUNs occupying desired numbers are
        // removed first so `create_target` attaches the fresh clones.
        self.prune_game_luns(target_iqn, &desired)?;
        if !luns.is_empty() {
            let mut spec = IscsiTargetSpec::with_luns(target_iqn, luns)?;
            spec.initiator_iqn = Some(crate::infrastructure::pxe::client_initiator_iqn(
                client_name,
            ));
            spec.chap = chap.cloned();
            // Additive and idempotent: existing LUNs are left alone.
            self.iscsi
                .create_target(&spec)
                .with_context(|| format!("failed to expose game LUNs for client '{client_id}'"))?;
        }

        // Destroy clone datasets that are no longer selected. Their LUNs
        // are already detached by the prune above.
        self.destroy_game_clones_except(client_id, masters)?;
        Ok(())
    }

    /// Destroy a client's game clones whose master is not wanted.
    ///
    /// LUNs must already be detached (prune first); this only removes the
    /// ZVOLs so deselected data does not accumulate on the pool.
    pub fn destroy_game_clones_except(
        &self,
        client_id: &str,
        wanted_masters: &[String],
    ) -> Result<()> {
        let wanted: Vec<String> = wanted_masters
            .iter()
            .map(|master| game_clone_dataset(client_id, master))
            .collect();
        for record in self
            .list_game_clones()?
            .into_iter()
            .filter(|record| record.client_id == client_id)
        {
            if !wanted.contains(&record.clone_dataset)
                && self.image_backend.exists(&record.clone_dataset)?
            {
                tracing::info!(
                    client_id = %client_id,
                    clone = %record.clone_dataset,
                    "destroying deselected game clone"
                );
                self.image_backend.destroy(&record.clone_dataset)?;
            }
        }
        Ok(())
    }

    // ====================================================================
    // CREATE
    // ====================================================================

    /// Create client storage.
    ///
    /// This compatibility method preserves the original API.
    ///
    /// When callers need transaction ownership information they should
    /// use `create_client_storage_transaction()`.
    pub fn create_client_storage(&self, spec: &ClientStorageSpec) -> Result<ClientStorage> {
        let (storage, _) = self.create_client_storage_transaction(spec)?;
        Ok(storage)
    }

    /// Create client storage and return the exact iSCSI resources
    /// created by this operation.
    ///
    /// The returned `IscsiProvisionResult` is authoritative for
    /// transaction rollback.
    ///
    /// Existing resources are deliberately not reported as created.
    pub fn create_client_storage_transaction(
        &self,
        spec: &ClientStorageSpec,
    ) -> Result<(ClientStorage, IscsiProvisionResult)> {
        self.create_client_storage_transaction_inner(spec, true, false)
    }

    /// Ensure boot storage additively. Existing client data is never removed;
    /// missing target pieces are created and conflicting pieces fail safely.
    pub fn ensure_client_storage_for_boot(
        &self,
        spec: &ClientStorageSpec,
    ) -> Result<ClientStorage> {
        let mut spec = spec.clone();
        let mut stage = std::time::Instant::now();
        let original_source = spec.source.clone();
        let expected_origin = match &original_source {
            StorageSource::Snapshot(snapshot) => Some(snapshot.as_str()),
            _ => None,
        };
        let exists = self.image_backend.exists(&spec.dataset)?;
        if exists {
            self.image_backend.validate_unmounted(&spec.dataset)?;
            if let Some(origin) = expected_origin {
                let actual = self.image_backend.clone_origin(&spec.dataset)?;
                anyhow::ensure!(
                    actual.as_deref() == Some(origin),
                    "client clone '{}' has unexpected origin",
                    spec.dataset
                );
                spec.source = StorageSource::ExistingVolume(spec.dataset.clone());
            }
        } else if !matches!(spec.source, StorageSource::Snapshot(_)) {
            bail!("configured client volume is missing: {}", spec.dataset);
        }

        let checks_ms = stage_ms(&mut stage);
        if spec.use_game_disk {
            let discovered = self.discover_game_masters()?;
            let names = discovered
                .into_iter()
                .map(|master| master.dataset)
                .collect::<Vec<_>>();
            let selected = resolve_game_selection(true, &spec.game_disks, &names);
            for master in &selected {
                let clone = game_clone_dataset(&spec.client_id, master);
                if self.image_backend.exists(&clone)? {
                    let owned = self.list_game_clones()?;
                    anyhow::ensure!(
                        owned.iter().any(|record| {
                            record.client_id == spec.client_id
                                && record.master_dataset == *master
                                && record.clone_dataset == clone
                        }),
                        "existing game clone '{}' is not recorded as owned by this client",
                        clone
                    );
                    self.image_backend.validate_unmounted(&clone)?;
                    let origin = self.image_backend.clone_origin(&clone)?;
                    anyhow::ensure!(
                        origin
                            .as_deref()
                            .is_some_and(|origin| is_game_version_snapshot(master, origin)),
                        "game clone '{}' has unexpected origin",
                        clone
                    );
                }
            }
        }

        let discovered = if spec.use_game_disk {
            let masters = self.discover_game_masters()?;
            masters
                .into_iter()
                .map(|master| master.dataset)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let selected = resolve_game_selection(spec.use_game_disk, &spec.game_disks, &discovered);
        for master in &selected {
            let clone = self.ensure_game_clone(&spec.client_id, master)?;
            self.image_backend.validate_unmounted(&clone)?;
            let origin = self.image_backend.clone_origin(&clone)?;
            anyhow::ensure!(
                origin
                    .as_deref()
                    .is_some_and(|origin| is_game_version_snapshot(master, origin)),
                "game clone '{}' has unexpected origin",
                clone
            );
        }
        let volumes: Vec<String> = std::iter::once(spec.dataset.clone())
            .chain(
                selected
                    .iter()
                    .map(|master| game_clone_dataset(&spec.client_id, master)),
            )
            .collect();
        let volumes: Vec<&str> = volumes.iter().map(String::as_str).collect();
        self.image_backend.settle_device_changes(&volumes)?;
        let settle_ms = stage_ms(&mut stage);
        if exists && !self.image_backend.verify(&spec.dataset)? {
            bail!("configured client volume is unavailable: {}", spec.dataset);
        }
        for master in &selected {
            let clone = game_clone_dataset(&spec.client_id, master);
            if !self.image_backend.verify(&clone)? {
                bail!("selected game clone is unavailable: {clone}");
            }
        }
        let verify_ms = stage_ms(&mut stage);

        let desired = self.desired_iscsi_spec(&spec)?;
        let current = self.iscsi.inspect_target(&desired)?;
        let inspect_ms = stage_ms(&mut stage);
        if exists && current.is_ready() {
            self.iscsi.ensure_initiator_acl(&desired)?;
            self.set_target_chap(&spec.target_iqn, spec.chap.as_ref())?;
            let acl_chap_ms = stage_ms(&mut stage);
            let mut storage = self.storage_from_spec(&spec);
            storage.source = original_source;
            // Target already inspected as ready; avoid a second inspect in boot path
            let boot_target_ms = stage_ms(&mut stage);
            tracing::info!(
                client_id = %spec.client_id,
                checks_ms,
                settle_ms,
                verify_ms,
                inspect_ms,
                acl_chap_ms,
                boot_target_ms,
                "boot storage readiness stages (existing volume)"
            );
            return Ok(storage);
        }
        if current.exists {
            anyhow::ensure!(
                !self.target_connected_if_present(&spec.target_iqn)?,
                "client storage is incomplete while the client is connected"
            );
        }
        let (mut storage, provisioned) =
            self.create_client_storage_transaction_inner(&spec, false, true)?;
        // Keep ownership/source metadata authoritative for callers even though
        // the additive transaction treated a pre-existing clone as shared.
        storage.source = original_source;
        let create_ms = stage_ms(&mut stage);
        let desired = self.desired_iscsi_spec(&spec)?;
        // A target created just now already carries this ACL and CHAP. One that
        // existed can hold older ACLs, which need the current credentials.
        if !provisioned.target_created {
            self.iscsi.ensure_initiator_acl(&desired)?;
            self.set_target_chap(&spec.target_iqn, spec.chap.as_ref())?;
        }
        let acl_chap_ms = stage_ms(&mut stage);
        self.image_backend.settle_device_changes(&volumes)?;
        anyhow::ensure!(
            self.image_backend.verify(&spec.dataset)?,
            "configured client volume is unavailable: {}",
            spec.dataset
        );
        for master in &selected {
            let clone = game_clone_dataset(&spec.client_id, master);
            anyhow::ensure!(
                self.image_backend.verify(&clone)?,
                "selected game clone is unavailable: {clone}"
            );
        }
        self.verify_boot_target(&desired)?;
        let boot_target_ms = stage_ms(&mut stage);
        tracing::info!(
            client_id = %spec.client_id,
            checks_ms,
            settle_ms,
            verify_ms,
            inspect_ms,
            create_ms,
            acl_chap_ms,
            boot_target_ms,
            "boot storage readiness stages (provisioned)"
        );
        Ok(storage)
    }

    fn verify_boot_target(&self, desired: &IscsiTargetSpec) -> Result<()> {
        let actual = self.iscsi.inspect_target(desired)?;
        anyhow::ensure!(
            actual.is_ready(),
            "iSCSI target is not ready after provisioning"
        );
        Ok(())
    }

    /// Clone a client's own disk from `snapshot` and check that it exists.
    fn make_client_clone(&self, snapshot: &str, dataset: &str) -> Result<()> {
        if self.image_backend.exists(dataset)? {
            bail!("client storage dataset already exists: {}", dataset);
        }

        self.image_backend
            .clone_image(snapshot, dataset)
            .with_context(|| {
                format!(
                    "failed to create ZFS clone '{}' from '{}'",
                    dataset, snapshot
                )
            })?;

        let exists = self
            .image_backend
            .exists(dataset)
            .context("failed to verify newly created client ZFS clone")?;

        if !exists {
            // Best effort: the clone is not visible, but a partial
            // dataset may remain. Report a failed removal with the error.
            if let Err(cleanup) = self.image_backend.destroy(dataset) {
                bail!(
                            "ZFS clone was reported successful but does not exist: {}; removing it also failed: {cleanup:#}",
                            dataset
                        );
            }
            bail!(
                "ZFS clone was reported successful but does not exist: {}",
                dataset
            );
        }
        Ok(())
    }

    fn create_client_storage_transaction_inner(
        &self,
        spec: &ClientStorageSpec,
        prune_stale_game_luns: bool,
        settle_devices: bool,
    ) -> Result<(ClientStorage, IscsiProvisionResult)> {
        let started = std::time::Instant::now();
        self.validate_spec(spec)?;

        let block_device = spec.block_device();

        tracing::info!(
            client_id = %spec.client_id,
            dataset = %spec.dataset,
            target_iqn = %spec.target_iqn,
            source = %spec.source.value(),
            use_game_disk = spec.use_game_disk,
            "creating client storage"
        );

        // ---------------------------------------------------------------
        // Step 1: Prepare ZFS resource.
        // ---------------------------------------------------------------

        match &spec.source {
            StorageSource::Snapshot(snapshot) => {
                self.make_client_clone(snapshot, &spec.dataset)?;
            }

            StorageSource::ExistingVolume(dataset) => {
                crate::validation::validate_dataset_name(dataset)
                    .map_err(|error| anyhow::anyhow!("invalid existing volume: {error}"))?;
                if dataset != &spec.dataset {
                    bail!(
                        "existing volume source '{}' does not match destination '{}'",
                        dataset,
                        spec.dataset
                    );
                }

                if !self.image_backend.exists(&spec.dataset)? {
                    bail!("existing ZFS volume does not exist: {}", spec.dataset);
                }

                tracing::debug!(
                    client_id = %spec.client_id,
                    dataset = %spec.dataset,
                    "using existing ZFS volume; resource is not client-owned"
                );
            }

            StorageSource::ExistingClientVolume(dataset) => {
                crate::validation::validate_dataset_name(dataset)
                    .map_err(|error| anyhow::anyhow!("invalid existing client volume: {error}"))?;
                if dataset != &spec.dataset {
                    bail!(
                        "existing client volume source '{}' does not match destination '{}'",
                        dataset,
                        spec.dataset
                    );
                }

                if !self.image_backend.exists(&spec.dataset)? {
                    bail!(
                        "existing client ZFS volume does not exist: {}",
                        spec.dataset
                    );
                }

                tracing::debug!(
                    client_id = %spec.client_id,
                    dataset = %spec.dataset,
                    "using existing client-owned ZFS volume"
                );
            }
        }

        // ---------------------------------------------------------------
        // Step 2: Build iSCSI LUN specification.
        // ---------------------------------------------------------------

        let mut luns = vec![IscsiLunSpec::new(spec.lun, &spec.backstore, &block_device)];

        // Desired per-client game backstores, used to prune stale
        // attachments after the target transaction succeeds.
        let mut desired_game_backstores: Vec<String> = Vec::new();

        if spec.use_game_disk {
            let discovered = self.discover_game_masters()?;
            let discovered_names: Vec<String> = discovered
                .into_iter()
                .map(|master| master.dataset)
                .collect();
            let selected =
                resolve_game_selection(spec.use_game_disk, &spec.game_disks, &discovered_names);
            for master in &selected {
                // Clones must exist before the target transaction
                // validates the LUN device paths.
                self.ensure_game_clone(&spec.client_id, master)?;
            }
            let game_luns = Self::build_game_luns(&spec.client_id, &selected);
            desired_game_backstores = game_luns.iter().map(|lun| lun.backstore.clone()).collect();
            tracing::info!(
                client_id = %spec.client_id,
                game_disk_count = game_luns.len(),
                "attaching per-client game clones to client iSCSI target"
            );
            luns.extend(game_luns);
        }
        if let Some(installer_iso) = &spec.installer_iso {
            anyhow::ensure!(
                !spec.use_game_disk,
                "installer media cannot share the game-disk LUN range"
            );
            luns.push(IscsiLunSpec::readonly_file(
                2,
                format!("installer_{}", sanitize_client_id(&spec.client_id)),
                installer_iso.clone(),
            ));
        }

        if settle_devices {
            let volumes: Vec<&str> = luns
                .iter()
                .filter_map(|lun| lun.block_device.to_str()?.strip_prefix("/dev/zvol/"))
                .collect();
            self.image_backend
                .settle_device_changes(&volumes)
                .context("failed to settle client ZVOL devices before iSCSI provisioning")?;
        }

        let mut iscsi_spec = IscsiTargetSpec::with_luns(&spec.target_iqn, luns)?;
        iscsi_spec.initiator_iqn = Some(spec.initiator_iqn());
        // Enforcement travels with every provision: configure_tpg applies
        // (or explicitly clears) target authentication from this field.
        iscsi_spec.chap = spec.chap.clone();

        // ---------------------------------------------------------------
        // Step 2b: Prune stale game attachments BEFORE creating LUNs.
        // ---------------------------------------------------------------
        //
        // Legacy shared read-only LUNs and deselected clones are removed
        // here, freeing their LUN numbers for the desired attachments:
        // `create_lun` skips occupied numbers, so pruning must come first.
        // Only `game_*` backstores are touched. A prune failure is logged
        // but does not fail provisioning: the transaction below still
        // converges the desired state, and the next provision or repair
        // retries the prune.
        if prune_stale_game_luns {
            if let Err(error) = self.prune_game_luns(&spec.target_iqn, &desired_game_backstores) {
                tracing::error!(
                    client_id = %spec.client_id,
                    target_iqn = %spec.target_iqn,
                    error = %error,
                    "failed to prune stale game LUNs before provisioning"
                );
            }
        }

        // ---------------------------------------------------------------
        // Step 3: Create iSCSI transactionally.
        // ---------------------------------------------------------------

        let iscsi_result = match self.iscsi.create_target_transaction(&iscsi_spec) {
            Ok(result) => result,

            Err(error) => {
                tracing::error!(
                    client_id = %spec.client_id,
                    dataset = %spec.dataset,
                    target_iqn = %spec.target_iqn,
                    error = %error,
                    "iSCSI provisioning failed"
                );

                // The iSCSI provisioner already rolled back its own
                // partially-created resources.
                //
                // StorageService only owns the ZFS resource when
                // the source declares ownership.
                if spec.owns_dataset() {
                    if let Err(cleanup_error) = self.image_backend.destroy(&spec.dataset) {
                        tracing::error!(
                            client_id = %spec.client_id,
                            dataset = %spec.dataset,
                            error = %cleanup_error,
                            "failed to rollback ZFS client resource after iSCSI failure"
                        );

                        return Err(error).context(format!(
                            "iSCSI provisioning failed and ZFS rollback also failed: {}",
                            cleanup_error
                        ));
                    }
                }

                return Err(error).with_context(|| {
                    format!(
                        "failed to provision iSCSI storage for client '{}'",
                        spec.client_id
                    )
                });
            }
        };

        // ---------------------------------------------------------------
        // Step 4: Build application result.
        // ---------------------------------------------------------------

        let volume = StorageVolume::new(
            spec.dataset.clone(),
            block_device,
            spec.backstore.clone(),
            spec.target_iqn.clone(),
            spec.lun,
        );

        let storage = ClientStorage {
            client_id: spec.client_id.clone(),
            source: spec.source.clone(),
            volume,
            use_game_disk: spec.use_game_disk,
        };

        tracing::info!(
            client_id = %spec.client_id,
            target_iqn = %spec.target_iqn,
            target_created = iscsi_result.target_created,
            portal_created = iscsi_result.portal_created,
            luns_created = ?iscsi_result.luns_created,
            backstores_created = ?iscsi_result.backstores_created,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "client storage provisioned"
        );

        Ok((storage, iscsi_result))
    }

    // ====================================================================
    // DESTROY
    // ====================================================================

    /// Destroy the client's storage resources.
    pub fn destroy_client_storage(&self, storage: &ClientStorage) -> Result<()> {
        tracing::info!(
            client_id = %storage.client_id,
            dataset = %storage.dataset(),
            target_iqn = %storage.target_iqn(),
            owns_dataset = storage.owns_dataset(),
            use_game_disk = storage.use_game_disk,
            "destroying client storage"
        );

        let owned_backstores = vec![
            storage.backstore().to_string(),
            format!("installer_{}", sanitize_client_id(&storage.client_id)),
        ];

        self.iscsi
            .remove_target_with_backstores(storage.target_iqn(), &owned_backstores)
            .with_context(|| format!("failed to remove iSCSI target '{}'", storage.target_iqn()))?;

        if storage.owns_dataset() && self.image_backend.exists(storage.dataset())? {
            self.image_backend
                .destroy(storage.dataset())
                .with_context(|| {
                    format!(
                        "failed to destroy client ZFS storage '{}'",
                        storage.dataset()
                    )
                })?;
        } else {
            tracing::debug!(
                client_id = %storage.client_id,
                dataset = %storage.dataset(),
                "no owned ZFS volume to remove"
            );
        }

        Ok(())
    }

    // ====================================================================
    // TARGET REMOVAL
    // ====================================================================

    /// Remove a client's iSCSI target without destroying ZFS storage.
    ///
    /// `backstores` must contain only backstores owned by the caller.
    pub fn remove_client_target(&self, target_iqn: &str, backstores: &[String]) -> Result<()> {
        if target_iqn.trim().is_empty() {
            bail!("target IQN cannot be empty");
        }

        let owned_backstores: Vec<String> = backstores
            .iter()
            .filter(|item| !item.trim().is_empty())
            .cloned()
            .collect();

        if owned_backstores.is_empty() {
            self.iscsi
                .remove_target(target_iqn)
                .with_context(|| format!("failed to remove iSCSI target '{}'", target_iqn))
        } else {
            self.iscsi
                .remove_target_with_backstores(target_iqn, &owned_backstores)
                .with_context(|| {
                    format!(
                        "failed to remove iSCSI target '{}' and owned backstores",
                        target_iqn
                    )
                })
        }
    }

    /// Replace a legacy direct-master mapping with the selected client-owned clone.
    /// The old assignment is only an iSCSI mapping; this never destroys its ZVOL.
    pub fn exit_legacy_super(
        &self,
        target_iqn: &str,
        old_backstore: &str,
        spec: &ClientStorageSpec,
        selected_snapshot: &str,
    ) -> Result<ClientStorage> {
        let StorageSource::Snapshot(snapshot) = &spec.source else {
            bail!("legacy Super exit requires a snapshot-backed assignment");
        };
        anyhow::ensure!(
            snapshot == selected_snapshot
                && snapshot.split('@').next() != Some(spec.dataset.as_str()),
            "selected snapshot does not match the client clone assignment"
        );
        self.remove_client_target(target_iqn, &[old_backstore.to_owned()])?;
        let mut desired = spec.clone();
        if self.image_backend.exists(&desired.dataset)? {
            self.image_backend.validate_unmounted(&desired.dataset)?;
            anyhow::ensure!(
                self.image_backend
                    .clone_origin(&desired.dataset)?
                    .as_deref()
                    == Some(selected_snapshot),
                "existing recovery clone has unexpected snapshot origin"
            );
            desired.source = StorageSource::ExistingClientVolume(desired.dataset.clone());
        }
        self.create_client_storage(&desired)
    }

    // ====================================================================
    // RECONCILIATION
    // ====================================================================

    /// Inspect current storage state without changing anything.
    pub fn reconcile_client_storage(
        &self,
        spec: &ClientStorageSpec,
    ) -> Result<StorageReconcileResult> {
        self.validate_spec(spec)?;

        let zfs_present = self
            .image_backend
            .exists(&spec.dataset)
            .context("failed to inspect ZFS client storage")?;

        let iscsi_spec = self.desired_iscsi_spec(spec)?;

        let iscsi_state = self
            .iscsi
            .inspect_target(&iscsi_spec)
            .context("failed to inspect iSCSI client storage")?;

        let iscsi_present = iscsi_state.is_ready();

        let state = match (zfs_present, iscsi_present) {
            (false, false) => StorageState::Missing,
            (true, true) => StorageState::Ready,
            _ => StorageState::Partial,
        };

        Ok(StorageReconcileResult {
            state,
            zfs_present,
            iscsi_present,
            target_iqn: spec.target_iqn.clone(),
            dataset: spec.dataset.clone(),
        })
    }

    fn desired_iscsi_spec(&self, spec: &ClientStorageSpec) -> Result<IscsiTargetSpec> {
        let mut iscsi_spec = if spec.use_game_disk {
            let mut luns = vec![IscsiLunSpec::new(
                spec.lun,
                &spec.backstore,
                spec.block_device(),
            )];

            // Desired state only: clone dataset names are deterministic,
            // so missing clones inspect as not-ready and repair creates
            // them. Inspect never mutates storage.
            let discovered = self.discover_game_masters()?;
            let discovered_names: Vec<String> = discovered
                .into_iter()
                .map(|master| master.dataset)
                .collect();
            let selected =
                resolve_game_selection(spec.use_game_disk, &spec.game_disks, &discovered_names);
            luns.extend(Self::build_game_luns(&spec.client_id, &selected));

            IscsiTargetSpec::with_luns(&spec.target_iqn, luns)?
        } else {
            IscsiTargetSpec::new(
                &spec.target_iqn,
                &spec.backstore,
                spec.block_device(),
                spec.lun,
            )
        };
        if let Some(installer_iso) = &spec.installer_iso {
            anyhow::ensure!(
                !spec.use_game_disk,
                "installer media cannot share the game-disk LUN range"
            );
            iscsi_spec.luns.push(IscsiLunSpec::readonly_file(
                2,
                format!("installer_{}", sanitize_client_id(&spec.client_id)),
                installer_iso.clone(),
            ));
        }
        iscsi_spec.initiator_iqn = Some(spec.initiator_iqn());
        iscsi_spec.chap = spec.chap.clone();

        Ok(iscsi_spec)
    }

    /// Reconcile actual infrastructure to desired state.
    pub fn reconcile_client_storage_in_place(
        &self,
        spec: &ClientStorageSpec,
    ) -> Result<ClientStorage> {
        let state = self.reconcile_client_storage(spec)?;

        match state.state {
            StorageState::Ready => {
                self.iscsi
                    .ensure_initiator_acl(&self.desired_iscsi_spec(spec)?)?;
                Ok(self.storage_from_spec(spec))
            }

            StorageState::Missing => self.create_client_storage(spec),

            StorageState::Partial => self.repair_partial_storage(spec),

            StorageState::InUse => {
                bail!("client storage '{}' is currently in use", spec.client_id);
            }

            StorageState::Error => {
                bail!("client storage '{}' is in an error state", spec.client_id);
            }
        }
    }

    // ====================================================================
    // PARTIAL REPAIR
    // ====================================================================

    fn repair_partial_storage(&self, spec: &ClientStorageSpec) -> Result<ClientStorage> {
        tracing::warn!(
            client_id = %spec.client_id,
            dataset = %spec.dataset,
            target_iqn = %spec.target_iqn,
            "repairing partially provisioned client storage"
        );

        if self.iscsi.target_exists(&spec.target_iqn)? {
            let owned_backstores = vec![spec.backstore.clone()];

            self.iscsi
                .remove_target_with_backstores(&spec.target_iqn, &owned_backstores)
                .with_context(|| {
                    format!(
                        "failed to remove partial iSCSI target '{}'",
                        spec.target_iqn
                    )
                })?;
        } else {
            self.iscsi
                .remove_target_with_backstores(
                    &spec.target_iqn,
                    std::slice::from_ref(&spec.backstore),
                )
                .with_context(|| {
                    format!(
                        "failed to remove partial iSCSI backstore '{}'",
                        spec.backstore
                    )
                })?;
        }

        if spec.owns_dataset() && self.image_backend.exists(&spec.dataset)? {
            self.image_backend.destroy(&spec.dataset).with_context(|| {
                format!(
                    "failed to remove partial client ZFS storage '{}'",
                    spec.dataset
                )
            })?;
        }

        self.create_client_storage(spec)
            .context("failed to repair partial client storage")
    }

    // ====================================================================
    // HELPERS
    // ====================================================================

    fn storage_from_spec(&self, spec: &ClientStorageSpec) -> ClientStorage {
        ClientStorage {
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
        }
    }

    fn validate_spec(&self, spec: &ClientStorageSpec) -> Result<()> {
        if spec.client_id.trim().is_empty() {
            bail!("client ID cannot be empty");
        }

        if spec.client_name.trim().is_empty() {
            bail!("client name cannot be empty");
        }

        if spec.dataset.trim().is_empty() {
            bail!("ZFS client dataset cannot be empty");
        }

        if spec.backstore.trim().is_empty() {
            bail!("iSCSI backstore cannot be empty");
        }

        if spec.target_iqn.trim().is_empty() {
            bail!("iSCSI target IQN cannot be empty");
        }

        match &spec.source {
            StorageSource::Snapshot(snapshot) => {
                if snapshot.trim().is_empty() {
                    bail!("source snapshot cannot be empty");
                }

                if !snapshot.contains('@') {
                    bail!("source snapshot must be a ZFS snapshot: '{}'", snapshot);
                }
            }

            StorageSource::ExistingVolume(volume) => {
                if volume.trim().is_empty() {
                    bail!("existing volume cannot be empty");
                }
            }

            StorageSource::ExistingClientVolume(volume) => {
                if volume.trim().is_empty() {
                    bail!("existing client volume cannot be empty");
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod game_storage_tests {
    use super::{game_clone_dataset, parse_game_masters, StorageService};
    use crate::domain::storage::StorageSource;

    #[test]
    fn clone_dataset_name_is_deterministic_for_client_and_master() {
        assert_eq!(
            game_clone_dataset("client-01", "diskless/games/steam"),
            "diskless/games/client-01-steam-games"
        );
        assert_eq!(
            game_clone_dataset("client-01", "diskless/games/steam"),
            "diskless/games/client-01-steam-games"
        );
    }

    #[test]
    fn zfs_volume_parser_returns_game_masters_with_sizes() {
        let output = "diskless/games/steam\t1073741824\tgame\n\
                      diskless/archive/gog\t2048\tgame_disk\n\
                      diskless/CLIENT-01-disk\t4096\twriteback\n\
                      diskless/images/windows\t4096\timage\n";

        let masters = parse_game_masters(output);
        let summary: Vec<(&str, &str, Option<u64>)> = masters
            .iter()
            .map(|m| (m.dataset.as_str(), m.disk_type.as_str(), m.size_bytes))
            .collect();
        assert_eq!(
            summary,
            [
                ("diskless/games/steam", "game", Some(1073741824)),
                ("diskless/archive/gog", "game_disk", Some(2048)),
            ]
        );
    }

    #[test]
    fn client_game_clone_is_never_discovered_as_a_master() {
        let output = "diskless/games/steam\t1\tgame\n\
                      diskless/games/client-01-steam-games\t1\tclient_game\n";

        let masters = parse_game_masters(output);
        assert_eq!(masters.len(), 1);
        assert_eq!(masters[0].dataset, "diskless/games/steam");
    }

    #[test]
    fn untagged_volumes_are_never_masters() {
        let output = "diskless/games/client-01-steam-games\t1\t-\n\
                      diskless/games/legacy-steam\t1\t\n\
                      diskless/other/untagged\t1\t-\n";

        assert!(parse_game_masters(output).is_empty());
    }

    #[test]
    fn super_session_target_boots_only_the_working_disk_without_media() {
        let spec = crate::domain::storage::ClientStorageSpec {
            installer_iso: None,
            client_id: "pc001".into(),
            client_name: "pc001".into(),
            source: StorageSource::ExistingClientVolume("pool/pc001".into()),
            dataset: "pool/pc001".into(),
            backstore: "block_pc001".into(),
            target_iqn: "iqn.test:pc001".into(),
            lun: 0,
            use_game_disk: true,
            game_disks: vec!["pool/game".into()],
            chap: None,
        };
        let target = StorageService::build_super_session_iscsi_spec(&spec, None).unwrap();
        assert_eq!(target.luns.len(), 1);
        assert_eq!(target.luns[0].lun, 0);
    }

    #[test]
    fn session_backstore_names_are_derived_from_the_installation_target() {
        assert_eq!(
            super::session_owned_backstores("iqn.2024-01.com.diskless:install.8064def9acfd"),
            vec!["install_8064def9acfd", "install_media_8064def9acfd"]
        );
        assert!(
            super::session_owned_backstores("iqn.2024-01.com.diskless:client.pc001").is_empty()
        );
        assert!(super::session_owned_backstores("iqn.test:install.").is_empty());
    }

    #[test]
    fn super_session_target_uses_lun_zero_and_readonly_iso_lun_two_without_games() {
        let spec = crate::domain::storage::ClientStorageSpec {
            installer_iso: None,
            client_id: "pc001".into(),
            client_name: "pc001".into(),
            source: StorageSource::ExistingClientVolume("pool/pc001".into()),
            dataset: "pool/pc001".into(),
            backstore: "block_pc001".into(),
            target_iqn: "iqn.test:pc001".into(),
            lun: 0,
            use_game_disk: true,
            game_disks: vec!["pool/game".into()],
            chap: None,
        };
        let target = StorageService::build_super_session_iscsi_spec(
            &spec,
            Some("/srv/iso/install.iso".into()),
        )
        .unwrap();
        assert_eq!(target.luns.len(), 2);
        assert_eq!(target.luns[0].lun, 0);
        assert_eq!(target.luns[1].lun, 2);
        assert_eq!(
            target.luns[1].backing,
            crate::infrastructure::iscsi::IscsiLunBacking::File
        );
        assert!(target.luns[1].readonly);
    }

    #[test]
    fn super_session_cleanup_names_only_session_owned_luns() {
        assert_eq!(
            StorageService::super_session_backstores("PC 001", "pool/super-session-123", true),
            vec!["super_super-session-123", "installer_pc_001"]
        );
        assert_eq!(
            StorageService::super_session_backstores("PC 001", "pool/super-session-123", false),
            vec!["super_super-session-123"]
        );
    }
}

#[cfg(test)]
mod game_version_tests {
    use super::{
        game_clone_dataset, is_game_version_snapshot, GameMaster, ImageBackend, StorageService,
    };
    use crate::infrastructure::iscsi::{
        ChapCredentials, IscsiLunState, IscsiProvisioner, IscsiTargetSpec, IscsiTargetState,
    };
    use anyhow::{bail, Context, Result};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    const MASTER: &str = "pool/games/steam-games";
    const TARGET: &str = "iqn.test:pc1";

    /// Volumes by name with their clone origin (empty for none).
    #[derive(Default)]
    struct Disks(Mutex<HashMap<String, String>>);

    impl ImageBackend for Disks {
        fn clone_origin(&self, name: &str) -> Result<Option<String>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(name)
                .filter(|origin| !origin.is_empty())
                .cloned())
        }
        fn exists(&self, name: &str) -> Result<bool> {
            Ok(self.0.lock().unwrap().contains_key(name))
        }
        fn verify(&self, name: &str) -> Result<bool> {
            self.exists(name)
        }
        fn create_volume(&self, _: &str, _: u64) -> Result<()> {
            bail!("unexpected create")
        }
        fn destroy(&self, name: &str) -> Result<()> {
            self.0.lock().unwrap().remove(name);
            Ok(())
        }
        fn rename(&self, source: &str, destination: &str) -> Result<()> {
            let mut volumes = self.0.lock().unwrap();
            let origin = volumes.remove(source).context("missing source")?;
            volumes.insert(destination.into(), origin);
            Ok(())
        }
        fn clone_image(&self, source: &str, destination: &str) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .insert(destination.into(), source.into());
            Ok(())
        }
        fn create_snapshot(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn destroy_snapshot(&self, _: &str, _: &str) -> Result<()> {
            bail!("unexpected destroy snapshot")
        }
        fn rollback_snapshot(&self, _: &str, _: &str) -> Result<()> {
            bail!("unexpected rollback")
        }
        fn resize(&self, _: &str, _: u64) -> Result<()> {
            bail!("unexpected resize")
        }
        fn import_raw(&self, _: &std::path::Path, _: &str, _: u64) -> Result<()> {
            bail!("unexpected import")
        }
        fn info(&self, _: &str) -> Result<crate::infrastructure::image::ImageBackendInfo> {
            bail!("unexpected info")
        }
        fn set_os_type(&self, _: &str, _: &str) -> Result<()> {
            bail!("unexpected OS")
        }
        fn image_parent(&self) -> Result<String> {
            bail!("unexpected parent")
        }
    }

    /// One target whose attached backstores and removal are tracked.
    #[derive(Default)]
    struct Target(Mutex<Vec<String>>, AtomicBool);

    impl IscsiProvisioner for Target {
        fn create_target(&self, _: &IscsiTargetSpec) -> Result<()> {
            bail!("unexpected create")
        }
        fn remove_target(&self, _: &str) -> Result<()> {
            anyhow::ensure!(!self.1.swap(true, Ordering::SeqCst), "already removed");
            Ok(())
        }
        fn remove_target_with_backstores(&self, _: &str, backstores: &[String]) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .retain(|backstore| !backstores.contains(backstore));
            Ok(())
        }
        fn target_exists(&self, _: &str) -> Result<bool> {
            Ok(!self.1.load(Ordering::SeqCst))
        }
        fn set_chap_auth(&self, _: &str, _: Option<&ChapCredentials>) -> Result<()> {
            Ok(())
        }
        fn list_target_luns(&self, _: &str) -> Result<Vec<IscsiLunState>> {
            bail!("unexpected LUN listing")
        }
        fn list_target_backstores(&self, _: &str) -> Result<Vec<String>> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn inspect_target(&self, _: &IscsiTargetSpec) -> Result<IscsiTargetState> {
            bail!("unexpected inspection")
        }
        fn reconcile(&self, _: &IscsiTargetSpec) -> Result<()> {
            bail!("unexpected reconcile")
        }
    }

    fn service() -> (StorageService, Arc<Disks>, Arc<Target>) {
        let disks = Arc::new(Disks::default());
        disks.0.lock().unwrap().insert(MASTER.into(), String::new());
        let target = Arc::new(Target::default());
        let service =
            StorageService::new(disks.clone(), target.clone()).with_test_game_masters(vec![
                GameMaster {
                    dataset: MASTER.into(),
                    disk_type: "game".into(),
                    size_bytes: None,
                },
            ]);
        (service, disks, target)
    }

    #[test]
    fn a_deleted_clients_target_goes_once_its_last_lun_is_gone() {
        let (service, _, target) = service();
        service.ensure_game_clone("pc1", MASTER).unwrap();
        let backstore = StorageService::game_backstore_name("pc1", MASTER);
        target.0.lock().unwrap().push(backstore);

        service
            .destroy_client_game_clones("pc1", Some(TARGET))
            .unwrap();
        assert!(
            target.target_exists(TARGET).unwrap(),
            "disabling games keeps the client's target"
        );
        service.remove_empty_client_target(TARGET).unwrap();
        assert!(!target.target_exists(TARGET).unwrap());
        // Retrying a deletion that stopped later is safe.
        service.remove_empty_client_target(TARGET).unwrap();
    }

    #[test]
    fn a_target_with_someone_elses_lun_is_kept() {
        let (service, _, target) = service();
        target.0.lock().unwrap().push("block_other".into());

        service.remove_empty_client_target(TARGET).unwrap();

        assert!(target.target_exists(TARGET).unwrap());
        assert_eq!(*target.0.lock().unwrap(), ["block_other"]);
    }

    #[test]
    fn only_a_masters_own_base_snapshots_are_its_versions() {
        assert!(is_game_version_snapshot(
            MASTER,
            "pool/games/steam-games@diskless-game-base"
        ));
        assert!(is_game_version_snapshot(
            MASTER,
            "pool/games/steam-games-gv-1700000000@diskless-game-base"
        ));
        for foreign in [
            "pool/games/steam-games@other",
            "pool/games/steam-games-gv-@diskless-game-base",
            "pool/games/steam-games-gv-12x@diskless-game-base",
            "pool/games/steam-games2@diskless-game-base",
            "pool/games/pc1-steam-games@diskless-game-base",
            "pool/games/steam-games",
        ] {
            assert!(!is_game_version_snapshot(MASTER, foreign), "{foreign}");
        }
    }

    #[test]
    fn saving_an_update_publishes_a_version_other_clients_clone_from() {
        let (service, disks, target) = service();
        let original = format!("{MASTER}@diskless-game-base");

        // PC1 already played on an ordinary clone; the session starts clean.
        let pc1 = service.ensure_game_clone("pc1", MASTER).unwrap();
        let backstore = StorageService::game_backstore_name("pc1", MASTER);
        target.0.lock().unwrap().push(backstore.clone());
        service
            .start_game_update("pc1", Some(TARGET), MASTER)
            .unwrap();
        assert!(
            target.0.lock().unwrap().is_empty(),
            "LUN detached before replacing the clone"
        );
        assert!(service.client_has_game_update("pc1").unwrap());
        assert!(service
            .start_game_update("pc2", None, MASTER)
            .unwrap_err()
            .to_string()
            .contains("already has an update session"));

        assert!(target.target_exists(TARGET).unwrap());

        // The working copy survives a stale-clone refresh at boot.
        service
            .refresh_stale_game_clones("pc1", Some(TARGET), &[MASTER.to_string()])
            .unwrap();
        assert!(disks.exists(&pc1).unwrap());

        let version = service
            .save_game_update(Some(TARGET), MASTER, "Season 2", 1_700_000_000)
            .unwrap();
        assert_eq!(
            version,
            format!("{MASTER}-gv-1700000000@diskless-game-base")
        );
        assert!(
            !disks.exists(&pc1).unwrap(),
            "working copy became the version"
        );
        assert!(!service.client_has_game_update("pc1").unwrap());
        assert_eq!(service.current_game_snapshot(MASTER).unwrap(), version);

        let versions = service.list_game_versions(MASTER).unwrap();
        let summary: Vec<_> = versions
            .iter()
            .map(|v| (v.snapshot.as_str(), v.label.as_str(), v.current))
            .collect();
        assert_eq!(
            summary,
            [
                (original.as_str(), "Original", false),
                (version.as_str(), "Season 2", true)
            ]
        );

        // A new clone comes from the published version.
        let pc2 = service.ensure_game_clone("pc2", MASTER).unwrap();
        assert_eq!(
            disks.clone_origin(&pc2).unwrap().as_deref(),
            Some(version.as_str())
        );
    }

    #[test]
    fn a_clone_from_an_older_version_is_replaced_at_boot() {
        let (service, disks, target) = service();
        let pc2 = service.ensure_game_clone("pc2", MASTER).unwrap();
        target
            .0
            .lock()
            .unwrap()
            .push(StorageService::game_backstore_name("pc2", MASTER));

        service.start_game_update("pc1", None, MASTER).unwrap();
        service.save_game_update(None, MASTER, "v2", 42).unwrap();

        service
            .refresh_stale_game_clones("pc2", Some(TARGET), &[MASTER.to_string()])
            .unwrap();
        assert!(!disks.exists(&pc2).unwrap());
        assert!(target.0.lock().unwrap().is_empty());

        // Up to date: left alone.
        let pc2 = service.ensure_game_clone("pc2", MASTER).unwrap();
        service
            .refresh_stale_game_clones("pc2", Some(TARGET), &[MASTER.to_string()])
            .unwrap();
        assert!(disks.exists(&pc2).unwrap());
    }

    #[test]
    fn discard_drops_the_working_copy_and_activate_rolls_back() {
        let (service, disks, _) = service();
        let original = format!("{MASTER}@diskless-game-base");
        service.start_game_update("pc1", None, MASTER).unwrap();
        let version = service.save_game_update(None, MASTER, "v2", 7).unwrap();

        service.start_game_update("pc1", None, MASTER).unwrap();
        service.discard_game_update(None, MASTER).unwrap();
        assert!(!disks.exists(&game_clone_dataset("pc1", MASTER)).unwrap());
        assert_eq!(service.current_game_snapshot(MASTER).unwrap(), version);
        assert!(service.discard_game_update(None, MASTER).is_err());
        assert!(service.save_game_update(None, MASTER, "x", 8).is_err());

        service.activate_game_version(MASTER, &original).unwrap();
        assert_eq!(service.current_game_snapshot(MASTER).unwrap(), original);
        assert!(service
            .activate_game_version(MASTER, "pool/games/other@diskless-game-base")
            .is_err());
    }
}
