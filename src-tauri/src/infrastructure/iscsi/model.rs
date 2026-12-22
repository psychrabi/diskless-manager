use anyhow::{ensure, Context};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::PathBuf};

/// Seconds LIO waits for a client to answer a ping before dropping its session.
///
/// The kernel default of 30 keeps a powered-off client "connected" for about 45
/// seconds. The 15-second idle interval before the ping stays at its default
/// because iPXE never answers pings: pinging sooner would drop live boot sessions
/// during short pauses.
pub(crate) const ACL_NOPIN_RESPONSE_TIMEOUT_SECS: u32 = 5;

/// Specification for one LUN exposed through an iSCSI target.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IscsiLunSpec {
    /// LUN number presented to the iSCSI initiator.
    pub lun: u32,

    /// targetcli/LIO block backstore name.
    pub backstore: String,

    /// Device or regular-file path exposed through the LIO backstore.
    pub block_device: PathBuf,

    /// Storage object type. Missing values deserialize as legacy block LUNs.
    #[serde(default)]
    pub backing: IscsiLunBacking,

    /// Whether this LUN should be exposed read-only.
    #[serde(default)]
    pub readonly: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IscsiLunBacking {
    #[default]
    BlockDevice,
    File,
}

impl IscsiLunSpec {
    pub fn new(lun: u32, backstore: impl Into<String>, block_device: impl Into<PathBuf>) -> Self {
        Self {
            lun,
            backstore: backstore.into(),
            block_device: block_device.into(),
            backing: IscsiLunBacking::BlockDevice,
            readonly: false,
        }
    }

    pub fn readonly_file(lun: u32, backstore: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            lun,
            backstore: backstore.into(),
            block_device: path.into(),
            backing: IscsiLunBacking::File,
            readonly: true,
        }
    }

    /// Validate LUN and backing intent before either backend mutates state.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.lun <= 65535, "invalid LUN number");
        anyhow::ensure!(
            !self.backstore.trim().is_empty(),
            "iSCSI backstore cannot be empty"
        );
        let path = self.block_device.to_str().context("invalid backing path")?;
        anyhow::ensure!(
            self.block_device.is_absolute()
                && !path.split('/').any(|part| matches!(part, "." | "..")),
            "iSCSI backing path must be absolute and cannot traverse parents"
        );
        if self.backing == IscsiLunBacking::File {
            ensure!(self.readonly, "file LUN must be read-only");
        }
        Ok(())
    }
}

/// Desired state for one iSCSI target.
///
/// A target may expose multiple LUNs:
///
/// ```text
/// iSCSI target
/// ├── LUN 0 -> boot disk
/// ├── LUN 1 -> game disk
/// ├── LUN 2 -> game disk
/// └── ...
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IscsiTargetSpec {
    /// iSCSI Qualified Name.
    pub target_iqn: String,

    /// Named ACL for a managed client's iPXE initiator. Service targets omit it.
    #[serde(default)]
    pub initiator_iqn: Option<String>,

    /// LUNs exposed by this target.
    pub luns: Vec<IscsiLunSpec>,

    /// One-way CHAP credentials enforced on the target portal.
    /// `None` preserves the legacy open portal (no authentication).
    #[serde(default)]
    pub chap: Option<ChapCredentials>,

    /// iSCSI portal address.
    pub portal_address: String,

    /// iSCSI TCP port.
    pub portal_port: u16,
}

impl IscsiTargetSpec {
    /// Whether LIO may admit initiators that have no named ACL.
    ///
    /// Only service targets need this: a remote Windows worker logs in under
    /// its own name and is authenticated by single-use CHAP credentials. Client
    /// targets name their initiator, and a target with neither fails closed.
    #[must_use]
    pub fn admits_unnamed_initiators(&self) -> bool {
        self.initiator_iqn.is_none() && self.chap.is_some()
    }

    /// Construct a target containing one LUN.
    pub fn new(
        target_iqn: impl Into<String>,
        backstore: impl Into<String>,
        block_device: impl Into<PathBuf>,
        lun: u32,
    ) -> Self {
        Self {
            target_iqn: target_iqn.into(),
            initiator_iqn: None,
            luns: vec![IscsiLunSpec::new(lun, backstore, block_device)],
            chap: None,
            portal_address: "0.0.0.0".to_string(),
            portal_port: 3260,
        }
    }

