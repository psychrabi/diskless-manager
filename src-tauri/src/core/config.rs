use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const INSTALLER_MEDIA_MULTIPART_OVERHEAD_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Settings {
    #[serde(default)]
    pub client_lifecycle: ClientLifecycleConfig,
    #[serde(default)]
    pub enrollment: EnrollmentConfig,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub dhcp: DhcpConfig,
    #[serde(default)]
    pub tftp: TftpConfig,
    #[serde(default)]
    pub iscsi: IscsiConfig,
    #[serde(default)]
    pub nfs: NfsConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub samba: SambaConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub installer_media: InstallerMediaConfig,
    #[serde(default)]
    pub client_features: ClientFeaturesConfig,
    #[serde(default)]
    pub live_boot: LiveBootConfig,
    #[serde(default)]
    pub windows_servicing: WindowsServicingConfig,
}

/// Non-secret connection details for the unattended Windows servicing worker.
/// Authentication uses the Diskless Manager service account's SSH key.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowsServicingConfig {
    pub worker_host: String,
    pub worker_username: String,
    pub helper_executable_path: String,
    pub iscsi_portal: String,
    pub report_server_url: String,
    pub driver_install_strategy: String,
}

impl Default for WindowsServicingConfig {
    fn default() -> Self {
        Self {
            worker_host: String::new(),
            worker_username: String::new(),
            helper_executable_path:
                r"C:\Program Files\Diskless Manager\diskless-windows-servicer.exe".into(),
            iscsi_portal: String::new(),
            report_server_url: String::new(),
            driver_install_strategy: "offline_dism".into(),
        }
    }
}

impl WindowsServicingConfig {
    pub fn is_configured(&self) -> bool {
        !self.worker_host.trim().is_empty()
            && !self.worker_username.trim().is_empty()
            && !self.iscsi_portal.trim().is_empty()
            && !self.report_server_url.trim().is_empty()
    }
}

/// Optional client capabilities, disabled until an administrator opts in.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ClientFeaturesConfig {
    pub enable_chap_authentication: bool,
    pub enable_experimental_nvme_target: bool,
}

/// Architecture of the live kernel. Older catalogs were unrestricted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LiveBootArch {
    #[default]
    Any,
    #[serde(rename = "x86_64")]
    X86_64,
    Arm64,
}

/// One Linux live-boot entry offered to unregistered PXE clients.
///
/// The kernel and initrd are fetched by iPXE from the given URLs, so they can
/// point at a LAN mirror or a public distribution mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LiveBootEntry {
    pub architecture: LiveBootArch,
    pub shim: String,
    pub label: String,
    pub kernel: String,
    pub initrd: String,
    pub cmdline: String,
}

impl LiveBootEntry {
    pub const MAX_LABEL_CHARS: usize = 64;

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.shim.trim().is_empty() || self.architecture != LiveBootArch::Any,
            "select a specific architecture for a distribution shim"
        );
        let label = self.label.trim();
        anyhow::ensure!(!label.is_empty(), "live boot entry needs a label");
        anyhow::ensure!(
            label.chars().count() <= Self::MAX_LABEL_CHARS,
            "live boot label is longer than {} characters",
            Self::MAX_LABEL_CHARS
        );
        anyhow::ensure!(
            !label.chars().any(char::is_control),
            "live boot label contains control characters"
        );
        for (name, value) in [
            ("kernel", &self.kernel),
            ("initrd", &self.initrd),
            ("shim", &self.shim),
        ] {
            let value = value.trim();
            if name != "kernel" && value.is_empty() {
                continue;
            }
            anyhow::ensure!(
                (value.starts_with("http://") || value.starts_with("https://"))
                    && !value.chars().any(|character| character.is_whitespace()
                        || character.is_control()
                        || character == '"'),
                "live boot {name} must be an http(s) URL without whitespace"
            );
        }
        anyhow::ensure!(
            !self.cmdline.contains(['\r', '\n', '\0']),
            "live boot command line must be a single line"
        );
        Ok(())
    }
}

/// Live Linux menu served to unregistered PXE clients when enrollment is closed.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LiveBootConfig {
    pub enabled: bool,
    pub entries: Vec<LiveBootEntry>,
}