    /// Construct a target containing multiple LUNs.
    pub fn with_luns(
        target_iqn: impl Into<String>,
        luns: Vec<IscsiLunSpec>,
    ) -> anyhow::Result<Self> {
        if luns.is_empty() {
            anyhow::bail!("iSCSI target must contain at least one LUN");
        }

        Ok(Self {
            target_iqn: target_iqn.into(),
            initiator_iqn: None,
            luns,
            chap: None,
            portal_address: "0.0.0.0".to_string(),
            portal_port: 3260,
        })
    }

    /// Check LUN intent and uniqueness without inspecting the filesystem.
    /// Each backend separately validates the paths and values it accepts.
    pub(super) fn validate_luns(&self) -> anyhow::Result<()> {
        ensure!(
            !self.luns.is_empty(),
            "iSCSI target must contain at least one LUN"
        );
        let mut numbers = HashSet::new();
        let mut backstores = HashSet::new();
        for lun in &self.luns {
            lun.validate()?;
            ensure!(
                numbers.insert(lun.lun),
                "duplicate LUN {} in target '{}'",
                lun.lun,
                self.target_iqn
            );
            ensure!(
                backstores.insert(lun.backstore.as_str()),
                "duplicate backstore '{}' in target '{}'",
                lun.backstore,
                self.target_iqn
            );
        }
        Ok(())
    }

    /// Find a requested LUN.
    pub fn lun(&self, lun_number: u32) -> Option<&IscsiLunSpec> {
        self.luns.iter().find(|lun| lun.lun == lun_number)
    }
}

/// One-way CHAP credentials: the target authenticates the initiator.
///
/// Stored per client in the database (server-generated, never accepted
/// from API input) and embedded in the client's boot menu so unattended
/// boot keeps working. Rotation issues a new secret for the same username.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChapCredentials {
    /// CHAP username, e.g. `chap-pc001`. Stable for the client lifetime.
    pub username: String,
    /// CHAP secret, 12 alphanumeric characters.
    pub password: String,
}

impl std::fmt::Debug for ChapCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChapCredentials")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

impl ChapCredentials {
    /// Deterministic username for a client name. Sanitized to CHAP-safe
    /// characters; stored permanently so renames never rotate identity.
    pub fn username_for_client(client_name: &str) -> String {
        let slug: String = client_name
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| {
                if matches!(c, 'a'..='z' | '0'..='9' | '-' | '_' | '.' | ':') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let slug = slug.trim_matches('-');
        if slug.is_empty() {
            "chap-client".to_string()
        } else {
            format!("chap-{slug}")
        }
    }

    /// Generate a fresh credential pair. No new dependencies: reads the
    /// OS CSPRNG directly.
    pub fn generate(client_name: &str) -> anyhow::Result<Self> {
        Ok(Self {
            username: Self::username_for_client(client_name),
            password: generate_chap_secret()?,
        })
    }

    /// Issue a new secret for the same username (rotation).
    pub fn rotate(&mut self) -> anyhow::Result<()> {
        self.password = generate_chap_secret()?;
        Ok(())
    }
}

/// Generate a 12-character alphanumeric CHAP secret from /dev/urandom.
///
/// Twelve characters satisfy the common 12-16 character initiator
/// requirement (e.g. Windows, open-iscsi) with ~71 bits of entropy.
fn generate_chap_secret() -> anyhow::Result<String> {
    use std::io::Read;

    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut bytes = [0u8; 12];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|error| anyhow::anyhow!("failed to read OS randomness: {error}"))?;
    Ok(bytes
        .iter()
        .map(|byte| ALPHABET[(byte % 62) as usize] as char)
        .collect())
}

/// Current state of one LUN.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IscsiLunState {
    /// LUN number.
    pub lun: u32,

    /// Backstore name.
    pub backstore: String,

    /// Whether the LUN exists.
    pub exists: bool,

    /// Whether the backstore exists.
    pub backstore_exists: bool,

    /// Whether the backstore points at the desired block device.
    pub block_device_matches: bool,
}

impl IscsiLunState {
    pub fn is_ready(&self) -> bool {
        self.exists && self.backstore_exists && self.block_device_matches
    }
}

/// Current state of an iSCSI target.
///
/// The aggregate fields are retained for compatibility with the
/// application layer. For multi-LUN targets, `luns` contains the
/// authoritative per-LUN state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IscsiTargetState {
    /// iSCSI target IQN.
    pub target_iqn: String,

    /// Whether the target itself exists.
    pub exists: bool,

    /// Aggregate state: all requested backstores exist.
    pub backstore_exists: bool,

    /// Aggregate state: all requested LUNs exist.
    pub lun_exists: bool,

    /// Per-LUN state.
    pub luns: Vec<IscsiLunState>,

    /// Whether the required portal exists.
    pub portal_exists: bool,
}