impl LiveBootConfig {
    pub const MAX_ENTRIES: usize = 32;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientLifecycleConfig {
    #[serde(deserialize_with = "deserialize_reset_delay")]
    pub non_persistent_reset_delay_minutes: u32,
    /// Window during which a boot that has not yet opened an OS session is not
    /// an offline client. iPXE closes its iSCSI session before the kernel or
    /// Windows opens its own, so without this the reset timer would start
    /// mid-boot and could delete the volume being booted.
    #[serde(deserialize_with = "deserialize_handoff_seconds")]
    pub boot_handoff_seconds: u32,
}

impl ClientLifecycleConfig {
    /// Shortest accepted boot handoff window.
    pub const MIN_BOOT_HANDOFF_SECONDS: u32 = 30;
    /// Longest accepted boot handoff window; a boot past this is a failure.
    pub const MAX_BOOT_HANDOFF_SECONDS: u32 = 900;
    /// Conservative default: long enough for the iPXE-to-Windows gap on slow
    /// hardware and short enough that a halted boot is still reported promptly.
    pub const DEFAULT_BOOT_HANDOFF_SECONDS: u32 = 300;
}

impl Default for ClientLifecycleConfig {
    fn default() -> Self {
        Self {
            non_persistent_reset_delay_minutes: 5,
            boot_handoff_seconds: Self::DEFAULT_BOOT_HANDOFF_SECONDS,
        }
    }
}

/// Self-registration of unknown PXE clients.
///
/// Unknown MACs may only self-register while a registration window is
/// open. There is deliberately no permanent auto-register: an admin
/// opens the window for a bounded time, machines admitted during it
/// appear disabled (pool) until enabled and provisioned.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EnrollmentConfig {
    /// Default window length in minutes when an admin opens enrollment.
    /// Clamped to 1..=60 on use.
    pub window_minutes: u32,
    /// Unix timestamp until which self-registration is allowed.
    /// `None` means the window is closed.
    pub open_until: Option<i64>,
}

impl Default for EnrollmentConfig {
    fn default() -> Self {
        Self {
            window_minutes: 15,
            open_until: None,
        }
    }
}

fn deserialize_reset_delay<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let minutes = u32::deserialize(deserializer)?;
    if !(1..=1440).contains(&minutes) {
        return Err(serde::de::Error::custom(
            "offline reset delay must be between 1 and 1440 minutes",
        ));
    }
    Ok(minutes)
}

fn deserialize_handoff_seconds<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let seconds = u32::deserialize(deserializer)?;
    if !(ClientLifecycleConfig::MIN_BOOT_HANDOFF_SECONDS
        ..=ClientLifecycleConfig::MAX_BOOT_HANDOFF_SECONDS)
        .contains(&seconds)
    {
        return Err(serde::de::Error::custom(format!(
            "boot handoff window must be between {} and {} seconds",
            ClientLifecycleConfig::MIN_BOOT_HANDOFF_SECONDS,
            ClientLifecycleConfig::MAX_BOOT_HANDOFF_SECONDS
        )));
    }
    Ok(seconds)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    #[serde(deserialize_with = "deserialize_interface")]
    pub interface: Vec<String>,
    pub ip_address: String,
    pub netmask: String,
    pub gateway: String,
    pub dns: Vec<String>,
    pub hostname: String,
    pub domain: String,
}

fn deserialize_interface<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct InterfaceVisitor;

    impl<'de> serde::de::Visitor<'de> for InterfaceVisitor {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a string or a sequence of strings")
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(vec![v.to_string()])
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut values = Vec::new();
            while let Some(value) = seq.next_element()? {
                values.push(value);
            }
            Ok(values)
        }
    }

    deserializer.deserialize_any(InterfaceVisitor)
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            // Production PXE server interface.
            interface: vec!["eno2".to_string()],
            ip_address: "192.168.1.250".to_string(),
            netmask: "255.255.255.0".to_string(),
            gateway: "192.168.1.254".to_string(),
            dns: vec!["192.168.1.254".to_string(), "9.9.9.9".to_string()],
            hostname: "pxeserver".to_string(),
            domain: "local".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DhcpConfig {
    pub enabled: bool,
    pub subnet_ip: String,
    pub start_ip: String,
    pub end_ip: String,
    pub subnet_mask: String,
    pub gateway_ip: String,
    pub dns_server1: String,
    pub dns_server2: String,
    pub broadcast_ip: String,
    pub next_server_ip: String,
    pub boot_server_ip: String,
    pub boot_script: String,
    pub boot_file_legacy: String,
    pub boot_file_uefi32: String,
    pub boot_file_uefi64: String,
    /// Optional UEFI ARM64 iPXE binary (architecture 0x000B). Empty leaves the
    /// architecture unserved, as it was before this setting existed.
    pub boot_file_uefi_arm64: String,
    /// Optional Secure Boot shim for UEFI x64. When set it becomes the DHCP
    /// `filename`; the shim then loads `boot_file_uefi64` from the same directory.
    pub boot_file_uefi64_shim: String,
    /// Optional Secure Boot shim for UEFI ARM64, loading `boot_file_uefi_arm64`.
    pub boot_file_uefi_arm64_shim: String,
}

impl Default for DhcpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            subnet_ip: "192.168.1.0".to_string(),
            start_ip: "192.168.1.100".to_string(),
            end_ip: "192.168.1.200".to_string(),
            subnet_mask: "255.255.255.0".to_string(),
            gateway_ip: "192.168.1.254".to_string(),
            dns_server1: "192.168.1.254".to_string(),
            dns_server2: "9.9.9.9".to_string(),
            broadcast_ip: "192.168.1.255".to_string(),
            next_server_ip: "192.168.1.250".to_string(),
            boot_server_ip: "192.168.1.250".to_string(),
            boot_script: "autoexec.ipxe".to_string(),
            boot_file_legacy: "undionly.kpxe".to_string(),
            boot_file_uefi32: "ipxe.efi".to_string(),
            boot_file_uefi64: "snponly.efi".to_string(),
            boot_file_uefi_arm64: String::new(),
            boot_file_uefi64_shim: String::new(),
            boot_file_uefi_arm64_shim: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpConfig {
    pub enabled: bool,
    pub root_dir: String,
    pub server_ip: String,
    pub port: u16,
    pub tls_enabled: bool,
    pub tls_cert_path: String,
    pub tls_key_path: String,
}

impl HttpConfig {
    /// Base URL of the boot-file web server that PXE payloads are fetched from.
    ///
    /// The generated Apache vhost is always plain HTTP (`services::http`), so a
    /// configured TLS certificate must not turn these URLs into `https://`:
    /// iPXE would then attempt a TLS handshake against the plaintext listener
    /// and fail with a broken-pipe error before the WinPE kernel is fetched.
    pub fn boot_base_url(&self) -> String {
        match self.boot_port() {
            80 => format!("http://{}", self.server_ip),
            port => format!("http://{}:{port}", self.server_ip),
        }
    }

    /// Port the boot-file web server listens on. Port 443 saved together with
    /// TLS names an HTTPS listener that is never generated, so plain HTTP
    /// stays on port 80 in that case.
    pub fn boot_port(&self) -> u16 {
        if self.tls_enabled && self.port == 443 {
            80
        } else {
            self.port
        }
    }
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            root_dir: PathBuf::from("/srv/tftp").display().to_string(),
            server_ip: "192.168.1.250".to_string(),
            port: 80,
            tls_enabled: false,
            tls_cert_path: "/etc/diskless-manager/boot.crt".to_string(),
            tls_key_path: "/etc/diskless-manager/boot.key".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TftpConfig {
    pub enabled: bool,
    pub root_dir: String,
    pub server_ip: String,
    pub port: u16,
    pub options: String,
}

impl Default for TftpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            root_dir: PathBuf::from("/srv/tftp").display().to_string(),
            server_ip: "192.168.1.250".to_string(),
            port: 69,
            options: "--secure --verbose".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IscsiConfig {
    pub enabled: bool,
    pub backend: IscsiBackend,
    pub target_prefix: String,
    pub portal_port: u16,
    pub targets_dir: PathBuf,
}

impl Default for IscsiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            backend: IscsiBackend::Targetcli,
            target_prefix: "iqn.2024-01.com.diskless".to_string(),
            portal_port: 3260,
            targets_dir: PathBuf::from("/var/lib/iscsi-targets"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IscsiBackend {
    #[default]
    Targetcli,
    InternalConfigfs,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NfsConfig {
    pub enabled: bool,
    pub exports_dir: PathBuf,
}

impl Default for NfsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            exports_dir: PathBuf::from("/srv/nfs"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SambaConfig {
    pub enabled: bool,
    pub workgroup: String,
    pub share_name: String,
    pub share_path: PathBuf,
    pub read_only: bool,
    pub guest_ok: bool,
}

impl Default for SambaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            workgroup: "WORKGROUP".to_string(),
            share_name: "diskless".to_string(),
            share_path: PathBuf::from("/srv/shared"),
            read_only: false,
            guest_ok: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub images_dir: PathBuf,
    pub snapshots_dir: PathBuf,
    pub spare_prewarm: SparePrewarmConfig,
    pub retention: RetentionConfig,
    pub maintenance: MaintenanceConfig,
    pub dormant_cleanup: DormantCleanupConfig,
}

/// Prewarmed replacement writebacks, disabled until an administrator opts in.
///
/// Spares are job-owned clones that only become boot storage through the
/// journaled adoption path; they never represent a client's active disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SparePrewarmConfig {
    pub enabled: bool,
    /// Maximum number of ready spares kept pool-wide.
    pub max_ready_spares: u32,
    /// Age at which an unused spare is discarded.
    pub ttl_hours: u32,
    /// Pool free-space floor that blocks new spare builds.
    pub min_free_bytes: u64,
}

impl Default for SparePrewarmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_ready_spares: 2,
            ttl_hours: 24,
            min_free_bytes: 50 * 1024 * 1024 * 1024,
        }
    }
}