impl IscsiTargetState {
    /// Returns true when the complete requested target is ready.
    pub fn is_ready(&self) -> bool {
        self.exists
            && self.backstore_exists
            && self.lun_exists
            && self.portal_exists
            && self.luns.iter().all(IscsiLunState::is_ready)
    }

    /// Calculate aggregate state from individual LUN states.
    pub fn from_luns(
        target_iqn: String,
        exists: bool,
        luns: Vec<IscsiLunState>,
        portal_exists: bool,
    ) -> Self {
        let backstore_exists = !luns.is_empty() && luns.iter().all(|lun| lun.backstore_exists);

        let lun_exists = !luns.is_empty() && luns.iter().all(|lun| lun.exists);

        Self {
            target_iqn,
            exists,
            backstore_exists,
            lun_exists,
            luns,
            portal_exists,
        }
    }
}

/// Resources created by one iSCSI provisioning transaction.
///
/// This is intentionally different from `IscsiTargetState`.
///
/// `IscsiTargetState` answers:
///
/// ```text
/// What exists right now?
/// ```
///
/// `IscsiProvisionResult` answers:
///
/// ```text
/// What did THIS transaction create?
/// ```
///
/// The distinction is required for safe rollback.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct IscsiProvisionResult {
    /// Whether the target itself was created by this transaction.
    pub target_created: bool,

    /// Backstores created by this transaction.
    ///
    /// Existing/shared backstores must not appear here.
    pub backstores_created: Vec<String>,

    /// LUN numbers created by this transaction.
    pub luns_created: Vec<u32>,

    /// Whether the portal was created by this transaction.
    pub portal_created: bool,
}

impl IscsiProvisionResult {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn owns_backstore(&self, backstore: &str) -> bool {
        self.backstores_created.iter().any(|item| item == backstore)
    }

    pub fn owns_lun(&self, lun: u32) -> bool {
        self.luns_created.contains(&lun)
    }