impl SparePrewarmConfig {
    /// Largest ready-spare count accepted by settings validation.
    pub const MAX_READY_LIMIT: u32 = 64;
    /// Longest accepted spare lifetime, in hours.
    pub const MAX_TTL_HOURS: u32 = 168;
}

/// Image-snapshot retention, disabled until an administrator opts in.
///
/// Planning is always available; `dry_run` stays the default so enabling the
/// feature cannot delete anything before a plan has been reviewed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RetentionConfig {
    pub enabled: bool,
    /// Record the plan without destroying snapshots.
    pub dry_run: bool,
    /// Newest snapshots per image that are always kept.
    pub min_keep_snapshots: u32,
    /// Minimum age before a snapshot can be proposed.
    pub min_age_hours: u32,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_run: true,
            min_keep_snapshots: 3,
            min_age_hours: 168,
        }
    }
}

impl RetentionConfig {
    /// Largest snapshot count retention may be told to keep per image.
    pub const MAX_KEEP_SNAPSHOTS: u32 = 100;
    /// Longest accepted minimum age, in hours (one year).
    pub const MAX_MIN_AGE_HOURS: u32 = 8760;
}

/// Reclaiming writeback datasets whose client no longer exists.
///
/// Disabled and a dry run by default: a preview is always available, and a
/// destructive run needs the feature enabled, `dry_run` off and an explicit
/// confirmation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DormantCleanupConfig {
    pub enabled: bool,
    /// Report the plan without destroying datasets.
    pub dry_run: bool,
    /// Minimum dataset age before it can be proposed.
    pub min_age_hours: u32,
}

impl Default for DormantCleanupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_run: true,
            min_age_hours: 24,
        }
    }
}

impl DormantCleanupConfig {
    /// Longest accepted minimum age, in hours (one year).
    pub const MAX_MIN_AGE_HOURS: u32 = 8760;
}

/// Scheduled ZFS scrub/TRIM, disabled until an administrator opts in.
///
/// Scheduling is opt-in; a manual run from the storage card is always allowed
/// but never starts while another scan is active.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MaintenanceConfig {
    pub enabled: bool,
    pub scrub_interval_days: u32,
    pub trim_interval_days: u32,
    /// Inclusive start hour (0-23) of the off-hours window.
    pub window_start_hour: u32,
    /// Exclusive end hour (0-23); may wrap past midnight.
    pub window_end_hour: u32,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            scrub_interval_days: 30,
            trim_interval_days: 7,
            window_start_hour: 2,
            window_end_hour: 5,
        }
    }
}

impl MaintenanceConfig {
    /// Largest accepted interval between automatic runs.
    pub const MAX_INTERVAL_DAYS: u32 = 365;
}

/// Upload limits for managed installer ISO media.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InstallerMediaConfig {
    /// Maximum ISO payload size (default 8 GiB); request limits may include multipart overhead.
    pub max_upload_bytes: usize,
}

impl Default for InstallerMediaConfig {
    fn default() -> Self {
        Self {
            max_upload_bytes: 8 * 1024 * 1024 * 1024,
        }
    }
}

impl InstallerMediaConfig {
    /// Route body limit includes room for multipart headers and boundaries;
    /// upload handlers must still enforce `max_upload_bytes` on file chunks.
    pub fn request_body_limit(&self) -> usize {
        self.max_upload_bytes
            .saturating_add(INSTALLER_MEDIA_MULTIPART_OVERHEAD_BYTES)
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            images_dir: PathBuf::from("/var/lib/diskless/images"),
            snapshots_dir: PathBuf::from("/var/lib/diskless/snapshots"),
            spare_prewarm: SparePrewarmConfig::default(),
            retention: RetentionConfig::default(),
            maintenance: MaintenanceConfig::default(),
            dormant_cleanup: DormantCleanupConfig::default(),
        }
    }
}

impl Settings {
    /// Move TFTP and HTTP along when the server gets a new address, if they
    /// used its `previous` one. An address chosen just for them is kept.
    pub fn follow_server_address(&mut self, previous: &Self) {
        let server = &previous.server.ip_address;
        for (address, before) in [
            (&mut self.tftp.server_ip, &previous.tftp.server_ip),
            (&mut self.http.server_ip, &previous.http.server_ip),
        ] {
            if before == server && address == before {
                address.clone_from(&self.server.ip_address);
            }
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.installer_media.max_upload_bytes > 0,
            "installer media upload maximum must be greater than zero"
        );
        anyhow::ensure!(
            self.installer_media.request_body_limit() > self.installer_media.max_upload_bytes,
            "installer media upload maximum leaves no room for multipart overhead"
        );
        anyhow::ensure!(
            self.storage.spare_prewarm.max_ready_spares <= SparePrewarmConfig::MAX_READY_LIMIT,
            "spare prewarm limit must not exceed {} ready spares",
            SparePrewarmConfig::MAX_READY_LIMIT
        );
        anyhow::ensure!(
            (1..=SparePrewarmConfig::MAX_TTL_HOURS).contains(&self.storage.spare_prewarm.ttl_hours),
            "spare prewarm TTL must be between 1 and {} hours",
            SparePrewarmConfig::MAX_TTL_HOURS
        );
        anyhow::ensure!(
            self.storage.retention.min_keep_snapshots <= RetentionConfig::MAX_KEEP_SNAPSHOTS,
            "retention must keep at most {} snapshots per image",
            RetentionConfig::MAX_KEEP_SNAPSHOTS
        );
        anyhow::ensure!(
            (1..=RetentionConfig::MAX_MIN_AGE_HOURS)
                .contains(&self.storage.retention.min_age_hours),
            "retention minimum age must be between 1 and {} hours",
            RetentionConfig::MAX_MIN_AGE_HOURS
        );
        anyhow::ensure!(
            (1..=DormantCleanupConfig::MAX_MIN_AGE_HOURS)
                .contains(&self.storage.dormant_cleanup.min_age_hours),
            "dormant cleanup minimum age must be between 1 and {} hours",
            DormantCleanupConfig::MAX_MIN_AGE_HOURS
        );
        anyhow::ensure!(
            (1..=MaintenanceConfig::MAX_INTERVAL_DAYS)
                .contains(&self.storage.maintenance.scrub_interval_days),
            "scrub interval must be between 1 and {} days",
            MaintenanceConfig::MAX_INTERVAL_DAYS
        );
        anyhow::ensure!(
            (1..=MaintenanceConfig::MAX_INTERVAL_DAYS)
                .contains(&self.storage.maintenance.trim_interval_days),
            "TRIM interval must be between 1 and {} days",
            MaintenanceConfig::MAX_INTERVAL_DAYS
        );
        anyhow::ensure!(
            self.storage.maintenance.window_start_hour < 24
                && self.storage.maintenance.window_end_hour < 24
                && self.storage.maintenance.window_start_hour
                    != self.storage.maintenance.window_end_hour,
            "maintenance window hours must be between 0 and 23 and must differ"
        );
        anyhow::ensure!(
            (ClientLifecycleConfig::MIN_BOOT_HANDOFF_SECONDS
                ..=ClientLifecycleConfig::MAX_BOOT_HANDOFF_SECONDS)
                .contains(&self.client_lifecycle.boot_handoff_seconds),
            "boot handoff window must be between {} and {} seconds",
            ClientLifecycleConfig::MIN_BOOT_HANDOFF_SECONDS,
            ClientLifecycleConfig::MAX_BOOT_HANDOFF_SECONDS
        );
        if self.live_boot.enabled {
            anyhow::ensure!(
                !self.live_boot.entries.is_empty(),
                "live boot needs at least one entry when enabled"
            );
            anyhow::ensure!(
                self.live_boot.entries.len() <= LiveBootConfig::MAX_ENTRIES,
                "live boot supports at most {} entries",
                LiveBootConfig::MAX_ENTRIES
            );
            for (index, entry) in self.live_boot.entries.iter().enumerate() {
                entry
                    .validate()
                    .map_err(|error| anyhow::anyhow!("live boot entry {}: {error}", index + 1))?;
            }
        }
        crate::validation::validate_boot_root(&self.http.root_dir)?;
        crate::validation::validate_boot_root(&self.tftp.root_dir)?;
        if self.http.tls_enabled {
            crate::validation::validate_tls_path(&self.http.tls_cert_path)?;
            crate::validation::validate_tls_path(&self.http.tls_key_path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod compatibility_tests {
    use super::Settings;

    #[test]
    fn lifecycle_defaults_survive_legacy_settings_and_roundtrip() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(
            settings.client_lifecycle.non_persistent_reset_delay_minutes,
            5
        );
        settings.client_lifecycle.non_persistent_reset_delay_minutes = 15;
        let encoded = serde_json::to_string(&settings).unwrap();
        let loaded: Settings = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            loaded.client_lifecycle.non_persistent_reset_delay_minutes,
            15
        );
    }

    #[test]
    fn spare_prewarm_is_disabled_by_default_and_survives_legacy_settings() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(!settings.storage.spare_prewarm.enabled);
        assert_eq!(settings.storage.spare_prewarm.max_ready_spares, 2);
        assert_eq!(settings.storage.spare_prewarm.ttl_hours, 24);
        assert!(settings.storage.spare_prewarm.min_free_bytes > 0);
        assert!(settings.validate().is_ok());

        let enabled: Settings = serde_json::from_value(serde_json::json!({
            "storage": { "spare_prewarm": { "enabled": true, "max_ready_spares": 4 } }
        }))
        .unwrap();
        assert!(enabled.storage.spare_prewarm.enabled);
        assert_eq!(enabled.storage.spare_prewarm.max_ready_spares, 4);
        // Untouched sibling paths keep their defaults.
        assert_eq!(
            enabled.storage.snapshots_dir,
            Settings::default().storage.snapshots_dir
        );
    }

    #[test]
    fn spare_prewarm_rejects_unsafe_limits() {
        for (limit, ttl) in [(65, 24), (1, 0), (1, 169)] {
            let settings: Settings = serde_json::from_value(serde_json::json!({
                "storage": { "spare_prewarm": { "max_ready_spares": limit, "ttl_hours": ttl } }
            }))
            .unwrap();
            assert!(
                settings.validate().is_err(),
                "limit={limit} ttl={ttl} must be rejected"
            );
        }
    }

    #[test]
    fn live_boot_is_disabled_by_default_and_validates_enabled_entries() {
        use super::{LiveBootConfig, LiveBootEntry};

        let mut settings = Settings::default();
        assert!(!settings.live_boot.enabled);
        assert!(settings.live_boot.entries.is_empty());

        settings.live_boot.enabled = true;
        assert!(
            settings.validate().is_err(),
            "enabled live boot needs at least one entry"
        );

        settings.live_boot.entries.push(LiveBootEntry {
            label: "Ubuntu Live".into(),
            kernel: "http://mirror/ubuntu/vmlinuz".into(),
            initrd: "http://mirror/ubuntu/initrd.img".into(),
            cmdline: "ip=dhcp".into(),
            ..Default::default()
        });
        assert!(settings.validate().is_ok());

        settings.live_boot.entries[0].kernel = "file:///vmlinuz".into();
        assert!(
            settings.validate().is_err(),
            "only http(s) kernel URLs are bootable"
        );

        settings.live_boot.entries[0].kernel = "http://mirror/ubuntu/vmlinuz".into();
        settings.live_boot.entries = vec![];
        for _ in 0..=LiveBootConfig::MAX_ENTRIES {
            settings.live_boot.entries.push(LiveBootEntry {
                label: "x".into(),
                kernel: "http://mirror/k".into(),
                ..LiveBootEntry::default()
            });
        }
        assert!(
            settings.validate().is_err(),
            "an unbounded menu is rejected"
        );
    }

    #[test]
    fn lifecycle_rejects_unsafe_delays() {
        for delay in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!(1441),
        ] {
            assert!(serde_json::from_value::<Settings>(serde_json::json!({"client_lifecycle": {"non_persistent_reset_delay_minutes": delay}})).is_err());
        }
    }