    pub fn is_empty(&self) -> bool {
        !self.target_created
            && self.backstores_created.is_empty()
            && self.luns_created.is_empty()
            && !self.portal_created
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_luns_are_readonly_and_validate_as_managed_iso_paths() {
        let lun = IscsiLunSpec::readonly_file(1, "installer_iso", "/srv/isos/installer.iso");
        assert_eq!(lun.backing, IscsiLunBacking::File);
        assert!(lun.validate().is_ok());
        assert!(
            IscsiLunSpec::readonly_file(1, "installer_iso", "/srv/isos/../other.iso")
                .validate()
                .is_err()
        );
        let mut writable = lun;
        writable.readonly = false;
        assert!(writable.validate().is_err());
        assert!(IscsiLunSpec::new(0, "block", "/dev/zvol/pool/client")
            .validate()
            .is_ok());
        assert!(IscsiLunSpec::new(65536, "block", "/dev/zvol/pool/client")
            .validate()
            .is_err());
    }

    #[test]
    fn provision_result_starts_empty() {
        let result = IscsiProvisionResult::new();

        assert!(result.is_empty());
        assert!(!result.target_created);
        assert!(result.backstores_created.is_empty());
        assert!(result.luns_created.is_empty());
        assert!(!result.portal_created);
    }

    #[test]
    fn provision_result_tracks_owned_backstores() {
        let mut result = IscsiProvisionResult::new();

        result.backstores_created.push("client_boot".to_string());

        assert!(result.owns_backstore("client_boot"));
        assert!(!result.owns_backstore("game_disk"));
    }

    #[test]
    fn provision_result_tracks_owned_luns() {
        let mut result = IscsiProvisionResult::new();

        result.luns_created.push(0);
        result.luns_created.push(2);

        assert!(result.owns_lun(0));
        assert!(!result.owns_lun(1));
        assert!(result.owns_lun(2));
    }

    #[test]
    fn provision_result_is_not_empty_when_target_was_created() {
        let mut result = IscsiProvisionResult::new();
        result.target_created = true;

        assert!(!result.is_empty());
    }

    #[test]
    fn provision_result_is_not_empty_when_portal_was_created() {
        let mut result = IscsiProvisionResult::new();
        result.portal_created = true;

        assert!(!result.is_empty());
    }

    #[test]
    fn provision_result_is_not_empty_when_backstore_was_created() {
        let mut result = IscsiProvisionResult::new();
        result.backstores_created.push("client_boot".to_string());

        assert!(!result.is_empty());
    }

    #[test]
    fn provision_result_is_not_empty_when_lun_was_created() {
        let mut result = IscsiProvisionResult::new();
        result.luns_created.push(0);

        assert!(!result.is_empty());
    }

    #[test]
    fn provision_result_distinguishes_owned_and_shared_resources() {
        let result = IscsiProvisionResult {
            target_created: true,
            backstores_created: vec!["client_boot".to_string()],
            luns_created: vec![0],
            portal_created: true,
        };

        assert!(result.owns_backstore("client_boot"));
        assert!(!result.owns_backstore("game_disk"));

        assert!(result.owns_lun(0));
        assert!(!result.owns_lun(1));
    }

    #[test]
    fn target_state_is_not_ready_when_target_is_missing() {
        let state =
            IscsiTargetState::from_luns("iqn.test:client".to_string(), false, vec![], false);

        assert!(!state.is_ready());
    }

    #[test]
    fn target_state_is_not_ready_when_lun_is_incomplete() {
        let state = IscsiTargetState::from_luns(
            "iqn.test:client".to_string(),
            true,
            vec![IscsiLunState {
                lun: 0,
                backstore: "client_boot".to_string(),
                exists: true,
                backstore_exists: true,
                block_device_matches: false,
            }],
            true,
        );

        assert!(!state.is_ready());
    }

    #[test]
    fn target_state_is_not_ready_when_portal_is_missing() {
        let state = IscsiTargetState::from_luns(
            "iqn.test:client".to_string(),
            true,
            vec![IscsiLunState {
                lun: 0,
                backstore: "client_boot".to_string(),
                exists: true,
                backstore_exists: true,
                block_device_matches: true,
            }],
            false,
        );

        assert!(!state.is_ready());
    }

    #[test]
    fn target_state_is_ready_when_all_resources_match() {
        let state = IscsiTargetState::from_luns(
            "iqn.test:client".to_string(),
            true,
            vec![IscsiLunState {
                lun: 0,
                backstore: "client_boot".to_string(),
                exists: true,
                backstore_exists: true,
                block_device_matches: true,
            }],
            true,
        );

        assert!(state.is_ready());
    }

    #[test]
    fn target_state_requires_all_luns_to_be_ready() {
        let state = IscsiTargetState::from_luns(
            "iqn.test:client".to_string(),
            true,
            vec![
                IscsiLunState {
                    lun: 0,
                    backstore: "client_boot".to_string(),
                    exists: true,
                    backstore_exists: true,
                    block_device_matches: true,
                },
                IscsiLunState {
                    lun: 1,
                    backstore: "game_disk".to_string(),
                    exists: true,
                    backstore_exists: true,
                    block_device_matches: false,
                },
            ],
            true,
        );

        assert!(!state.is_ready());
    }
}

#[cfg(test)]
mod chap_tests {
    use super::*;

    #[test]
    fn chap_username_is_deterministic_and_safe() {
        assert_eq!(ChapCredentials::username_for_client("PC001"), "chap-pc001");
        assert_eq!(
            ChapCredentials::username_for_client("PC 001/West"),
            "chap-pc-001-west"
        );
        assert_eq!(ChapCredentials::username_for_client("!!!"), "chap-client");
    }

    #[test]
    fn chap_debug_redacts_password() {
        let credentials = ChapCredentials {
            username: "test-user".into(),
            password: "test-secret".into(),
        };
        let debug = format!("{credentials:?}");
        assert!(!debug.contains("test-secret"));
        assert!(debug.contains("test-user"));
    }

    #[test]
    fn generated_secret_has_required_shape() {
        let creds = ChapCredentials::generate("PC001").expect("generation must succeed");
        assert_eq!(creds.username, "chap-pc001");
        assert_eq!(creds.password.len(), 12);
        assert!(creds.password.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn rotation_keeps_username_and_changes_secret() {
        let mut creds = ChapCredentials::generate("PC001").expect("generation must succeed");
        let first = creds.password.clone();
        creds.rotate().expect("rotation must succeed");
        assert_eq!(creds.username, "chap-pc001");
        // Astronomically likely to differ; equality would mean a broken RNG.
        assert_ne!(creds.password, first);
    }
}