    #[test]
    fn boot_file_servers_follow_the_server_address_unless_set_apart() {
        let mut previous = Settings::default();
        previous.http.server_ip = "192.0.2.60".into();
        let mut settings = previous.clone();
        settings.server.ip_address = "192.0.2.50".into();
        settings.follow_server_address(&previous);
        assert_eq!(settings.tftp.server_ip, "192.0.2.50");
        assert_eq!(settings.http.server_ip, "192.0.2.60");

        // Chosen in the same save, even though it is the old server address.
        settings.http.server_ip = previous.server.ip_address.clone();
        settings.follow_server_address(&previous);
        assert_eq!(settings.http.server_ip, previous.server.ip_address);
    }

    #[test]
    fn partial_legacy_network_config_inherits_production_defaults() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "server": { "interface": "eno9", "ip_address": "10.20.0.10" },
            "dhcp": { "start_ip": "10.20.0.100", "end_ip": "10.20.0.200" }
        }))
        .expect("partial legacy settings should remain readable");

        assert_eq!(settings.server.interface, vec!["eno9"]);
        assert_eq!(settings.server.ip_address, "10.20.0.10");
        assert_eq!(settings.server.netmask, "255.255.255.0");
        assert_eq!(settings.dhcp.start_ip, "10.20.0.100");
        assert_eq!(settings.dhcp.end_ip, "10.20.0.200");
        assert_eq!(settings.dhcp.boot_file_uefi64, "snponly.efi");
    }

    #[test]
    fn settings_reject_unmanaged_boot_roots() {
        let mut settings = Settings::default();
        settings.http.root_dir = "/etc".to_string();
        assert!(settings.validate().is_err());
    }

    #[test]
    fn installer_media_upload_limit_defaults_and_rejects_zero() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(
            settings.installer_media.max_upload_bytes,
            8 * 1024 * 1024 * 1024
        );
        assert!(
            settings.installer_media.request_body_limit()
                > settings.installer_media.max_upload_bytes
        );

        let invalid: Settings = serde_json::from_value(serde_json::json!({
            "installer_media": { "max_upload_bytes": 0 }
        }))
        .unwrap();
        assert!(invalid.validate().is_err());

        let oversized: Settings = serde_json::from_value(serde_json::json!({
            "installer_media": { "max_upload_bytes": usize::MAX }
        }))
        .unwrap();
        assert!(oversized.validate().is_err());
    }

    #[test]
    fn windows_servicing_worker_profile_roundtrips_without_passwords() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "windows_servicing": {
                "worker_host": "192.0.2.50",
                "worker_username": "Administrator",
                "helper_executable_path": "C:\\\\Program Files\\\\Diskless Manager\\\\diskless-windows-servicer.exe",
                "iscsi_portal": "192.0.2.1",
                "report_server_url": "http://192.0.2.1:8080"
            }
        }))
        .unwrap();

        assert!(settings.validate().is_ok());
        let encoded = serde_json::to_value(&settings).unwrap();
        let profile = &encoded["windows_servicing"];
        assert_eq!(profile["worker_host"], "192.0.2.50");
        assert_eq!(profile["worker_username"], "Administrator");
        assert_eq!(profile["iscsi_portal"], "192.0.2.1");
        assert!(profile.get("password").is_none());
        assert_eq!(
            serde_json::from_value::<Settings>(encoded)
                .unwrap()
                .windows_servicing
                .worker_host,
            "192.0.2.50"
        );
    }

    #[test]
    fn legacy_settings_have_an_unconfigured_windows_worker_profile() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert!(!settings.windows_servicing.is_configured());
    }
}
