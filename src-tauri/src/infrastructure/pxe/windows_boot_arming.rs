//! Conservative offline Windows SYSTEM hive arming.
//!
//! This module separates driver installation from boot arming. Driver packages are
//! installed by DISM; this armer only changes registry values for services that already
//! exist in the target Windows installation or have a validated, DISM-staged INF profile.
//!
//! The mutation path uses Windows' own registry loader (reg.exe load/unload) instead
//! of rewriting REGF cells directly. Missing services require validated INF profiles; it never copies
//! driver binaries and never deletes registry transaction logs. CriticalDeviceDatabase
//! entries are written only when the caller supplies an explicit
//! `critical_device_boot_nic` entry for the machine's exact Boot NIC IDs.

// This file is included by the helper crate, whose feature set differs from the server crate.
#![allow(unexpected_cfgs)]

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const NET_CLASS_GUID: &str = "{4d36e972-e325-11ce-bfc1-08002be10318}";
/// Device setup class GUID for network adapters, required by
/// CriticalDeviceDatabase entries that start a boot NIC before PnP.
#[cfg_attr(feature = "windows-servicer", allow(dead_code))]
pub const NETWORK_ADAPTER_CLASS_GUID: &str = NET_CLASS_GUID;
const SERVICE_KERNEL_DRIVER: u32 = 0x0000_0001;
const SERVICE_FILE_SYSTEM_DRIVER: u32 = 0x0000_0002;
const CM_SERVICE_NETWORK_BOOT_LOAD: u32 = 0x0000_0001;

/// BootFlags observed on the driver of the adapter carrying the Windows system disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootNicDriverFlags {
    pub service: String,
    pub flags: u32,
}

impl BootNicDriverFlags {
    pub fn network_boot_enabled(&self) -> bool {
        self.flags & CM_SERVICE_NETWORK_BOOT_LOAD != 0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootNicCriticalDevice {
    pub service: String,
    #[serde(default)]
    pub class_guid: Option<String>,
    pub hardware_ids: Vec<String>,
}

/// Resolve one observed PCI adapter to the service supplied by its selected
/// complete driver package. Prefer subsystem IDs when selecting the package,
/// and keep an observed vendor/device fallback when that package declares it.
#[cfg(not(feature = "windows-servicer"))]
pub fn critical_device_for_boot_nic(
    catalog: &[super::NetworkDriverPackage],
    selected_ids: &[String],
    boot_nic_ids: &[String],
) -> Option<BootNicCriticalDevice> {
    let pci_ids: Vec<String> = boot_nic_ids
        .iter()
        .map(|id| id.trim().to_string())
        .map(|id| {
            id.rsplit_once('\\')
                .filter(|(hardware_id, _)| {
                    hardware_id.to_ascii_uppercase().starts_with("PCI\\VEN_")
                        && hardware_id.to_ascii_uppercase().contains("&DEV_")
                })
                .map(|(hardware_id, _)| hardware_id.to_string())
                .unwrap_or(id)
        })
        .filter(|id| {
            let id = id.to_ascii_uppercase();
            id.starts_with("PCI\\") && id.contains("VEN_") && id.contains("DEV_")
        })
        .collect();
    let subsystem_ids: Vec<String> = pci_ids
        .iter()
        .filter(|id| id.to_ascii_uppercase().contains("SUBSYS_"))
        .cloned()
        .collect();
    let hardware_ids = if subsystem_ids.is_empty() {
        &pci_ids
    } else {
        &subsystem_ids
    };
    if hardware_ids.is_empty() {
        return None;
    }
    // Selection order can be a sorted set of package UUIDs. Rank the INF
    // models themselves so a generic NIC cannot displace a board-specific one.
    let package = selected_ids
        .iter()
        .filter_map(|id| catalog.iter().find(|package| &package.id == id))
        .filter_map(|package| {
            let rank = package
                .hardware_ids
                .iter()
                .map(|id| (true, id))
                .chain(package.compatible_ids.iter().map(|id| (false, id)))
                .filter(|(_, id)| {
                    hardware_ids
                        .iter()
                        .any(|observed| super::pnp_id_matches(id, observed))
                })
                .map(|(primary, id)| super::windows_inf::model_rank(primary, id))
                .max()?;
            Some((rank, package))
        })
        .max_by(|(a, left), (b, right)| a.cmp(b).then_with(|| right.id.cmp(&left.id)))?
        .1;
    let mut associated_services = package
        .associated_service_names
        .iter()
        .map(|service| service.trim())
        .filter(|service| !service.is_empty())
        .collect::<Vec<_>>();
    associated_services.sort_by_key(|service| service.to_ascii_lowercase());
    associated_services.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    let mut services = package
        .service_names
        .iter()
        .map(|service| service.trim())
        .filter(|service| !service.is_empty())
        .collect::<Vec<_>>();
    services.sort_by_key(|service| service.to_ascii_lowercase());
    services.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    let service = match associated_services.as_slice() {
        [service] => (*service).to_string(),
        [] if services.len() == 1 => services[0].to_string(),
        [] if services.is_empty() && package.inf_files.len() == 1 => package
            .service_name
            .as_deref()
            .map(str::trim)
            .filter(|service| !service.is_empty())?
            .to_string(),
        _ => return None,
    };
    let mut hardware_ids = hardware_ids.clone();
    if !subsystem_ids.is_empty() {
        hardware_ids.extend(pci_ids.into_iter().filter(|id| {
            id.split('&').count() == 2
                && subsystem_ids
                    .iter()
                    .any(|specific| super::pnp_id_matches(id, specific))
                && package
                    .hardware_ids
                    .iter()
                    .chain(&package.compatible_ids)
                    .any(|candidate| super::pnp_id_matches(candidate, id))
        }));
    }
    Some(BootNicCriticalDevice {
        service,
        class_guid: Some(NETWORK_ADAPTER_CLASS_GUID.to_string()),
        hardware_ids,
    })
}

/// Build the same strict boot contract for a single WinPE-adapted client or a
/// shared image covering several inventoried clients.
#[cfg(not(feature = "windows-servicer"))]
pub fn boot_arm_config_for_nics(
    catalog: &[super::NetworkDriverPackage],
    selected_ids: &[String],
    boot_nic_groups: &[Vec<String>],
) -> Result<WindowsBootArmConfig> {
    if boot_nic_groups.is_empty() || boot_nic_groups.iter().any(Vec::is_empty) {
        bail!("at least one non-empty Boot NIC hardware-ID group is required");
    }
    let mut config = WindowsBootArmConfig {
        require_boot_nic_binding: true,
        disable_task_offload: true,
        stabilize_nic_driver_defaults: true,
        ..Default::default()
    };
    let mut groups = BTreeSet::new();
    let mut devices = BTreeSet::new();
    let mut services_by_id = BTreeMap::<String, String>::new();
    for group in boot_nic_groups {
        let ids = super::normalize_hardware_ids(group)
            .map_err(|error| anyhow::anyhow!("invalid Boot NIC hardware ID: {error}"))?;
        if ids.is_empty() {
            bail!("Boot NIC hardware-ID group is empty");
        }
        let critical = critical_device_for_boot_nic(catalog, selected_ids, &ids);
        let expected = critical
            .as_ref()
            .map(|entry| entry.hardware_ids.clone())
            .unwrap_or(ids);
        let mut group_key = expected
            .iter()
            .map(|id| id.to_ascii_lowercase())
            .collect::<Vec<_>>();
        group_key.sort();
        if !groups.insert(group_key.join(",")) {
            continue;
        }
        config
            .expected_boot_nic_ids
            .extend(expected.iter().cloned());
        config.expected_boot_nic_groups.push(expected.clone());
        if let Some(critical) = critical {
            let mut mapping_ids = critical
                .hardware_ids
                .iter()
                .map(|id| id.to_ascii_lowercase())
                .collect::<Vec<_>>();
            mapping_ids.sort();
            let mapping_key = format!(
                "{}:{}",
                critical.service.to_ascii_lowercase(),
                mapping_ids.join(",")
            );
            if !devices.insert(mapping_key) {
                continue;
            }
            for id in &critical.hardware_ids {
                let id_key = id.to_ascii_lowercase();
                if let Some(service) =
                    services_by_id.insert(id_key.clone(), critical.service.clone())
                {
                    if !service.eq_ignore_ascii_case(&critical.service) {
                        bail!("conflicting boot NIC driver services for {id_key}");
                    }
                }
            }
            config.critical_device_boot_nics.push(critical);
        }
    }
    config
        .expected_boot_nic_ids
        .sort_by_key(|id| id.to_ascii_lowercase());
    config
        .expected_boot_nic_ids
        .dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    Ok(config)
}

/// Where the target client's PCI device identity is written.
#[cfg(not(feature = "windows-servicer"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootNicIdentitySource {
    /// Offline servicing must find or stage the exact instance in the hive.
    OfflineHive,
    /// WinPE can read the running adapter; the offline plan may lack a donor.
    LiveWinPe,
}

/// Build the boot contract for one client, including that client's own PnP
/// device instance paths.
///
/// A driver family is not a machine identity: two clients with the same INF and
/// hardware IDs still enumerate at different PCI locations, so the image must
/// be armed for the exact instance the target board reports. The instance list
/// is validated against the supplied Boot NIC groups, so a revision can never
/// carry another client's device identity, and it feeds
/// [`boot_arm_policy_digest`], which makes the revision hash client-specific.
#[cfg(not(feature = "windows-servicer"))]
pub fn boot_arm_config_for_client(
    catalog: &[super::NetworkDriverPackage],
    selected_ids: &[String],
    boot_nic_groups: &[Vec<String>],
    boot_nic_instances: &[String],
    identity_source: BootNicIdentitySource,
) -> Result<WindowsBootArmConfig> {
    let mut config = boot_arm_config_for_nics(catalog, selected_ids, boot_nic_groups)?;
    config.expected_boot_nic_instances =
        normalize_boot_nic_instances(boot_nic_instances, &config.expected_boot_nic_groups)?;
    config.require_boot_nic_identity = identity_source == BootNicIdentitySource::OfflineHive;
    Ok(config)
}

/// Normalize, bound and cross-check PnP device instance paths.
///
/// Every instance must match at least one hardware ID of the groups it is
/// armed for. An unrelated instance means the request mixed one client's
/// identity with another client's NIC set, and the plan fails instead of
/// publishing a revision nobody can boot.
#[cfg(not(feature = "windows-servicer"))]
fn normalize_boot_nic_instances(
    instances: &[String],
    groups: &[Vec<String>],
) -> Result<Vec<String>> {
    let mut normalized: Vec<String> = Vec::new();
    for instance in instances {
        let clean = instance.trim().trim_matches('"').replace('/', "\\");
        if clean.is_empty()
            || clean.len() > 200
            || clean.split('\\').count() != 3
            || !clean.chars().all(|character| {
                character.is_ascii_alphanumeric()
                    || matches!(character, '\\' | '&' | '_' | '-' | '.' | '{' | '}')
            })
        {
            bail!("invalid Boot NIC instance ID: '{instance}'");
        }
        let armed_ids: Vec<String> = groups.iter().flatten().cloned().collect();
        if !instance_matches_group(&clean, &armed_ids) {
            bail!(
                "Boot NIC instance '{clean}' does not match any armed Boot NIC hardware ID; refusing to arm this client's identity for another adapter"
            );
        }
        if !normalized
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&clean))
        {
            normalized.push(clean);
        }
    }
    normalized.sort_by_key(|id| id.to_ascii_lowercase());
    Ok(normalized)
}

/// `PCI\VEN_..&DEV_..\4&..&0&..` keeps its hardware-ID prefix.
fn instance_hardware_portion(instance: &str) -> &str {
    match instance.rsplit_once('\\') {
        Some((hardware, suffix)) if hardware.contains('\\') && !suffix.is_empty() => hardware,
        _ => instance,
    }
}

/// True when one device instance path belongs to a set of armed hardware IDs.
///
/// A generic armed ID (`PCI\VEN_..&DEV_..`) covers an instance whose hardware
/// portion carries extra `SUBSYS`/`REV` qualifiers, because Windows reports the
/// most specific ID first and the instance is still the same board.
fn instance_matches_group(instance: &str, hardware_ids: &[String]) -> bool {
    let observed = instance.trim().replace('/', "\\").to_ascii_lowercase();
    let hardware = instance_hardware_portion(&observed).to_ascii_lowercase();
    hardware_ids.iter().any(|id| {
        let id = id.trim().to_ascii_lowercase().replace('/', "\\");
        !id.is_empty()
            && (hardware == id
                || hardware
                    .strip_prefix(&id)
                    .is_some_and(|rest| rest.starts_with('&'))
                || observed
                    .strip_prefix(&id)
                    .is_some_and(|rest| rest.starts_with('&') || rest.starts_with('\\')))
    })
}

/// True when two PCI hardware IDs name the same device even though Windows
/// enumerated it with more (or fewer) qualifiers than the client reported.
/// A shorter ID only matches at an `&` segment boundary, so vendor/device
/// families are never conflated with a different device.
fn device_ids_match(left: &str, right: &str) -> bool {
    let left = left.trim().to_ascii_lowercase();
    let right = right.trim().to_ascii_lowercase();
    !left.is_empty()
        && !right.is_empty()
        && (left == right
            || left
                .strip_prefix(&right)
                .is_some_and(|rest| rest.starts_with('&'))
            || right
                .strip_prefix(&left)
                .is_some_and(|rest| rest.starts_with('&')))
}

/// Device key below `Enum\PCI` for one instance path, or `None` when the value
/// is a bare hardware ID.
fn enum_device_key(instance: &str) -> Option<&str> {
    let (bus, rest) = instance.split_once('\\')?;
    if !bus.eq_ignore_ascii_case("PCI") || !rest.contains('\\') {
        return None;
    }
    Some(rest)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowsBootArmConfig {
    #[serde(default)]
    pub allow_dirty_hive: bool,
    #[serde(default = "default_true")]
    pub increase_disk_timeout: bool,
    #[serde(default)]
    pub disable_task_offload: bool,
    #[serde(default)]
    pub disable_crash_dump: bool,
    #[serde(default)]
    pub clear_paging_files: bool,
    /// Disable the Windows Filtering Platform lightweight filter, which is not
    /// boot-start or paging-I/O compatible and breaks iSCSI boot when it is
    /// bound to the boot NIC (KB976042).
    #[serde(default = "default_true")]
    pub disable_wfp_lwf: bool,
    /// Expected boot NIC hardware IDs. When non-empty, the plan checks that
    /// the image can start this NIC without disk-based PnP (existing Enum
    /// device instance or CriticalDeviceDatabase entry) and warns otherwise.
    #[serde(default)]
    pub expected_boot_nic_ids: Vec<String>,
    /// Alternative IDs for each known Boot NIC. A shared image must have a
    /// boot binding for every client adapter, while any one ID can identify it.
    #[serde(default)]
    pub expected_boot_nic_groups: Vec<Vec<String>>,
    /// Turn the boot-NIC binding check above into a hard error instead of a
    /// warning.
    #[serde(default)]
    pub require_boot_nic_binding: bool,
    /// Opt-in: create CriticalDeviceDatabase entries for the boot NIC so the
    /// kernel can start it before the iSCSI boot volume is available.
    #[serde(default)]
    pub critical_device_boot_nic: Option<BootNicCriticalDevice>,
    /// Additional adapter bindings for images shared by clients with different NICs.
    #[serde(default)]
    pub critical_device_boot_nics: Vec<BootNicCriticalDevice>,
    /// Require the plan to stage the client's own device instance into the
    /// image. Offline-only servicing sets this because there is no live
    /// adapter to copy. WinPE leaves it off: `install.ps1` writes the live
    /// identity even when DISM installed the driver package on the volume.
    #[serde(default)]
    pub require_boot_nic_identity: bool,
    /// Exact PnP device instance paths the target client reported for its Boot
    /// NICs (for example `PCI\VEN_10EC&DEV_8125&SUBSYS_..\4&11583659&0&10`).
    ///
    /// This is the client's own board and slot identity, not a driver family.
    /// It is part of [`boot_arm_policy_digest`], so a revision armed for one
    /// client is never reused for another, and the plan reports a device
    /// instance only when this exact path exists in the image.
    #[serde(default)]
    pub expected_boot_nic_instances: Vec<String>,
    /// Write conservative Realtek 8125 stability defaults into the selected
    /// NIC service's `Parameters` key. A CDDB-started NIC has no adapter
    /// instance, so the driver falls back to service-level parameters; the
    /// values mirror a known-good locally-bound instance (EEE, Green
    /// Ethernet, interrupt moderation, latest-generation offloads, and
    /// selective suspend disabled) that does not drop iSCSI boot sessions.
    #[serde(default)]
    pub stabilize_nic_driver_defaults: bool,
    /// SHA-256 of the driver INF a saved card was set up with. Decides between
    /// several drivers in the image that support the same Boot NIC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_driver_inf_sha256: Option<String>,
}

impl WindowsBootArmConfig {
    fn critical_devices(&self) -> impl Iterator<Item = &BootNicCriticalDevice> {
        self.critical_device_boot_nic
            .iter()
            .chain(&self.critical_device_boot_nics)
    }

    pub(super) fn expected_nic_groups(&self) -> &[Vec<String>] {
        if self.expected_boot_nic_groups.is_empty() {
            std::slice::from_ref(&self.expected_boot_nic_ids)
        } else {
            &self.expected_boot_nic_groups
        }
    }
}

impl Default for WindowsBootArmConfig {
    fn default() -> Self {
        Self {
            allow_dirty_hive: false,
            increase_disk_timeout: true,
            disable_task_offload: false,
            disable_crash_dump: false,
            clear_paging_files: false,
            disable_wfp_lwf: true,
            expected_boot_nic_ids: Vec::new(),
            expected_boot_nic_groups: Vec::new(),
            require_boot_nic_binding: false,
            critical_device_boot_nic: None,
            critical_device_boot_nics: Vec::new(),
            expected_boot_nic_instances: Vec::new(),
            require_boot_nic_identity: false,
            stabilize_nic_driver_defaults: false,
            boot_driver_inf_sha256: None,
        }
    }
}

/// Canonical summary of the arming decisions that change registry outcomes.
///
/// Driver revision identity must cover the arm policy: a revision serviced
/// without DisableTaskOffload is not the same boot contract as one serviced
/// with it, so the two must never be reused for each other. Only fields
/// that alter the plan are summarized; NIC and package identity are already
/// part of the revision hash separately.
#[cfg_attr(feature = "windows-servicer", allow(dead_code))]
pub fn boot_arm_policy_digest(config: &WindowsBootArmConfig) -> String {
    let flag = |value: bool| if value { "1" } else { "0" };
    let mut cddb_entries = config
        .critical_devices()
        .map(|entry| {
            let mut ids = entry
                .hardware_ids
                .iter()
                .map(|id| id.to_ascii_lowercase())
                .collect::<Vec<_>>();
            ids.sort();
            format!(
                "{}:{}:{}",
                entry.service.to_ascii_lowercase(),
                entry.class_guid.as_deref().unwrap_or_default(),
                ids.join(",")
            )
        })
        .collect::<Vec<_>>();
    cddb_entries.sort();
    let mut nic_groups = config
        .expected_boot_nic_groups
        .iter()
        .map(|group| {
            let mut ids = group
                .iter()
                .map(|id| id.to_ascii_lowercase())
                .collect::<Vec<_>>();
            ids.sort();
            ids.join(",")
        })
        .collect::<Vec<_>>();
    nic_groups.sort();
    // The client's own device instance paths are part of the boot contract:
    // two machines can share one INF and one hardware-ID family while sitting
    // at different PCI locations, and only the machine whose instance the
    // image was armed for is the intended target of that revision.
    let mut nic_instances = config
        .expected_boot_nic_instances
        .iter()
        .map(|id| id.trim().to_ascii_lowercase())
        .collect::<Vec<_>>();
    nic_instances.sort();
    format!(
        "disk_timeout={};task_offload={};crash_dump={};paging_files={};wfp_lwf={};cddb={};nic_groups={};nic_instances={};nic_stability={};nic_identity_policy=2;network_boot_policy=3",
        flag(config.increase_disk_timeout),
        flag(config.disable_task_offload),
        flag(config.disable_crash_dump),
        flag(config.clear_paging_files),
        flag(config.disable_wfp_lwf),
        cddb_entries.join("|"),
        nic_groups.join("|"),
        nic_instances.join("|"),
        flag(config.stabilize_nic_driver_defaults),
    )
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum RegistryArmValue {
    Dword(u32),
    String(String),
    ExpandString(String),
    MultiString(Vec<String>),
    /// Raw registry bytes with an explicit REG_* kind (e.g. REG_BINARY=3,
    /// REG_QWORD=11, or DEVPROP types used by Enum device properties).
    Raw {
        kind: u32,
        bytes: Vec<u8>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryArmChange {
    pub key: String,
    pub name: String,
    pub value: RegistryArmValue,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowsBootInventory {
    pub active_control_set: String,
    pub native_nic_services: Vec<String>,
    #[serde(default)]
    pub selected_nic_services: Vec<String>,
    pub existing_services: Vec<String>,
    pub driver_services: Vec<String>,
    #[serde(default)]
    pub driver_boot_flags: BTreeMap<String, u32>,
    #[serde(default)]
    pub netadaptercx_nic_services: BTreeSet<String>,
    #[serde(default)]
    pub netadaptercx_has_group: bool,
    pub hive_dirty: bool,
    #[serde(default)]
    pub msiscsi_image_path: Option<String>,
    #[serde(default)]
    pub wfp_lwf_start: Option<u32>,
    /// `Services\WFPLWFS\StartOverride` value `0`. PnP applies it in place
    /// of `Start`, so a filter with `Start=4` can still boot-start.
    #[serde(default)]
    pub wfp_lwf_start_override: Option<u32>,
    #[serde(default)]
    pub enum_pci_devices: Vec<String>,
    /// Concrete PCI device instance paths (`<hardware ID>\<instance>`), without
    /// the `PCI\` bus prefix and lowercased. `enum_pci_devices` only holds the
    /// hardware-ID component, so it cannot tell this client's installed
    /// adapter from a same-family sibling at another PCI location.
    #[serde(default)]
    pub enum_pci_instance_paths: Vec<String>,
    /// Services keyed by lowercased PCI instance path, without the bus prefix.
    #[serde(default)]
    pub enum_pci_services: BTreeMap<String, BTreeSet<String>>,
    /// Network-class driver key (`{4d36e972-...}\0001`) per PCI instance path.
    #[serde(default)]
    pub enum_pci_driver_classes: BTreeMap<String, String>,
    #[serde(default)]
    pub critical_device_database: Vec<ExistingCriticalDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExistingCriticalDevice {
    pub key: String,
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub class_guid: Option<String>,
}

/// Strongest binding the offline image already holds for one Boot NIC group.
///
/// `DeviceInstance` and `CriticalDeviceDatabase` can start the NIC before
/// disk-based PnP runs. `ClassBinding` proves the image has a network-class
/// adapter for the driver service, but a class entry alone does not bind this
/// hardware ID at boot, so it does not satisfy `require_boot_nic_binding`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BootNicBindingState {
    /// `Enum\PCI` already records this NIC's hardware IDs.
    DeviceInstance,
    /// A `CriticalDeviceDatabase` entry maps the IDs to a registered NIC driver.
    CriticalDeviceDatabase,
    /// Only a network-class adapter instance exists for the driver service.
    ClassBinding,
    /// No device instance, class binding or CDDB entry covers these IDs.
    Missing,
}

/// What one Windows image can do for one client's Boot NIC hardware-ID group.
///
/// This is the diagnostic form of the boot-NIC gate: the same evidence decides
/// the gate, but the report keeps each mechanism separate so an administrator
/// can tell a device instance from a class binding from a
/// `CriticalDeviceDatabase` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootNicBindingReport {
    /// The hardware IDs this report covers; one entry per inventoried client
    /// for a shared image, or the single Boot NIC for a per-client revision.
    pub hardware_ids: Vec<String>,
    /// Matching `Enum\PCI` entries, without the `PCI\` prefix.
    #[serde(default)]
    pub enum_pci_keys: Vec<String>,
    /// Network-class services bound in the image for this NIC's driver package.
    #[serde(default)]
    pub class_binding_services: Vec<String>,
    /// Existing `CriticalDeviceDatabase` keys that pass the arm-time checks.
    #[serde(default)]
    pub critical_device_database_keys: Vec<String>,
    /// Whether this plan writes a `CriticalDeviceDatabase` entry for these IDs.
    /// A planned entry starts the NIC at boot even when `state` is only a
    /// class binding, and it becomes a `critical_device_database` state on the
    /// next inspection.
    #[serde(default)]
    pub planned_critical_device_database: bool,
    /// Device instance paths of the target client that belong to this group.
    /// Empty for a plan that carries no client identity.
    #[serde(default)]
    pub instance_ids: Vec<String>,
    pub state: BootNicBindingState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowsBootArmPlan {
    pub active_control_set: String,
    pub native_nic_services: Vec<String>,
    #[serde(default)]
    pub selected_nic_services: Vec<String>,
    pub hive_dirty: bool,
    pub changes: Vec<RegistryArmChange>,
    pub warnings: Vec<String>,
    /// Per-Boot-NIC binding diagnostic. Empty when the caller supplies no
    /// expected Boot NIC hardware IDs.
    #[serde(default)]
    pub boot_nic_bindings: Vec<BootNicBindingReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowsBootArmResult {
    pub system_hive: String,
    pub plan: WindowsBootArmPlan,
    pub applied: bool,
}

#[derive(Debug, Clone)]
pub struct WindowsBootArmer {
    reg: PathBuf,
}

impl WindowsBootArmer {
    pub fn new() -> Result<Self> {
        let reg = find_command("reg.exe")
            .or_else(|| find_command("reg"))
            .ok_or_else(|| anyhow::anyhow!(
                "Windows registry tool was not found; offline SYSTEM arming must run in a Windows servicing environment"
            ))?;
        Ok(Self { reg })
    }

    pub fn with_reg(path: impl Into<PathBuf>) -> Self {
        Self { reg: path.into() }
    }

    /// Inspect the running OS without loading or modifying its SYSTEM hive.
    /// Only the Windows client helper uses this entry point.
    pub fn inspect_running(&self, services: &[String]) -> Result<WindowsBootInventory> {
        anyhow::ensure!(cfg!(windows), "local boot preparation requires Windows");
        for service in services {
            validate_service_name(service)?;
        }
        self.inspect_loaded(
            "HKLM\\SYSTEM",
            false,
            services,
            std::env::var_os("SystemRoot").as_deref().map(Path::new),
        )
    }

    pub fn inspect(&self, system_hive: &Path) -> Result<WindowsBootInventory> {
        self.inspect_with_services(system_hive, &[])
    }

    pub fn inspect_with_services(
        &self,
        system_hive: &Path,
        services: &[String],
    ) -> Result<WindowsBootInventory> {
        self.inspect_with_policy(system_hive, services, false)
    }

    pub fn inspect_with_policy(
        &self,
        system_hive: &Path,
        services: &[String],
        allow_dirty_hive: bool,
    ) -> Result<WindowsBootInventory> {
        for service in services {
            validate_service_name(service)?;
        }
        self.with_offline_hive(system_hive, allow_dirty_hive, |mount, dirty| {
            self.inspect_loaded(mount, dirty, services, system_hive.ancestors().nth(3))
        })
    }

    pub(super) fn installed_driver_paths(
        &self,
        system_hive: &Path,
        services: BTreeSet<String>,
        allow_dirty_hive: bool,
    ) -> Result<BTreeMap<String, String>> {
        self.with_offline_hive(system_hive, allow_dirty_hive, |mount, _| {
            let current = self.query_dword(&format!("{mount}\\Select"), "Current")?;
            let default = self.query_dword(&format!("{mount}\\Select"), "Default")?;
            let Some(current) =
                current.filter(|value| (1..=999).contains(value) && Some(*value) == default)
            else {
                return Ok(BTreeMap::new());
            };
            let mut paths = BTreeMap::new();
            for service in services {
                if validate_service_name(&service).is_err() {
                    continue;
                }
                let key = format!("{mount}\\ControlSet{current:03}\\Services\\{service}");
                if self.query_dword(&key, "Type")? != Some(SERVICE_KERNEL_DRIVER) {
                    continue;
                }
                let output = self.query(&["query", &key, "/v", "ImagePath"])?;
                if output.status.success() {
                    if let Some(path) =
                        String::from_utf8_lossy(&output.stdout)
                            .lines()
                            .find_map(|line| {
                                parse_reg_value(line, "REG_EXPAND_SZ")
                                    .or_else(|| parse_reg_value(line, "REG_SZ"))
                            })
                    {
                        paths.insert(service, path.to_owned());
                    }
                }
            }
            Ok(paths)
        })
    }

    fn with_offline_hive<T>(
        &self,
        system_hive: &Path,
        allow_dirty_hive: bool,
        operation: impl FnOnce(&str, bool) -> Result<T>,
    ) -> Result<T> {
        validate_system_hive(system_hive)?;
        let dirty = hive_is_dirty(system_hive)?;
        if dirty && !allow_dirty_hive {
            bail!("SYSTEM hive is dirty; refusing to load it without allow_dirty_hive");
        }
        let mount = offline_mount_name();

        self.load_hive(&mount, system_hive)?;
        let result = operation(&mount, dirty);
        let unload = self.unload_hive(&mount);

        match (result, unload) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), Ok(())) => Err(error),
            (Ok(_), Err(error)) => Err(error),
            (Err(primary), Err(cleanup)) => Err(primary.context(format!(
                "additionally failed to unload offline SYSTEM hive: {cleanup:#}"
            ))),
        }
    }

    pub fn plan(
        &self,
        system_hive: &Path,
        config: &WindowsBootArmConfig,
    ) -> Result<WindowsBootArmPlan> {
        let inventory = self.inspect_with_policy(system_hive, &[], config.allow_dirty_hive)?;
        build_plan(&inventory, config)
    }

    pub fn arm(
        &self,
        system_hive: &Path,
        config: &WindowsBootArmConfig,
        apply: bool,
    ) -> Result<WindowsBootArmResult> {
        self.arm_with_services(system_hive, config, apply, &[])
    }

    pub fn arm_with_services(
        &self,
        system_hive: &Path,
        config: &WindowsBootArmConfig,
        apply: bool,
        selected_services: &[String],
    ) -> Result<WindowsBootArmResult> {
        self.arm_with_profiles(system_hive, config, apply, selected_services, &[])
    }

    pub fn arm_with_profiles(
        &self,
        system_hive: &Path,
        config: &WindowsBootArmConfig,
        apply: bool,
        selected_services: &[String],
        profiles: &[super::windows_inf::InfBootService],
    ) -> Result<WindowsBootArmResult> {
        for service in selected_services {
            validate_service_name(service)?;
        }
        let allow_dirty = config.allow_dirty_hive;
        let plan = self.with_offline_hive(system_hive, allow_dirty, |mount, dirty| {
            let windows = system_hive.ancestors().nth(3);
            let mut inventory = self.inspect_loaded(mount, dirty, selected_services, windows)?;
            let mut reflected = Vec::new();
            for profile in profiles {
                validate_service_name(&profile.name)?;
                if inventory
                    .existing_services
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(&profile.name))
                {
                    continue;
                }
                if !selected_services
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(&profile.name))
                {
                    bail!("service reflection must match a selected NIC");
                }
                if !profile.binary.starts_with("\\SystemRoot\\System32\\")
                    || profile.binary.contains("..")
                    || profile.binary.contains('%')
                {
                    bail!(
                        "service binary must be verified inside the offline Windows installation"
                    );
                }
                let key = format!(
                    "{}\\Services\\{}",
                    inventory.active_control_set, profile.name
                );
                let reason = "reflect missing kernel service from the DISM-staged driver INF";
                push_dword(&mut reflected, key.clone(), "Type", 1, reason);
                push_dword(
                    &mut reflected,
                    key.clone(),
                    "ErrorControl",
                    profile.error_control,
                    reason,
                );
                reflected.push(RegistryArmChange {
                    key: key.clone(),
                    name: "ImagePath".into(),
                    value: RegistryArmValue::String(profile.binary.clone()),
                    reason: reason.into(),
                });
                for (name, value) in [
                    ("DisplayName", &profile.display_name),
                    ("Description", &profile.description),
                ] {
                    if let Some(value) = value {
                        reflected.push(RegistryArmChange {
                            key: key.clone(),
                            name: name.into(),
                            value: RegistryArmValue::String(value.clone()),
                            reason: reason.into(),
                        });
                    }
                }
                if let Some(group) = &profile.group {
                    reflected.push(RegistryArmChange {
                        key: key.clone(),
                        name: "Group".into(),
                        value: RegistryArmValue::String(group.clone()),
                        reason: reason.into(),
                    });
                }
                if !profile.dependencies.is_empty() {
                    reflected.push(RegistryArmChange {
                        key: key.clone(),
                        name: "DependOnService".into(),
                        value: RegistryArmValue::MultiString(profile.dependencies.clone()),
                        reason: reason.into(),
                    });
                }
                for (name, value) in &profile.event_log {
                    let value = match value {
                        super::windows_inf::InfServiceValue::ExpandString(v) => {
                            RegistryArmValue::ExpandString(v.clone())
                        }
                        super::windows_inf::InfServiceValue::Dword(v) => {
                            RegistryArmValue::Dword(*v)
                        }
                        _ => bail!("unsupported event-log value type"),
                    };
                    reflected.push(RegistryArmChange {
                        key: format!(
                            "{}\\Services\\EventLog\\System\\{}",
                            inventory.active_control_set, profile.name
                        ),
                        name: name.clone(),
                        value,
                        reason: reason.into(),
                    });
                }
                for (subkey, name, value) in &profile.parameters {
                    use super::windows_inf::InfServiceValue;
                    let value = match value {
                        InfServiceValue::String(v) => RegistryArmValue::String(v.clone()),
                        InfServiceValue::ExpandString(_) => {
                            bail!("expandable strings are only supported for event logging")
                        }
                        InfServiceValue::Dword(v) => RegistryArmValue::Dword(*v),
                        InfServiceValue::MultiString(v) => RegistryArmValue::MultiString(v.clone()),
                    };
                    reflected.push(RegistryArmChange {
                        key: if subkey.is_empty() {
                            key.clone()
                        } else {
                            format!("{key}\\{subkey}")
                        },
                        name: name.clone(),
                        value,
                        reason: reason.into(),
                    });
                }
                if uses_netadaptercx(windows, &profile.binary)? {
                    inventory
                        .netadaptercx_nic_services
                        .insert(profile.name.to_ascii_lowercase());
                }
                inventory.existing_services.push(profile.name.clone());
                inventory.driver_services.push(profile.name.clone());
                inventory
                    .driver_boot_flags
                    .insert(profile.name.to_ascii_lowercase(), profile.boot_flags);
            }
            let mut plan = build_plan(&inventory, config)?;
            reflected.append(&mut plan.changes);
            plan.changes = reflected;
            if apply {
                for change in &plan.changes {
                    self.apply_change(mount, change)?;
                }
                self.verify_dword_changes(mount, &plan.changes)?;
            }
            Ok(plan)
        })?;

        Ok(WindowsBootArmResult {
            system_hive: system_hive.display().to_string(),
            plan,
            applied: apply,
        })
    }

    fn inspect_loaded(
        &self,
        mount: &str,
        dirty: bool,
        selected_services: &[String],
        windows: Option<&Path>,
    ) -> Result<WindowsBootInventory> {
        let current = self
            .query_dword(&format!("{mount}\\Select"), "Current")?
            .ok_or_else(|| anyhow::anyhow!("offline SYSTEM hive has no Select\\Current DWORD"))?;
        if current == 0 || current > 999 {
            bail!("invalid Select\\Current value: {current}");
        }
        // Offline, winload boots Select\Default; CurrentControlSet does not
        // exist. Arming Current while Default names another set would leave
        // the booted set unarmed, so refuse rather than guess.
        let offline = mount != "HKLM\\SYSTEM";
        if let Some(default) = offline
            .then(|| self.query_dword(&format!("{mount}\\Select"), "Default"))
            .transpose()?
            .flatten()
        {
            if default != current {
                bail!(
                    "offline SYSTEM hive selects ControlSet{current:03} as Current but ControlSet{default:03} as Default; refusing to arm a control set Windows will not boot"
                );
            }
        }
        let control_set = format!("ControlSet{current:03}");

        let class_key = format!("{mount}\\{control_set}\\Control\\Class\\{NET_CLASS_GUID}");
        let output = self.query(&["query", &class_key, "/s", "/v", "Service"])?;
        let mut native_nic_services = BTreeSet::new();
        if output.status.success() {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                if let Some(value) = parse_reg_value(line, "REG_SZ") {
                    let service = value.trim();
                    if !service.is_empty() {
                        native_nic_services.insert(service.to_string());
                    }
                }
            }
        }

        let mut candidates = native_nic_services.clone();
        candidates.extend(selected_services.iter().cloned());
        let nic_candidates = candidates.clone();
        for service in [
            "iScsiPrt",
            "Tcpip",
            "ndis",
            "MSiSCSI",
            "disk",
            "NetAdapterCx",
            "Psched",
        ] {
            candidates.insert(service.to_string());
        }

        let mut existing_services = BTreeSet::new();
        let mut driver_services = BTreeSet::new();
        let mut driver_boot_flags = BTreeMap::new();
        let mut netadaptercx_nic_services = BTreeSet::new();
        let mut netadaptercx_has_group = false;
        for service in candidates {
            let key = format!("{mount}\\{control_set}\\Services\\{service}");
            let output = self.query(&["query", &key])?;
            if output.status.success() {
                let values = String::from_utf8_lossy(&output.stdout);
                if service.eq_ignore_ascii_case("NetAdapterCx") {
                    netadaptercx_has_group = values
                        .lines()
                        .any(|line| parse_reg_sz_value(line, "Group").is_some());
                }
                existing_services.insert(service.clone());
                if let Some(service_type) = self.query_dword(&key, "Type")? {
                    if service_type & (SERVICE_KERNEL_DRIVER | SERVICE_FILE_SYSTEM_DRIVER) != 0 {
                        driver_boot_flags.insert(
                            service.to_ascii_lowercase(),
                            self.query_dword(&key, "BootFlags")?.unwrap_or(0),
                        );
                        if nic_candidates.contains(&service) {
                            if let Some(path) = values.lines().find_map(|line| {
                                let (name, value) = line.trim().split_once(char::is_whitespace)?;
                                if !name.eq_ignore_ascii_case("ImagePath") {
                                    return None;
                                }
                                parse_reg_value(value, "REG_EXPAND_SZ")
                                    .or_else(|| parse_reg_value(value, "REG_SZ"))
                            }) {
                                if uses_netadaptercx(windows, path)? {
                                    netadaptercx_nic_services.insert(service.to_ascii_lowercase());
                                }
                            }
                        }
                        driver_services.insert(service);
                    }
                }
            }
        }

        let msiscsi_image_path = self
            .query(&[
                "query",
                &format!("{mount}\\{control_set}\\Services\\MSiSCSI"),
                "/v",
                "ImagePath",
            ])
            .ok()
            .and_then(|output| {
                if !output.status.success() {
                    return None;
                }
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .find_map(|line| {
                        parse_reg_value(line, "REG_EXPAND_SZ")
                            .or_else(|| parse_reg_value(line, "REG_SZ"))
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string)
                    })
            });
        let wfp_lwf_start = self
            .query_dword(
                &format!("{mount}\\{control_set}\\Services\\WFPLWFS"),
                "Start",
            )
            .ok()
            .flatten();
        let wfp_lwf_start_override = self
            .query_dword(
                &format!("{mount}\\{control_set}\\Services\\WFPLWFS\\StartOverride"),
                "0",
            )
            .ok()
            .flatten();
        let enum_pci_key = format!("{mount}\\{control_set}\\Enum\\PCI");
        let enum_pci_devices = self
            .query(&["query", &enum_pci_key])
            .ok()
            .and_then(|output| {
                if !output.status.success() {
                    return None;
                }
                let mut names = Vec::new();
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    if let Some(device) = enum_pci_device_key(line) {
                        names.push(device);
                    }
                }
                Some(names)
            })
            .unwrap_or_default();
        let enum_services = self.query(&["query", &enum_pci_key, "/s", "/v", "Service"])?;
        let enum_services_output = String::from_utf8_lossy(&enum_services.stdout);
        let enum_pci_services = if enum_services.status.success() {
            parse_enum_pci_values(&enum_services_output, "Service")
                .into_iter()
                .map(|(instance, service)| (instance, BTreeSet::from([service])))
                .collect()
        } else {
            BTreeMap::new()
        };
        let enum_drivers = self.query(&["query", &enum_pci_key, "/s", "/v", "Driver"])?;
        let enum_drivers_output = String::from_utf8_lossy(&enum_drivers.stdout);
        let enum_pci_driver_classes = if enum_drivers.status.success() {
            parse_enum_pci_values(&enum_drivers_output, "Driver")
        } else {
            BTreeMap::new()
        };
        // An instance key carries a `Service` or `Driver` value; combine both
        // queries so a staged or installed instance is never missed because
        // only one of the two values was recorded.
        let enum_pci_instance_paths =
            if enum_services.status.success() || enum_drivers.status.success() {
                parse_enum_pci_instance_paths(&enum_services_output)
                    .into_iter()
                    .chain(parse_enum_pci_instance_paths(&enum_drivers_output))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };
        let cddb_key = format!("{mount}\\{control_set}\\Control\\CriticalDeviceDatabase");
        let critical_device_keys = self
            .query(&["query", &cddb_key])
            .ok()
            .and_then(|output| {
                if !output.status.success() {
                    return None;
                }
                let mut names = BTreeSet::new();
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    let line = line.trim();
                    if let Some(pos) = line.rfind('\\') {
                        let name = line[pos + 1..].trim();
                        if !name.is_empty()
                            && !name.starts_with("HKEY_LOCAL_MACHINE")
                            && !name.contains('\\')
                        {
                            names.insert(name.to_ascii_lowercase());
                        }
                    }
                }
                Some(names)
            })
            .unwrap_or_default();
        let mut critical_device_database = Vec::new();
        for key in critical_device_keys {
            let registry_key = format!("{cddb_key}\\{key}");
            let Ok(output) = self.query(&["query", &registry_key]) else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            let mut mapping = ExistingCriticalDevice {
                key,
                service: None,
                class_guid: None,
            };
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                if let Some(value) = parse_reg_sz_value(line, "Service") {
                    mapping.service = Some(value);
                } else if let Some(value) = parse_reg_sz_value(line, "ClassGUID") {
                    mapping.class_guid = Some(value);
                }
            }
            critical_device_database.push(mapping);
        }

        Ok(WindowsBootInventory {
            active_control_set: control_set,
            native_nic_services: native_nic_services.into_iter().collect(),
            selected_nic_services: selected_services.to_vec(),
            existing_services: existing_services.into_iter().collect(),
            driver_services: driver_services.into_iter().collect(),
            driver_boot_flags,
            netadaptercx_nic_services,
            netadaptercx_has_group,
            hive_dirty: dirty,
            msiscsi_image_path,
            wfp_lwf_start,
            wfp_lwf_start_override,
            enum_pci_devices,
            enum_pci_instance_paths,
            enum_pci_services,
            enum_pci_driver_classes,
            critical_device_database,
        })
    }

    fn apply_change(&self, mount: &str, change: &RegistryArmChange) -> Result<()> {
        let key = format!("{mount}\\{}", change.key);
        let name_flag: &[&str] = if change.name.is_empty() {
            &["/ve"]
        } else {
            &["/v", &change.name]
        };
        let output = match &change.value {
            RegistryArmValue::ExpandString(value) => {
                let mut args = vec!["add", &key];
                args.extend_from_slice(name_flag);
                args.extend_from_slice(&["/t", "REG_EXPAND_SZ", "/d", value, "/f"]);
                self.query(&args)?
            }
            RegistryArmValue::String(value) => {
                let mut args = vec!["add", &key];
                args.extend_from_slice(name_flag);
                args.extend_from_slice(&["/t", "REG_SZ", "/d", value, "/f"]);
                self.query(&args)?
            }
            RegistryArmValue::Dword(value) => {
                let data = value.to_string();
                let mut args = vec!["add", &key];
                args.extend_from_slice(name_flag);
                args.extend_from_slice(&["/t", "REG_DWORD", "/d", &data, "/f"]);
                self.query(&args)?
            }
            RegistryArmValue::MultiString(values) => {
                let data = values.join("\\0");
                let mut args = vec!["add", &key];
                args.extend_from_slice(name_flag);
                args.extend_from_slice(&["/t", "REG_MULTI_SZ", "/d", &data, "/f"]);
                self.query(&args)?
            }
            RegistryArmValue::Raw { kind, bytes } => {
                // reg.exe supports REG_BINARY (3) and REG_QWORD (11) natively.
                // DEVPROP and other custom kinds require reg import.
                if *kind == 3 {
                    let data = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
                    let mut args = vec!["add", &key];
                    args.extend_from_slice(name_flag);
                    args.extend_from_slice(&["/t", "REG_BINARY", "/d", &data, "/f"]);
                    self.query(&args)?
                } else if *kind == 11 && bytes.len() == 8 {
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(bytes);
                    let data = u64::from_le_bytes(raw).to_string();
                    let mut args = vec!["add", &key];
                    args.extend_from_slice(name_flag);
                    args.extend_from_slice(&["/t", "REG_QWORD", "/d", &data, "/f"]);
                    self.query(&args)?
                } else {
                    return self.import_raw_change(mount, change);
                }
            }
        };

        if !output.status.success() {
            bail!(
                "failed to apply {}\\{}: {}",
                change.key,
                change.name,
                command_error(&output)
            );
        }
        Ok(())
    }

    /// Re-read every DWORD the plan wrote and fail on a mismatch.
    ///
    /// `reg add` can exit zero without the value becoming visible under the key
    /// the boot path reads (for example when a policy key is redirected or
    /// merged). The plan is therefore not trusted merely because the write
    /// command succeeded. Later changes win, matching the apply order.
    fn verify_dword_changes(&self, mount: &str, changes: &[RegistryArmChange]) -> Result<()> {
        for (change, value) in final_dword_expectations(changes) {
            let RegistryArmChange { key, name, .. } = change;
            let actual = self.query_dword(&format!("{mount}\\{key}"), name)?;
            anyhow::ensure!(
                actual == Some(value),
                "registry read-back mismatch for {key}\\{name}: expected {value}, found {actual:?}"
            );
        }
        Ok(())
    }

    fn import_raw_change(&self, mount: &str, change: &RegistryArmChange) -> Result<()> {
        let RegistryArmValue::Raw { kind, bytes } = &change.value else {
            bail!("import_raw_change called with non-raw value");
        };
        let full_key = format!("{mount}\\{}", change.key);
        let full_key = full_key.replacen("HKLM\\", "HKEY_LOCAL_MACHINE\\", 1);
        let name = if change.name.is_empty() {
            "@".to_string()
        } else {
            format!(
                "\"{}\"",
                change.name.replace('\\', "\\\\").replace('"', "\\\"")
            )
        };
        let hex_bytes = bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(",");
        let reg_content = format!(
            "Windows Registry Editor Version 5.00\r\n\r\n[{full_key}]\r\n{name}=hex({kind:x}):{hex_bytes}\r\n\r\n"
        );
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp =
            std::env::temp_dir().join(format!("diskless-reg-{}-{suffix}.reg", std::process::id(),));
        // reg import expects UTF-16LE or ANSI; write UTF-16LE for safety.
        let mut encoded: Vec<u8> = vec![0xFF, 0xFE];
        for unit in reg_content.encode_utf16() {
            encoded.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(&tmp, &encoded)
            .with_context(|| format!("failed to write temporary reg file {}", tmp.display()))?;
        let output = self.query(&["import", &tmp.display().to_string()]);
        let _ = fs::remove_file(&tmp);
        let output = output?;
        if !output.status.success() {
            bail!(
                "failed to import {}\\{}: {}",
                change.key,
                change.name,
                command_error(&output)
            );
        }
        Ok(())
    }

    fn query_dword(&self, key: &str, value_name: &str) -> Result<Option<u32>> {
        let output = self.query(&["query", key, "/v", value_name])?;
        if !output.status.success() {
            return Ok(None);
        }
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some(value) = parse_reg_value(line, "REG_DWORD") else {
                continue;
            };
            let value = value.trim();
            if let Some(hex) = value
                .strip_prefix("0x")
                .or_else(|| value.strip_prefix("0X"))
            {
                if let Ok(parsed) = u32::from_str_radix(hex, 16) {
                    return Ok(Some(parsed));
                }
            }
            if let Ok(parsed) = value.parse::<u32>() {
                return Ok(Some(parsed));
            }
        }
        Ok(None)
    }

    fn load_hive(&self, mount: &str, system_hive: &Path) -> Result<()> {
        let output = Command::new(&self.reg)
            .arg("load")
            .arg(mount)
            .arg(system_hive)
            .output()
            .with_context(|| format!("failed to execute {}", self.reg.display()))?;
        if !output.status.success() {
            bail!(
                "failed to load offline SYSTEM hive: {}",
                command_error(&output)
            );
        }
        Ok(())
    }

    fn unload_hive(&self, mount: &str) -> Result<()> {
        retry_hive_unload(
            || {
                let output = self.query(&["unload", mount])?;
                anyhow::ensure!(
                    output.status.success(),
                    "failed to unload offline SYSTEM hive: {}",
                    command_error(&output)
                );
                Ok(())
            },
            std::thread::sleep,
        )
    }

    fn query(&self, args: &[&str]) -> Result<Output> {
        Command::new(&self.reg)
            .args(args)
            .output()
            .with_context(|| format!("failed to execute {}", self.reg.display()))
    }
}

/// A registry mount point unique to this call.
///
/// `reg load` fails while another load holds the same name, so concurrent
/// inspections or arming runs in one process must not share a mount.
fn offline_mount_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "HKLM\\DISKLESS_MANAGER_OFFLINE_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

// Windows may briefly retain handles after the last registry operation.
// Retry only cleanup, never replay the writes or report success while mounted.
fn retry_hive_unload(
    mut unload: impl FnMut() -> Result<()>,
    mut wait: impl FnMut(std::time::Duration),
) -> Result<()> {
    for delay_ms in [100, 250, 500] {
        if unload().is_ok() {
            return Ok(());
        }
        wait(std::time::Duration::from_millis(delay_ms));
    }
    unload().context("offline SYSTEM hive still mounted after four unload attempts")
}

pub fn build_plan(
    inventory: &WindowsBootInventory,
    config: &WindowsBootArmConfig,
) -> Result<WindowsBootArmPlan> {
    if inventory.hive_dirty && !config.allow_dirty_hive {
        bail!(
            "SYSTEM hive is dirty; no arming plan will be produced unless allow_dirty_hive is enabled"
        );
    }

    let existing = inventory
        .existing_services
        .iter()
        .map(|value| value.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let drivers = inventory
        .driver_services
        .iter()
        .map(|value| value.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();

    let mut changes = Vec::new();
    let mut warnings = Vec::new();

    for service in &inventory.selected_nic_services {
        validate_service_name(service)?;
        if !existing.contains(&service.to_ascii_lowercase()) {
            bail!("selected NIC service {service} is not registered in the target SYSTEM hive after driver installation; the image is not ready for this NIC");
        }
        if !drivers.contains(&service.to_ascii_lowercase()) {
            bail!("selected NIC service {service} is not a kernel/filesystem driver; refusing boot-start arming");
        }
        if !inventory
            .native_nic_services
            .iter()
            .any(|native| native.eq_ignore_ascii_case(service))
        {
            warnings.push(format!("{service} has no native Windows adapter binding in the offline inventory. Package staging and boot-start arming do not prove target adapter initialization; validate SAN boot on the target hardware before deployment."));
        }
    }
    // Boot-NIC binding gate: the image must be able to start the NIC before
    // disk-based PnP runs, otherwise iSCSI boot hangs at the firmware handoff.
    // A CriticalDeviceDatabase entry configured for this run also satisfies the
    // gate because the same plan creates it before the image boots.
    let mut planned_cddb = BTreeMap::<String, &BootNicCriticalDevice>::new();
    for entry in config.critical_devices() {
        validate_service_name(&entry.service)?;
        if entry
            .class_guid
            .as_deref()
            .is_some_and(|guid| !guid.eq_ignore_ascii_case(NET_CLASS_GUID))
        {
            bail!("CriticalDeviceDatabase NIC class GUID must be {NET_CLASS_GUID}");
        }
        let ids = normalize_boot_nic_ids(&entry.hardware_ids)
            .map_err(|error| anyhow::anyhow!("invalid CriticalDeviceDatabase NIC ID: {error}"))?;
        if ids.is_empty() {
            bail!("CriticalDeviceDatabase NIC entry has no hardware IDs");
        }
        if !inventory
            .selected_nic_services
            .iter()
            .chain(&inventory.native_nic_services)
            .any(|service| service.eq_ignore_ascii_case(&entry.service))
        {
            bail!(
                "CriticalDeviceDatabase service {} is not a selected NIC driver",
                entry.service
            );
        }
        if !existing.contains(&entry.service.to_ascii_lowercase())
            || !drivers.contains(&entry.service.to_ascii_lowercase())
        {
            bail!(
                "CriticalDeviceDatabase service {} is not a registered kernel NIC driver",
                entry.service
            );
        }
        for id in ids {
            let key = cddb_hardware_id_key(&id);
            match planned_cddb.entry(key) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(entry);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    let existing = slot.get();
                    if !existing.service.eq_ignore_ascii_case(&entry.service) {
                        bail!(
                            "conflicting CriticalDeviceDatabase services for {}",
                            slot.key()
                        );
                    }
                    // Equivalent declarations may omit the optional ClassGUID.
                    // Keep it if any declaration supplied it.
                    if existing.class_guid.is_none() && entry.class_guid.is_some() {
                        slot.insert(entry);
                    }
                }
            }
        }
    }
    let staged_instances = stage_boot_nic_identity_changes(
        &mut changes,
        &mut warnings,
        config,
        inventory,
        &existing,
        &drivers,
    )?;
    let boot_nic_bindings = classify_boot_nic_bindings(
        config,
        inventory,
        &planned_cddb,
        &staged_instances,
        &existing,
        &drivers,
    );
    for report in &boot_nic_bindings {
        if report.planned_critical_device_database
            || matches!(
                report.state,
                BootNicBindingState::DeviceInstance | BootNicBindingState::CriticalDeviceDatabase
            )
        {
            continue;
        }
        let message = format!(
            "no Enum/CriticalDeviceDatabase mapping exists for the expected boot NIC IDs ({:?}); the image may not start its boot NIC before the iSCSI root",
            report.hardware_ids
        );
        if config.require_boot_nic_binding {
            bail!("{message}");
        }
        warnings.push(message);
    }
    let nic_services = inventory
        .native_nic_services
        .iter()
        .chain(&inventory.selected_nic_services)
        .map(|service| (service.to_ascii_lowercase(), service))
        .collect::<BTreeMap<_, _>>();
    if nic_services
        .keys()
        .any(|service| inventory.netadaptercx_nic_services.contains(service))
    {
        if !drivers.contains("netadaptercx") {
            bail!("A boot NIC needs NetAdapterCx, but its kernel driver service is missing");
        }
        let key = format!("{}\\Services\\NetAdapterCx", inventory.active_control_set);
        push_dword(
            &mut changes,
            key.clone(),
            "BootFlags",
            inventory
                .driver_boot_flags
                .get("netadaptercx")
                .copied()
                .unwrap_or(0)
                | CM_SERVICE_NETWORK_BOOT_LOAD,
            "load the Windows framework required by the boot NIC",
        );
        if !inventory.netadaptercx_has_group {
            push_string(
                &mut changes,
                key,
                "Group",
                "WdfLoadGroup".into(),
                "load NetAdapterCx before the boot NIC driver",
            );
        }
    }
    for service in nic_services.values() {
        if !existing.contains(&service.to_ascii_lowercase()) {
            warnings.push(format!(
                "Net-class binding references {service}, but Services\\{service} is absent; not fabricating a service key"
            ));
            continue;
        }
        if !drivers.contains(&service.to_ascii_lowercase()) {
            warnings.push(format!("{service} is bound as a NIC service but is not typed as a kernel/filesystem driver; boot-start arming skipped"));
            continue;
        }
        push_dword(
            &mut changes,
            format!("{}\\Services\\{}", inventory.active_control_set, service),
            "Start",
            0,
            "registered NIC driver required for network boot",
        );
        push_dword(
            &mut changes,
            format!("{}\\Services\\{}", inventory.active_control_set, service),
            "BootFlags",
            inventory
                .driver_boot_flags
                .get(&service.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                | CM_SERVICE_NETWORK_BOOT_LOAD,
            "mark existing network driver for network boot",
        );
        push_dword(
            &mut changes,
            format!(
                "{}\\Services\\{}\\StartOverride",
                inventory.active_control_set, service
            ),
            "0",
            0,
            "prevent PnP StartOverride from disabling the boot NIC driver",
        );
        let is_realtek_8125_boot_nic = config.critical_devices().any(|entry| {
            entry.service.eq_ignore_ascii_case(service)
                && entry.hardware_ids.iter().any(|id| {
                    let id = id.to_ascii_uppercase();
                    id.starts_with("PCI\\VEN_10EC&DEV_8125")
                })
        });
        if config.stabilize_nic_driver_defaults && is_realtek_8125_boot_nic {
            // A CDDB-started NIC has no adapter instance, so tunable
            // Realtek parameters fall back to the service Parameters key.
            // Mirror the values from a known-good locally-bound instance:
            // keep power saving, Ethernet, interrupt moderation, selective
            // suspend, and the latest-generation offloads off so the boot
            // NIC does not drop iSCSI sessions mid-boot. The link is pinned
            // to 1 Gbps (`*SpeedDuplex=6`) because the 8125's receive path
            // demonstrably wedges under sustained 2.5 Gbps read bursts in
            // early boot (freezes TCP acknowledgements while TX continues).
            for (name, value) in [
                ("*EEE", "0"),
                ("AdvancedEEE", "0"),
                ("EnableGreenEthernet", "0"),
                ("PowerSavingMode", "0"),
                ("*InterruptModeration", "0"),
                ("*SelectiveSuspend", "0"),
                ("*LsoV2IPv4", "0"),
                ("*LsoV2IPv6", "0"),
                ("*TCPChecksumOffloadIPv4", "0"),
                ("*TCPChecksumOffloadIPv6", "0"),
                ("*SpeedDuplex", "6"),
            ] {
                push_string(
                    &mut changes,
                    format!(
                        "{}\\Services\\{}\\Parameters",
                        inventory.active_control_set, service,
                    ),
                    name,
                    value.to_string(),
                    "conservative Realtek 8125 stability default for CDDB-started NICs without an adapter instance",
                );
            }
        }
    }

    if existing.contains("iscsiprt") {
        push_dword(
            &mut changes,
            format!("{}\\Services\\iScsiPrt", inventory.active_control_set),
            "Start",
            0,
            "existing Microsoft iSCSI port driver is required before the network boot volume",
        );
        if drivers.contains("iscsiprt") {
            push_dword(
                &mut changes,
                format!("{}\\Services\\iScsiPrt", inventory.active_control_set),
                "BootFlags",
                inventory
                    .driver_boot_flags
                    .get("iscsiprt")
                    .copied()
                    .unwrap_or(0)
                    | CM_SERVICE_NETWORK_BOOT_LOAD,
                "mark existing iSCSI port driver for network boot",
            );
            push_dword(
                &mut changes,
                format!(
                    "{}\\Services\\iScsiPrt\\Parameters",
                    inventory.active_control_set
                ),
                "DelayForNetworkAtBoot",
                3,
                "give the iSCSI boot disk time to appear without the default startup delay",
            );
            if drivers.contains("psched") {
                push_dword(
                    &mut changes,
                    format!("{}\\Services\\Psched", inventory.active_control_set),
                    "BootFlags",
                    inventory
                        .driver_boot_flags
                        .get("psched")
                        .copied()
                        .unwrap_or(0)
                        | CM_SERVICE_NETWORK_BOOT_LOAD,
                    "load the QoS Packet Scheduler before NDIS waits for bound filters",
                );
            }
        }
        push_dword(
            &mut changes,
            format!(
                "{}\\Services\\iScsiPrt\\StartOverride",
                inventory.active_control_set
            ),
            "0",
            0,
            "prevent PnP StartOverride from disabling the iSCSI port driver",
        );
    }

    for service in ["Tcpip", "ndis"] {
        if existing.contains(&service.to_ascii_lowercase()) {
            push_dword(
                &mut changes,
                format!("{}\\Services\\{service}", inventory.active_control_set),
                "Start",
                0,
                "existing core network stack component required for boot networking",
            );
            push_dword(
                &mut changes,
                format!(
                    "{}\\Services\\{service}\\StartOverride",
                    inventory.active_control_set
                ),
                "0",
                0,
                "prevent PnP StartOverride from disabling a boot network component",
            );
            if drivers.contains(&service.to_ascii_lowercase()) {
                push_dword(
                    &mut changes,
                    format!("{}\\Services\\{service}", inventory.active_control_set),
                    "BootFlags",
                    inventory
                        .driver_boot_flags
                        .get(&service.to_ascii_lowercase())
                        .copied()
                        .unwrap_or(0)
                        | CM_SERVICE_NETWORK_BOOT_LOAD,
                    "mark existing core network driver for network boot",
                );
            }
        } else {
            warnings.push(format!(
                "core network service {service} was not found in {}",
                inventory.active_control_set
            ));
        }
    }

    if existing.contains("tcpip") {
        push_dword(
            &mut changes,
            format!(
                "{}\\Services\\Tcpip\\Parameters",
                inventory.active_control_set
            ),
            "DisableDHCPMediaSense",
            1,
            "keep DHCP from resetting the network interface during iSCSI boot",
        );
    }

    if existing.contains("msiscsi") {
        // MSiSCSI's ImagePath is sometimes persisted in the malformed
        // `\SystemRoot\C:\WINDOWS\...` form produced by cloning an image
        // captured on a different machine. That value prevents the service from
        // starting and breaks the client reporter and session management.
        if let Some(path) = &inventory.msiscsi_image_path {
            if let Some(fixed) = path.strip_prefix("\\SystemRoot\\").filter(|rest| {
                rest.len() >= 3
                    && rest.as_bytes()[1] == b':'
                    && rest.as_bytes()[2] == b'\\'
                    && rest.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            }) {
                push_expand_string(
                    &mut changes,
                    format!("{}\\Services\\MSiSCSI", inventory.active_control_set),
                    "ImagePath",
                    fixed.to_string(),
                    "normalize malformed MSiSCSI ImagePath inherited from a cloned image",
                );
            }
        }
        warnings.push(
            "MSiSCSI service detected but left unchanged otherwise; boot-driver flags are only applied to driver services"
                .to_string(),
        );
    }
    if config.disable_wfp_lwf {
        if let Some(start) = inventory.wfp_lwf_start {
            let overridden = inventory
                .wfp_lwf_start_override
                .is_some_and(|value| value != 4);
            if start != 4 || overridden {
                push_dword(
                    &mut changes,
                    format!("{}\\Services\\WFPLWFS", inventory.active_control_set),
                    "Start",
                    4,
                    "disable the WFP lightweight filter, which is not boot-start or paging-I/O compatible (KB976042)",
                );
                // PnP reads overrides from the StartOverride subkey, as the
                // boot NIC writes above do; a value named StartOverride is ignored.
                push_dword(
                    &mut changes,
                    format!(
                        "{}\\Services\\WFPLWFS\\StartOverride",
                        inventory.active_control_set
                    ),
                    "0",
                    4,
                    "keep a PnP StartOverride from re-enabling the WFP lightweight filter",
                );
            }
        }
    }

    for (id, cd) in &planned_cddb {
        let key = format!(
            "{}\\Control\\CriticalDeviceDatabase\\{id}",
            inventory.active_control_set
        );
        push_string(
            &mut changes,
            key.clone(),
            "Service",
            cd.service.clone(),
            "opt-in CriticalDeviceDatabase entry so the boot NIC can start before the iSCSI root",
        );
        if let Some(class_guid) = &cd.class_guid {
            push_string(
                &mut changes,
                key,
                "ClassGUID",
                class_guid.clone(),
                "opt-in CriticalDeviceDatabase entry so the boot NIC can start before the iSCSI root",
            );
        }
    }

    // A captured image can inherit a storage write-protect policy from the
    // machine it was taken from. Windows then marks every disk read-only, so the
    // installed system cannot write to its own boot volume.
    push_dword(
        &mut changes,
        format!(
            "{}\\Control\\StorageDevicePolicies",
            inventory.active_control_set
        ),
        "WriteProtect",
        0,
        "clear a storage write-protect policy that makes the boot disk read-only",
    );

    // Diskless clients boot from a network LUN. OfflineInternal brings the
    // boot disk online while leaving unrelated disks offline, so Windows never
    // parks its own system volume. Automatic BitLocker device encryption must
    // never run against a shared, network-backed image: it would encrypt the
    // client out of its own boot path.
    push_dword(
        &mut changes,
        format!(
            "{}\\Services\\partmgr\\Parameters",
            inventory.active_control_set
        ),
        "SanPolicy",
        4,
        "bring the iSCSI boot disk online while leaving unrelated disks offline",
    );
    push_dword(
        &mut changes,
        format!("{}\\Control\\BitLocker", inventory.active_control_set),
        "PreventDeviceEncryption",
        1,
        "prevent automatic BitLocker device encryption of a shared network-backed boot image",
    );
    // On Modern Standby PCs, stopping the connection manager at shutdown powers
    // off the network card. The boot disk goes with it, and Windows crashes with
    // CRITICAL_PROCESS_DIED. PCs without Modern Standby ignore this value.
    push_dword(
        &mut changes,
        format!("{}\\Control\\Power", inventory.active_control_set),
        "PlatformAoAcOverride",
        0,
        "keep Modern Standby from powering off the boot network card during shutdown",
    );

    if config.increase_disk_timeout && existing.contains("disk") {
        push_dword(
            &mut changes,
            format!("{}\\Services\\disk", inventory.active_control_set),
            "TimeOutValue",
            120,
            "allow transient network-storage stalls without immediately losing the boot LUN",
        );
    }

    if config.disable_task_offload && existing.contains("tcpip") {
        push_dword(
            &mut changes,
            format!(
                "{}\\Services\\Tcpip\\Parameters",
                inventory.active_control_set
            ),
            "DisableTaskOffload",
            1,
            "optional compatibility profile: disable TCP task offload",
        );
    }

    if config.disable_crash_dump {
        let key = format!("{}\\Control\\CrashControl", inventory.active_control_set);
        for (name, value) in [
            ("CrashDumpEnabled", 0),
            ("LogEvent", 0),
            ("SendAlert", 0),
            ("AutoReboot", 0),
            ("DisplayParameters", 1),
        ] {
            push_dword(
                &mut changes,
                key.clone(),
                name,
                value,
                "optional compatibility profile: avoid dump-stack use of the boot NIC",
            );
        }
    }

    if config.clear_paging_files {
        let key = format!(
            "{}\\Control\\Session Manager\\Memory Management",
            inventory.active_control_set
        );
        for name in ["PagingFiles", "ExistingPageFiles"] {
            changes.push(RegistryArmChange {
                key: key.clone(),
                name: name.to_string(),
                value: RegistryArmValue::MultiString(Vec::new()),
                reason:
                    "optional compatibility profile: keep paging traffic off the network boot volume"
                        .to_string(),
            });
        }
    }

    Ok(WindowsBootArmPlan {
        active_control_set: inventory.active_control_set.clone(),
        native_nic_services: inventory.native_nic_services.clone(),
        selected_nic_services: inventory.selected_nic_services.clone(),
        hive_dirty: inventory.hive_dirty,
        changes,
        warnings,
        boot_nic_bindings,
    })
}

/// Find a matching installed adapter with one unambiguous network-class key.
/// Multiple inventory records may refer to the same key.
fn boot_nic_donor<'a>(
    inventory: &'a WindowsBootInventory,
    instance: &str,
    service: &str,
) -> Result<(&'a str, &'a str)> {
    let target_model = instance_hardware_portion(instance);
    let mut matches = inventory
        .enum_pci_services
        .iter()
        .filter_map(|(instance_key, services)| {
            let (model, _) = instance_key.split_once('\\')?;
            if !super::windows_inf::pci_matches(target_model, &format!("PCI\\{model}"))
                || !services
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(service))
            {
                return None;
            }
            let class = inventory.enum_pci_driver_classes.get(instance_key)?;
            Some((instance_key.as_str(), class.as_str()))
        });
    let Some((device, class)) = matches.next() else {
        bail!("the image has no installed {service} adapter matching the PCI model to stage Boot NIC instance '{instance}' from; prepare this client with the WinPE adaptation strategy, which writes the identity from the live adapter");
    };
    if matches.any(|(_, candidate)| !candidate.eq_ignore_ascii_case(class)) {
        bail!("the image has multiple matching {service} network-class keys for Boot NIC instance '{instance}'; prepare this client with the WinPE adaptation strategy, which writes the identity from the live adapter");
    }
    Ok((device, class))
}

fn valid_network_class_slot(class: &str) -> bool {
    class.split_once('\\').is_some_and(|(guid, slot)| {
        guid.eq_ignore_ascii_case(NET_CLASS_GUID)
            && slot.len() == 4
            && slot.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// A concrete instance must point to a network-class key and a usable service
/// from that same registry instance, not another adapter of the same model.
fn has_exact_nic_binding(
    inventory: &WindowsBootInventory,
    instance: &str,
    service_matches: impl Fn(&str) -> bool,
) -> bool {
    inventory
        .enum_pci_driver_classes
        .get(instance)
        .is_some_and(|class| valid_network_class_slot(class))
        && inventory
            .enum_pci_services
            .get(instance)
            .is_some_and(|services| services.iter().any(|service| service_matches(service)))
}

fn is_registered_nic_service(
    inventory: &WindowsBootInventory,
    existing: &BTreeSet<String>,
    drivers: &BTreeSet<String>,
    service: &str,
) -> bool {
    let normalized = service.to_ascii_lowercase();
    existing.contains(&normalized)
        && drivers.contains(&normalized)
        && nic_services_contains(inventory, service)
}

/// Stage the requesting client's own `Enum\PCI` instance into the image.
///
/// Windows binds an adapter to the installed driver through its device
/// instance path. A device instance that only exists on another machine is not
/// this client's identity, and a driver-family mapping alone leaves the boot
/// NIC unable to start before the iSCSI root on a different PCI location.
///
/// The image keeps one installed instance per driver service (the adapter it
/// was captured with). That donor supplies the network-class key the new
/// instance points at, which reuses the image's existing interface identity.
/// Hardware IDs, service and class GUID come from the client's own boot-arm
/// contract, so the staged entry belongs to this client and never to a
/// same-family sibling. Returns the device keys this plan stages so the
/// binding report can count them before they exist in the hive.
fn stage_boot_nic_identity_changes(
    changes: &mut Vec<RegistryArmChange>,
    warnings: &mut Vec<String>,
    config: &WindowsBootArmConfig,
    inventory: &WindowsBootInventory,
    existing: &BTreeSet<String>,
    drivers: &BTreeSet<String>,
) -> Result<BTreeMap<String, String>> {
    // Device keys this plan stages; the binding report counts them as a device
    // instance because the same plan creates them before the image boots.
    let mut staged = BTreeMap::new();
    for instance in &config.expected_boot_nic_instances {
        let instance = instance.trim().replace('/', "\\");
        let Some(device_key) = enum_device_key(&instance) else {
            bail!("Boot NIC instance '{instance}' is not a PCI device instance path");
        };
        let key = device_key.to_ascii_lowercase();
        if staged.contains_key(&key) {
            continue;
        }
        let armed = config
            .critical_devices()
            .find(|entry| instance_matches_group(&instance, &entry.hardware_ids));
        if inventory
            .enum_pci_instance_paths
            .iter()
            .any(|path| path.eq_ignore_ascii_case(device_key))
        {
            let usable = has_exact_nic_binding(inventory, &key, |service| {
                is_registered_nic_service(inventory, existing, drivers, service)
                    && armed.map_or(true, |entry| entry.service.eq_ignore_ascii_case(service))
            });
            if !usable {
                let message = format!("existing Boot NIC instance '{instance}' has no usable binding for the expected network driver; prepare this client with WinPE to capture its live identity");
                if config.require_boot_nic_identity {
                    bail!("{message}");
                }
                warnings.push(message);
            }
            // Never overwrite a present instance using another adapter's class key.
            continue;
        }
        let Some(entry) = armed else {
            let message = format!(
                "no boot-arm mapping covers Boot NIC instance '{instance}'; the image cannot start this adapter before the iSCSI root"
            );
            if config.require_boot_nic_identity {
                bail!("{message}");
            }
            warnings.push(message);
            continue;
        };
        if !existing.contains(&entry.service.to_ascii_lowercase())
            || !drivers.contains(&entry.service.to_ascii_lowercase())
        {
            bail!(
                "Boot NIC identity service {} is not a registered kernel NIC driver",
                entry.service
            );
        }
        let (donor_device, donor_class) = match boot_nic_donor(inventory, &instance, &entry.service)
        {
            Ok(donor) => donor,
            Err(error) if config.require_boot_nic_identity => return Err(error),
            Err(error) => {
                warnings.push(error.to_string());
                continue;
            }
        };
        if !valid_network_class_slot(donor_class) {
            bail!("donor adapter '{donor_device}' has no network-class driver key");
        }
        // `instance` already starts with `PCI\`; the registry hierarchy adds
        // the bus level, so the key must use only the device portion.
        let key = format!("{}\\Enum\\PCI\\{device_key}", inventory.active_control_set);
        staged.insert(device_key.to_ascii_lowercase(), entry.service.clone());
        let reason = "stage the requesting client's own Boot NIC device instance";
        changes.push(RegistryArmChange {
            key: key.clone(),
            name: "HardwareID".into(),
            value: RegistryArmValue::MultiString(entry.hardware_ids.clone()),
            reason: reason.into(),
        });
        changes.push(RegistryArmChange {
            key: key.clone(),
            name: "Service".into(),
            value: RegistryArmValue::String(entry.service.clone()),
            reason: reason.into(),
        });
        changes.push(RegistryArmChange {
            key: key.clone(),
            name: "ClassGUID".into(),
            value: RegistryArmValue::String(NET_CLASS_GUID.to_string()),
            reason: reason.into(),
        });
        changes.push(RegistryArmChange {
            key: key.clone(),
            name: "Driver".into(),
            value: RegistryArmValue::String(donor_class.to_owned()),
            reason: format!(
                "reuse the image's installed {donor_device} network-class key for this client's adapter"
            ),
        });
        push_dword(
            changes,
            key,
            "ConfigFlags",
            0,
            "stage the device instance as present and started",
        );
        warnings.push(format!(
            "staged Boot NIC instance '{instance}' from the image's {donor_device} driver binding; a real SAN boot on this machine remains the acceptance test"
        ));
    }
    Ok(staged)
}

/// Classify every expected Boot NIC group against the offline image.
///
/// Groups come from `expected_boot_nic_groups`, or from the legacy single
/// `expected_boot_nic_ids` list. A group without IDs is skipped: it cannot be
/// matched to a device and must not be reported as covered. `staged_instances`
/// holds the device keys the same plan writes, which count as a device
/// instance because the plan creates them before the image boots.
fn classify_boot_nic_bindings(
    config: &WindowsBootArmConfig,
    inventory: &WindowsBootInventory,
    planned_cddb: &BTreeMap<String, &BootNicCriticalDevice>,
    staged_instances: &BTreeMap<String, String>,
    existing: &BTreeSet<String>,
    drivers: &BTreeSet<String>,
) -> Vec<BootNicBindingReport> {
    let groups = config.expected_nic_groups();
    // Without a driver-package mapping there is no service to attribute to a
    // hardware ID. For a single group the selected NIC services are the only
    // candidates; a shared image stays unclassified rather than claiming one
    // client's class binding for another client's adapter.
    let selected_services = &inventory.selected_nic_services;
    let fallback_services = (groups.len() == 1).then_some(selected_services);
    let mut reports = Vec::new();
    for group in groups {
        let hardware_ids: Vec<String> = group
            .iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect();
        if hardware_ids.is_empty() {
            continue;
        }
        // A package mapping can identify a class binding even when no
        // CriticalDeviceDatabase entry is planned for this report.
        let group_keys: BTreeSet<_> = hardware_ids
            .iter()
            .map(|id| cddb_hardware_id_key(id))
            .collect();
        let mut services: BTreeSet<String> = config
            .critical_devices()
            .filter(|entry| {
                entry
                    .hardware_ids
                    .iter()
                    .any(|id| group_keys.contains(&cddb_hardware_id_key(id)))
            })
            .map(|entry| entry.service.clone())
            .collect();
        if services.is_empty() {
            services.extend(fallback_services.into_iter().flatten().cloned());
        }
        // When the plan carries the target client's own instance paths, only
        // those paths can make this group a device-instance binding. A
        // same-family sibling on another PCI location belongs to a different
        // machine and must not count as this client's early-boot binding.
        let instance_ids: Vec<String> = config
            .expected_boot_nic_instances
            .iter()
            .map(|instance| instance.trim().replace('/', "\\"))
            .filter(|instance| {
                !instance.is_empty() && instance_matches_group(instance, &hardware_ids)
            })
            .collect();
        let enum_pci_keys: Vec<String> = if instance_ids.is_empty() {
            hardware_ids
                .iter()
                .filter_map(|id| {
                    let key = id.trim_start_matches("PCI\\").trim_start_matches("pci\\");
                    inventory
                        .enum_pci_devices
                        .iter()
                        .find(|value| device_ids_match(value, key))
                        .cloned()
                })
                .collect()
        } else {
            // Only an instance that is already in the image or that this plan
            // stages counts. A same-family sibling at another PCI location
            // belongs to a different machine.
            instance_ids
                .iter()
                .filter(|instance| {
                    enum_device_key(instance).is_some_and(|key| {
                        inventory
                            .enum_pci_instance_paths
                            .iter()
                            .any(|path| path.eq_ignore_ascii_case(key))
                            || staged_instances.contains_key(&key.to_ascii_lowercase())
                    })
                })
                .map(|instance| instance_hardware_portion(instance))
                .map(|hardware| {
                    hardware
                        .split_once('\\')
                        .map_or(hardware, |(_, device)| device)
                })
                .filter_map(|device| {
                    inventory
                        .enum_pci_devices
                        .iter()
                        .find(|value| device_ids_match(value, device))
                        .cloned()
                })
                .collect()
        };
        let class_binding_services: Vec<String> = services
            .iter()
            .filter(|service| {
                inventory
                    .native_nic_services
                    .iter()
                    .any(|native| native.eq_ignore_ascii_case(service))
            })
            .cloned()
            .collect();
        let is_boot_nic_service = |service: &str| {
            is_registered_nic_service(inventory, existing, drivers, service)
                && (services.is_empty()
                    || services
                        .iter()
                        .any(|candidate| candidate.eq_ignore_ascii_case(service)))
        };
        let has_bound_pci_instance = if instance_ids.is_empty() {
            inventory.enum_pci_services.iter().any(|(instance, bound)| {
                instance.split_once('\\').is_some_and(|(model, _)| {
                    enum_pci_keys
                        .iter()
                        .any(|key| key.eq_ignore_ascii_case(model))
                        && bound.iter().any(|service| is_boot_nic_service(service))
                })
            })
        } else {
            instance_ids
                .iter()
                .filter_map(|id| enum_device_key(id))
                .any(|key| {
                    let key = key.to_ascii_lowercase();
                    staged_instances
                        .get(&key)
                        .is_some_and(|service| is_boot_nic_service(service))
                        || has_exact_nic_binding(inventory, &key, is_boot_nic_service)
                })
        };
        let critical_device_database_keys: Vec<String> = hardware_ids
            .iter()
            .filter_map(|id| {
                let key = cddb_hardware_id_key(id);
                inventory
                    .critical_device_database
                    .iter()
                    .find(|mapping| {
                        mapping.key.eq_ignore_ascii_case(&key)
                            && mapping
                                .class_guid
                                .as_deref()
                                .is_some_and(|guid| guid.eq_ignore_ascii_case(NET_CLASS_GUID))
                            && mapping.service.as_deref().is_some_and(is_boot_nic_service)
                    })
                    .map(|mapping| mapping.key.clone())
            })
            .collect();
        let planned_critical_device_database = hardware_ids
            .iter()
            .any(|id| planned_cddb.contains_key(&cddb_hardware_id_key(id)));
        let state = if has_bound_pci_instance {
            BootNicBindingState::DeviceInstance
        } else if !critical_device_database_keys.is_empty() {
            BootNicBindingState::CriticalDeviceDatabase
        } else if !class_binding_services.is_empty() {
            BootNicBindingState::ClassBinding
        } else {
            BootNicBindingState::Missing
        };
        reports.push(BootNicBindingReport {
            hardware_ids,
            enum_pci_keys,
            class_binding_services,
            critical_device_database_keys,
            planned_critical_device_database,
            instance_ids,
            state,
        });
    }
    reports
}

fn cddb_hardware_id_key(id: &str) -> String {
    id.trim()
        .trim_matches('"')
        .replace(['\\', '/'], "#")
        .to_ascii_lowercase()
}

fn normalize_boot_nic_ids(ids: &[String]) -> Result<Vec<String>, String> {
    let mut normalized = Vec::new();
    for id in ids {
        let clean = id.trim().trim_matches('"').replace('/', "\\");
        if clean.is_empty()
            || clean.len() > 128
            || !clean.chars().all(|c| {
                c.is_ascii_alphanumeric()
                    || matches!(
                        c,
                        '\\' | '&' | '_' | '-' | '.' | '+' | '(' | ')' | '{' | '}' | ','
                    )
            })
        {
            return Err(format!("invalid hardware ID: '{id}'"));
        }
        if !normalized
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(&clean))
        {
            normalized.push(clean);
        }
    }
    Ok(normalized)
}

fn validate_service_name(service: &str) -> Result<()> {
    if service.is_empty()
        || service.len() > 256
        || !service
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"_.-".contains(&ch))
    {
        bail!("invalid NIC driver service name: {service:?}");
    }
    Ok(())
}

fn parse_enum_pci_values(output: &str, name: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    let mut instance = None;
    for line in output.lines().map(str::trim) {
        if line
            .to_ascii_lowercase()
            .starts_with("hkey_local_machine\\")
        {
            instance = enum_pci_instance_header(line);
        } else if let (Some(instance), Some(value)) = (&instance, parse_reg_sz_value(line, name)) {
            values.insert(instance.clone(), value);
        }
    }
    values
}

fn enum_pci_instance_header(line: &str) -> Option<String> {
    let line = line.trim().to_ascii_lowercase();
    if !line.starts_with("hkey_local_machine\\") {
        return None;
    }
    let (_, tail) = line.split_once("\\enum\\pci\\")?;
    let (model, instance) = tail.split_once('\\')?;
    (!model.is_empty() && !instance.is_empty() && !instance.contains('\\')).then(|| tail.to_owned())
}

/// Concrete device instances printed by `reg query ... /s`, without the PCI bus prefix.
fn parse_enum_pci_instance_paths(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(enum_pci_instance_header)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn enum_pci_device_key(line: &str) -> Option<String> {
    let marker = "\\enum\\pci\\";
    let lower = line.to_ascii_lowercase();
    let start = lower.find(marker)? + marker.len();
    let device = line[start..].split('\\').next()?.trim();
    (!device.is_empty() && !device.starts_with("Value")).then(|| device.to_string())
}

/// Final DWORD value per registry location, used to verify an applied plan.
///
/// A plan may write the same value more than once; the last write is the one
/// the hive ends up with, so it is the only one worth reading back.
fn final_dword_expectations(changes: &[RegistryArmChange]) -> Vec<(&RegistryArmChange, u32)> {
    let mut final_writes = BTreeMap::new();
    for change in changes {
        // Windows registry paths and value names are case-insensitive. Keep
        // the original spelling from the last write for read-back and errors.
        final_writes.insert(
            (change.key.to_lowercase(), change.name.to_lowercase()),
            change,
        );
    }
    final_writes
        .into_values()
        .filter_map(|change| match change.value {
            RegistryArmValue::Dword(value) => Some((change, value)),
            _ => None,
        })
        .collect()
}

fn push_dword(
    changes: &mut Vec<RegistryArmChange>,
    key: String,
    name: &str,
    value: u32,
    reason: &str,
) {
    changes.push(RegistryArmChange {
        key,
        name: name.to_string(),
        value: RegistryArmValue::Dword(value),
        reason: reason.to_string(),
    });
}

fn push_string(
    changes: &mut Vec<RegistryArmChange>,
    key: String,
    name: &str,
    value: String,
    reason: &str,
) {
    changes.push(RegistryArmChange {
        key,
        name: name.to_string(),
        value: RegistryArmValue::String(value),
        reason: reason.to_string(),
    });
}

fn push_expand_string(
    changes: &mut Vec<RegistryArmChange>,
    key: String,
    name: &str,
    value: String,
    reason: &str,
) {
    changes.push(RegistryArmChange {
        key,
        name: name.to_string(),
        value: RegistryArmValue::ExpandString(value),
        reason: reason.to_string(),
    });
}

fn parse_reg_value<'a>(line: &'a str, reg_type: &str) -> Option<&'a str> {
    let marker = line.find(reg_type)?;
    Some(line[marker + reg_type.len()..].trim())
}

pub(super) fn resolve_nic_driver_binary(windows: &Path, path: &str) -> Option<PathBuf> {
    let path = path.trim_matches('"');
    let path = path.strip_prefix(r"\??\").unwrap_or(path);
    let windows_prefix = format!("{}\\", windows.display()).to_ascii_lowercase();
    let lower = path.to_ascii_lowercase();
    let relative = if let Some(tail) = lower
        .strip_prefix(r"\systemroot\")
        .or_else(|| lower.strip_prefix(r"%systemroot%\"))
        .or_else(|| lower.strip_prefix(&windows_prefix))
    {
        &path[path.len() - tail.len()..]
    } else {
        path
    };
    if !relative.to_ascii_lowercase().starts_with(r"system32\")
        || !relative.to_ascii_lowercase().ends_with(".sys")
        || relative
            .split('\\')
            .any(|part| part.is_empty() || part == "." || part == ".." || part.contains(['/', ':']))
    {
        return None;
    }
    let candidate: PathBuf = relative.split('\\').collect();
    let windows = windows.canonicalize().ok()?;
    windows
        .join(candidate)
        .canonicalize()
        .ok()
        .filter(|binary| binary.starts_with(&windows) && binary.is_file())
}

fn uses_netadaptercx(windows: Option<&Path>, image_path: &str) -> Result<bool> {
    let Some(binary) = windows.and_then(|windows| resolve_nic_driver_binary(windows, image_path))
    else {
        return Ok(false);
    };
    let bytes =
        fs::read(&binary).with_context(|| format!("read NIC driver {}", binary.display()))?;
    let name = "NetAdapterCx";
    let wide = name
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    Ok(bytes
        .windows(wide.len())
        .any(|part| part.eq_ignore_ascii_case(&wide))
        || bytes
            .windows(name.len() + 4)
            .any(|part| part.eq_ignore_ascii_case(b"NetAdapterCx.sys")))
}

fn parse_reg_sz_value(line: &str, name: &str) -> Option<String> {
    let mut fields = line.split_whitespace();
    if !fields.next()?.eq_ignore_ascii_case(name) || !fields.next()?.eq_ignore_ascii_case("REG_SZ")
    {
        return None;
    }
    let value = fields.collect::<Vec<_>>().join(" ");
    (!value.is_empty()).then_some(value)
}

fn nic_services_contains(inventory: &WindowsBootInventory, service: &str) -> bool {
    inventory
        .native_nic_services
        .iter()
        .chain(&inventory.selected_nic_services)
        .any(|candidate| candidate.eq_ignore_ascii_case(service))
}

/// Read only the fixed 512-byte REGF header.
///
/// A SYSTEM hive can be hundreds of megabytes; validation and the dirty check
/// need nothing beyond the header, and this runs several times per servicing
/// job.
fn read_hive_header(path: &Path) -> Result<[u8; 0x200]> {
    use std::io::Read;
    let mut header = [0u8; 0x200];
    let mut file = fs::File::open(path)
        .with_context(|| format!("failed to read SYSTEM hive {}", path.display()))?;
    file.read_exact(&mut header)
        .with_context(|| format!("failed to read SYSTEM hive {}", path.display()))?;
    if &header[..4] != b"regf" {
        bail!("file is not a valid REGF hive: {}", path.display());
    }
    Ok(header)
}

fn validate_system_hive(path: &Path) -> Result<()> {
    if !path.is_file() {
        bail!("SYSTEM hive does not exist: {}", path.display());
    }
    read_hive_header(path).map(|_| ())
}

pub fn hive_is_dirty(path: &Path) -> Result<bool> {
    let header = read_hive_header(path)?;
    let word =
        |offset| u32::from_le_bytes(header[offset..offset + 4].try_into().expect("four bytes"));
    Ok(word(4) != word(8))
}

fn command_error(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !stderr.is_empty() {
        return stderr;
    }
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn find_command(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inventory() -> WindowsBootInventory {
        WindowsBootInventory {
            active_control_set: "ControlSet001".to_string(),
            native_nic_services: vec!["e2fexpress".to_string(), "missingnic".to_string()],
            selected_nic_services: Vec::new(),
            driver_boot_flags: BTreeMap::new(),
            netadaptercx_nic_services: BTreeSet::new(),
            netadaptercx_has_group: false,
            existing_services: vec![
                "e2fexpress".to_string(),
                "iScsiPrt".to_string(),
                "Tcpip".to_string(),
                "ndis".to_string(),
                "MSiSCSI".to_string(),
                "disk".to_string(),
            ],
            driver_services: vec![
                "e2fexpress".to_string(),
                "iScsiPrt".to_string(),
                "ndis".to_string(),
            ],
            hive_dirty: false,
            msiscsi_image_path: None,
            wfp_lwf_start: None,
            wfp_lwf_start_override: None,
            enum_pci_devices: Vec::new(),
            enum_pci_instance_paths: Vec::new(),
            enum_pci_services: BTreeMap::new(),
            enum_pci_driver_classes: BTreeMap::new(),
            critical_device_database: Vec::new(),
        }
    }

    /// Image state for the identity tests: one installed adapter from the
    /// capture machine, so the plan has a network-class key to bind to.
    #[test]
    fn netadaptercx_is_armed_only_for_drivers_that_use_it() {
        let windows = tempfile::tempdir().unwrap();
        let directory = windows.path().join("System32").join("drivers");
        fs::create_dir_all(&directory).unwrap();
        let binary = directory.join("adapter.sys");
        let image_path = r"\SystemRoot\System32\drivers\adapter.sys";
        fs::write(&binary, b"ndis.sys").unwrap();
        assert!(!uses_netadaptercx(Some(windows.path()), image_path).unwrap());
        fs::write(&binary, b"MZ\0NETADAPTERCX.SYS\0").unwrap();
        assert!(uses_netadaptercx(Some(windows.path()), image_path).unwrap());
        let wide = "NetAdapterCx"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        fs::write(&binary, wide).unwrap();
        assert!(uses_netadaptercx(Some(windows.path()), image_path).unwrap());

        let mut state = inventory();
        state.existing_services.push("NetAdapterCx".into());
        state.driver_services.push("NetAdapterCx".into());
        state.driver_boot_flags.insert("netadaptercx".into(), 4);
        let config = WindowsBootArmConfig::default();
        let plan = build_plan(&state, &config).unwrap();
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.key.ends_with(r"Services\NetAdapterCx")));

        state.netadaptercx_nic_services.insert("e2fexpress".into());
        let plan = build_plan(&state, &config).unwrap();
        assert!(plan.changes.iter().any(|change| {
            change.key.ends_with(r"Services\NetAdapterCx")
                && change.name == "BootFlags"
                && matches!(change.value, RegistryArmValue::Dword(5))
        }));
        assert!(plan.changes.iter().any(|change| {
            change.key.ends_with(r"Services\NetAdapterCx")
                && change.name == "Group"
                && matches!(&change.value, RegistryArmValue::String(group) if group == "WdfLoadGroup")
        }));
        state.netadaptercx_has_group = true;
        let plan = build_plan(&state, &config).unwrap();
        assert!(
            !plan
                .changes
                .iter()
                .any(|change| change.key.ends_with(r"Services\NetAdapterCx")
                    && change.name == "Group")
        );
    }

    #[test]
    fn shortens_iscsi_wait_and_arms_installed_qos_filter() {
        let mut state = inventory();
        let config = WindowsBootArmConfig::default();
        let plan = build_plan(&state, &config).unwrap();
        assert!(plan.changes.iter().any(|change| {
            change.key.ends_with(r"Services\iScsiPrt\Parameters")
                && change.name == "DelayForNetworkAtBoot"
                && matches!(change.value, RegistryArmValue::Dword(3))
        }));
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.key.ends_with(r"Services\Psched")));

        state.existing_services.push("Psched".into());
        state.driver_services.push("Psched".into());
        state.driver_boot_flags.insert("psched".into(), 4);
        let plan = build_plan(&state, &config).unwrap();
        assert!(plan.changes.iter().any(|change| {
            change.key.ends_with(r"Services\Psched")
                && change.name == "BootFlags"
                && matches!(change.value, RegistryArmValue::Dword(5))
        }));
    }

    fn identity_inventory() -> WindowsBootInventory {
        let donor = "ven_8086&dev_15f3&subsys_00008086&rev_11";
        let mut inventory = inventory();
        inventory.enum_pci_devices = vec![donor.to_string()];
        let donor = format!("{donor}\\4&0");
        inventory
            .enum_pci_services
            .insert(donor.to_string(), ["e2fexpress".to_string()].into());
        inventory
            .enum_pci_driver_classes
            .insert(donor.to_string(), format!("{NET_CLASS_GUID}\\0002"));
        inventory
    }

    const IDENTITY_INSTANCE_A: &str = "PCI\\VEN_8086&DEV_15F3\\3&11583659&0&FE";
    const IDENTITY_INSTANCE_B: &str = "PCI\\VEN_8086&DEV_15F3\\3&2A3B4C5D&0&00E0";

    fn identity_config(instance: &str) -> WindowsBootArmConfig {
        WindowsBootArmConfig {
            require_boot_nic_binding: true,
            require_boot_nic_identity: true,
            expected_boot_nic_groups: vec![vec!["PCI\\VEN_8086&DEV_15F3".into()]],
            expected_boot_nic_instances: vec![instance.into()],
            critical_device_boot_nics: vec![BootNicCriticalDevice {
                service: "e2fexpress".into(),
                class_guid: Some(NET_CLASS_GUID.into()),
                hardware_ids: vec!["PCI\\VEN_8086&DEV_15F3".into()],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn offline_identity_rejects_a_different_board_using_the_same_service() {
        let inventory = identity_inventory();
        let instance = r"PCI\VEN_8086&DEV_15F3&SUBSYS_DEAD8086&REV_11\3&11583659&0&FE";
        let error = build_plan(&inventory, &identity_config(instance)).unwrap_err();
        assert!(error.to_string().contains("matching the PCI model"));
    }

    #[test]
    fn plan_stages_the_requesting_clients_own_device_instance() {
        let inventory = identity_inventory();
        let plan_a = build_plan(&inventory, &identity_config(IDENTITY_INSTANCE_A)).unwrap();
        let plan_b = build_plan(&inventory, &identity_config(IDENTITY_INSTANCE_B)).unwrap();
        // `IDENTITY_INSTANCE_*` already carries the `PCI\` bus prefix, which
        // the registry hierarchy supplies once.
        let key_a = format!(
            "ControlSet001\\Enum\\PCI\\{}",
            IDENTITY_INSTANCE_A.strip_prefix("PCI\\").unwrap()
        );
        let key_b = format!(
            "ControlSet001\\Enum\\PCI\\{}",
            IDENTITY_INSTANCE_B.strip_prefix("PCI\\").unwrap()
        );

        let staged_a: Vec<&RegistryArmChange> = plan_a
            .changes
            .iter()
            .filter(|change| change.key == key_a)
            .collect();
        for name in [
            "HardwareID",
            "Service",
            "ClassGUID",
            "Driver",
            "ConfigFlags",
        ] {
            assert!(
                staged_a.iter().any(|change| change.name == name),
                "client A's staged instance is missing {name}"
            );
        }
        assert!(staged_a.iter().any(|change| {
            change.name == "Service"
                && matches!(&change.value, RegistryArmValue::String(service) if service == "e2fexpress")
        }));
        assert!(staged_a.iter().any(|change| {
            change.name == "Driver"
                && matches!(&change.value, RegistryArmValue::String(class) if class == &format!("{NET_CLASS_GUID}\\0002"))
        }));

        // Neither plan carries the other machine's identity.
        assert!(!plan_a
            .changes
            .iter()
            .any(|change| change.key.contains(IDENTITY_INSTANCE_B)));
        assert!(!plan_b
            .changes
            .iter()
            .any(|change| change.key.contains(IDENTITY_INSTANCE_A)));
        assert!(plan_b.changes.iter().any(|change| change.key == key_b));
    }

    #[test]
    fn ambiguous_donor_class_keys_require_live_winpe_identity() {
        let mut inventory = identity_inventory();
        let second_donor = r"ven_8086&dev_15f3&subsys_00008086&rev_11\5&0";
        inventory
            .enum_pci_services
            .insert(second_donor.into(), ["e2fexpress".into()].into());
        inventory
            .enum_pci_driver_classes
            .insert(second_donor.into(), format!("{NET_CLASS_GUID}\\0003"));
        let mut config = identity_config(IDENTITY_INSTANCE_A);
        let error = build_plan(&inventory, &config).unwrap_err();
        assert!(error
            .to_string()
            .contains("multiple matching e2fexpress network-class keys"));

        config.require_boot_nic_identity = false;
        let live_plan = build_plan(&inventory, &config).unwrap();
        assert!(live_plan
            .warnings
            .iter()
            .any(|warning| warning.contains("multiple matching e2fexpress network-class keys")));
        assert!(live_plan.boot_nic_bindings[0].planned_critical_device_database);
        assert!(!live_plan
            .changes
            .iter()
            .any(|change| change.key.contains("\\Enum\\PCI\\")));

        // Repeated inventory rows that agree on the class key are not ambiguous.
        inventory
            .enum_pci_driver_classes
            .insert(second_donor.into(), format!("{NET_CLASS_GUID}\\0002"));
        config.require_boot_nic_identity = true;
        assert!(build_plan(&inventory, &config)
            .unwrap()
            .changes
            .iter()
            .any(|change| { change.key.contains("\\Enum\\PCI\\") && change.name == "Driver" }));
    }

    #[test]
    fn plan_refuses_an_unstageable_instance_when_identity_is_required() {
        let mut inventory = identity_inventory();
        inventory.enum_pci_services.clear();
        inventory.enum_pci_driver_classes.clear();

        let error = build_plan(&inventory, &identity_config(IDENTITY_INSTANCE_A)).unwrap_err();
        assert!(
            format!("{error:#}").contains("no installed e2fexpress adapter"),
            "{error:#}"
        );

        // The WinPE adaptation strategy writes the identity from the live
        // adapter, so it plans and warns instead of failing.
        let mut config = identity_config(IDENTITY_INSTANCE_A);
        config.require_boot_nic_identity = false;
        let plan = build_plan(&inventory, &config).unwrap();
        assert!(plan
            .warnings
            .iter()
            .any(|warning| warning.contains("no installed e2fexpress adapter")));
    }

    #[test]
    fn an_already_staged_instance_is_the_exact_instance_not_a_family_member() {
        let mut inventory = identity_inventory();
        inventory.enum_pci_instance_paths = vec![
            r"ven_8086&dev_15f3\3&11583659&0&fe".to_string(),
            r"ven_8086&dev_15f3\3&2a3b4c5d&0&00e0".to_string(),
        ];

        for key in &inventory.enum_pci_instance_paths {
            inventory
                .enum_pci_services
                .insert(key.clone(), ["e2fexpress".into()].into());
            inventory
                .enum_pci_driver_classes
                .insert(key.clone(), format!("{NET_CLASS_GUID}\\0002"));
        }

        for instance in [IDENTITY_INSTANCE_A, IDENTITY_INSTANCE_B] {
            let plan = build_plan(&inventory, &identity_config(instance)).unwrap();
            assert!(
                !plan
                    .changes
                    .iter()
                    .any(|change| change.key.contains("\\Enum\\PCI\\")),
                "an existing instance must not be staged again: {instance}"
            );
        }

        inventory.enum_pci_instance_paths = vec![r"ven_8086&dev_15f3\3&11583659&0&fe".to_string()];
        let plan = build_plan(&inventory, &identity_config(IDENTITY_INSTANCE_A)).unwrap();
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.key.contains("\\Enum\\PCI\\")));
        let plan = build_plan(&inventory, &identity_config(IDENTITY_INSTANCE_B)).unwrap();
        assert!(plan
            .changes
            .iter()
            .any(|change| change.key.eq_ignore_ascii_case(
                "ControlSet001\\Enum\\PCI\\VEN_8086&DEV_15F3\\3&2A3B4C5D&0&00E0"
            )));
    }

    #[test]
    fn exact_instance_with_a_service_but_no_class_slot_is_not_a_boot_binding() {
        let mut inventory = identity_inventory();
        let key = r"ven_8086&dev_15f3\3&11583659&0&fe";
        inventory.enum_pci_instance_paths.push(key.into());
        inventory
            .enum_pci_services
            .insert(key.into(), ["e2fexpress".into()].into());
        let mut config = identity_config(IDENTITY_INSTANCE_A);
        let error = build_plan(&inventory, &config).unwrap_err();
        assert!(error.to_string().contains("has no usable binding"));

        config.require_boot_nic_identity = false;
        let plan = build_plan(&inventory, &config).unwrap();
        assert_ne!(
            plan.boot_nic_bindings[0].state,
            BootNicBindingState::DeviceInstance
        );
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.key.contains("\\Enum\\PCI\\")));
    }

    #[test]
    fn exact_instance_with_a_different_registered_service_is_not_the_expected_binding() {
        let mut inventory = identity_inventory();
        let key = r"ven_8086&dev_15f3\3&11583659&0&fe";
        inventory.enum_pci_instance_paths.push(key.into());
        inventory
            .enum_pci_driver_classes
            .insert(key.into(), format!("{NET_CLASS_GUID}\\0003"));
        inventory
            .enum_pci_services
            .insert(key.into(), ["NetKVM".into()].into());
        inventory.native_nic_services.push("NetKVM".into());
        inventory.existing_services.push("NetKVM".into());
        inventory.driver_services.push("NetKVM".into());
        let mut config = identity_config(IDENTITY_INSTANCE_A);
        let error = build_plan(&inventory, &config).unwrap_err();
        assert!(error.to_string().contains("has no usable binding"));

        config.require_boot_nic_identity = false;
        let plan = build_plan(&inventory, &config).unwrap();
        assert_ne!(
            plan.boot_nic_bindings[0].state,
            BootNicBindingState::DeviceInstance
        );
        assert!(plan.boot_nic_bindings[0].planned_critical_device_database);
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.key.contains("\\Enum\\PCI\\")));
    }

    #[test]
    fn binding_report_does_not_count_a_sibling_instance_of_the_same_family() {
        let mut inventory = identity_inventory();
        inventory.enum_pci_instance_paths = vec![r"ven_8086&dev_15f3\3&11583659&0&fe".to_string()];
        let config = identity_config(IDENTITY_INSTANCE_B);
        let existing: BTreeSet<String> = inventory
            .existing_services
            .iter()
            .map(|service| service.to_ascii_lowercase())
            .collect();
        let drivers: BTreeSet<String> = inventory
            .driver_services
            .iter()
            .map(|service| service.to_ascii_lowercase())
            .collect();

        // The image only enumerates client A's adapter. It must not report a
        // device-instance binding for client B's PCI location.
        let report = classify_boot_nic_bindings(
            &config,
            &inventory,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &existing,
            &drivers,
        )
        .remove(0);
        assert!(report.enum_pci_keys.is_empty());
        assert_eq!(report.state, BootNicBindingState::ClassBinding);

        // Once the plan stages client B's own instance, the report counts it.
        let report = classify_boot_nic_bindings(
            &config,
            &inventory,
            &BTreeMap::new(),
            &BTreeMap::from([(
                r"ven_8086&dev_15f3\3&2a3b4c5d&0&00e0".into(),
                "e2fexpress".into(),
            )]),
            &existing,
            &drivers,
        )
        .remove(0);
        assert_eq!(report.state, BootNicBindingState::DeviceInstance);
        assert_eq!(
            report.enum_pci_keys,
            vec!["ven_8086&dev_15f3&subsys_00008086&rev_11"]
        );
    }

    /// A captured image can carry a write-protect policy that makes its own
    /// boot volume read-only, so every plan clears it.
    #[test]
    fn plan_clears_a_storage_write_protect_policy() {
        let plan = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();
        assert!(plan.changes.iter().any(|change| {
            change.key == "ControlSet001\\Control\\StorageDevicePolicies"
                && change.name == "WriteProtect"
                && matches!(change.value, RegistryArmValue::Dword(0))
        }));
    }

    /// Network-backed boot volumes need the iSCSI disk policy, a generous disk
    /// timeout, no automatic encryption, and no Modern Standby.
    #[test]
    fn plan_sets_network_boot_disk_policy() {
        let plan = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();

        assert!(plan.changes.iter().any(|change| {
            change.key == "ControlSet001\\Services\\partmgr\\Parameters"
                && change.name == "SanPolicy"
                && matches!(change.value, RegistryArmValue::Dword(4))
        }));
        assert!(plan.changes.iter().any(|change| {
            change.key == "ControlSet001\\Control\\BitLocker"
                && change.name == "PreventDeviceEncryption"
                && matches!(change.value, RegistryArmValue::Dword(1))
        }));
        assert!(plan.changes.iter().any(|change| {
            change.key == "ControlSet001\\Control\\Power"
                && change.name == "PlatformAoAcOverride"
                && matches!(change.value, RegistryArmValue::Dword(0))
        }));
        assert!(plan.changes.iter().any(|change| {
            change.key == "ControlSet001\\Services\\disk"
                && change.name == "TimeOutValue"
                && matches!(change.value, RegistryArmValue::Dword(120))
        }));
    }

    #[test]
    fn read_back_expectations_follow_final_case_insensitive_registry_writes() {
        let change = |key: &str, name: &str, value: RegistryArmValue| RegistryArmChange {
            key: key.into(),
            name: name.into(),
            value,
            reason: String::new(),
        };
        let key = r"ControlSet001\Services\Example";
        let changes = vec![
            change(key, "Start", RegistryArmValue::Dword(3)),
            change(
                &key.to_ascii_lowercase(),
                "START",
                RegistryArmValue::Dword(0),
            ),
            change(key, "Other", RegistryArmValue::Dword(10)),
            change(key, "OTHER", RegistryArmValue::String("replaced".into())),
        ];
        let expected = final_dword_expectations(&changes);
        assert_eq!(expected.len(), 1);
        let (change, value) = expected[0];
        assert_eq!(change.key, key.to_ascii_lowercase());
        assert_eq!(change.name, "START");
        assert_eq!(value, 0);
    }

    #[test]
    fn conservative_plan_only_arms_existing_services() {
        let plan = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();

        assert!(plan.changes.iter().any(|change| {
            change.key.ends_with("Services\\e2fexpress") && change.name == "BootFlags"
        }));
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.key.contains("missingnic")));
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.key.contains("CriticalDeviceDatabase")));
        assert!(!plan
            .changes
            .iter()
            .any(|change| { change.key.ends_with("Services\\MSiSCSI") && change.name == "Start" }));
    }

    #[test]
    fn network_boot_clears_start_overrides_and_disables_media_sense() {
        let plan = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();

        for service in ["e2fexpress", "iScsiPrt", "Tcpip", "ndis"] {
            assert!(
                plan.changes.iter().any(|change| {
                    change
                        .key
                        .ends_with(&format!("Services\\{service}\\StartOverride"))
                        && change.name == "0"
                        && matches!(change.value, RegistryArmValue::Dword(0))
                }),
                "missing StartOverride for {service}"
            );
        }
        assert!(plan.changes.iter().any(|change| {
            change.key.ends_with("Services\\Tcpip\\Parameters")
                && change.name == "DisableDHCPMediaSense"
                && matches!(change.value, RegistryArmValue::Dword(1))
        }));
    }

    #[test]
    fn nic_stability_defaults_write_service_parameters() {
        let base = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();
        assert!(!base
            .changes
            .iter()
            .any(|change| change.key.ends_with("Services\\e2fexpress\\Parameters")));

        let config = WindowsBootArmConfig {
            stabilize_nic_driver_defaults: true,
            critical_device_boot_nic: Some(BootNicCriticalDevice {
                service: "e2fexpress".into(),
                class_guid: Some(NET_CLASS_GUID.into()),
                hardware_ids: vec!["PCI\\VEN_10EC&DEV_8125".into()],
            }),
            ..Default::default()
        };
        let plan = build_plan(&inventory(), &config).unwrap();
        let key = "ControlSet001\\Services\\e2fexpress\\Parameters";
        for name in [
            "*EEE",
            "AdvancedEEE",
            "EnableGreenEthernet",
            "PowerSavingMode",
            "*InterruptModeration",
            "*SelectiveSuspend",
            "*LsoV2IPv4",
            "*LsoV2IPv6",
            "*TCPChecksumOffloadIPv4",
            "*TCPChecksumOffloadIPv6",
            "*SpeedDuplex",
        ] {
            assert!(
                plan.changes
                    .iter()
                    .any(|change| change.key == key && change.name == name),
                "stability value {name} must be planned"
            );
        }
        assert!(boot_arm_policy_digest(&config).contains("nic_stability=1"));

        let intel = WindowsBootArmConfig {
            stabilize_nic_driver_defaults: true,
            critical_device_boot_nic: Some(BootNicCriticalDevice {
                service: "e2fexpress".into(),
                class_guid: Some(NET_CLASS_GUID.into()),
                hardware_ids: vec!["PCI\\VEN_8086&DEV_15F3".into()],
            }),
            ..Default::default()
        };
        let plan = build_plan(&inventory(), &intel).unwrap();
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.key.ends_with("Services\\e2fexpress\\Parameters")));
    }

    #[test]
    fn invasive_compatibility_changes_are_opt_in() {
        let base = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();
        assert!(!base
            .changes
            .iter()
            .any(|change| change.name == "DisableTaskOffload"));
        assert!(!base
            .changes
            .iter()
            .any(|change| change.name == "PagingFiles"));

        let config = WindowsBootArmConfig {
            disable_task_offload: true,
            disable_crash_dump: true,
            clear_paging_files: true,
            ..Default::default()
        };
        let extended = build_plan(&inventory(), &config).unwrap();
        assert!(extended
            .changes
            .iter()
            .any(|change| change.name == "DisableTaskOffload"));
        assert!(extended
            .changes
            .iter()
            .any(|change| change.name == "PagingFiles"));
    }

    #[test]
    fn hive_cleanup_stops_on_success_and_propagates_persistent_failure() {
        let mut attempts = 0;
        retry_hive_unload(
            || {
                attempts += 1;
                anyhow::ensure!(attempts > 1, "busy");
                Ok(())
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(attempts, 2);
        let mut waits = 0;
        let error = retry_hive_unload(|| anyhow::bail!("still busy"), |_| waits += 1).unwrap_err();
        assert_eq!(waits, 3);
        assert!(format!("{error:#}").contains("still busy"));
    }

    #[test]
    fn dirty_hive_is_rejected_by_default() {
        let mut state = inventory();
        state.hive_dirty = true;
        assert!(build_plan(&state, &WindowsBootArmConfig::default()).is_err());
    }

    #[test]
    fn arms_selected_unbound_driver_and_preserves_other_boot_flags() {
        let mut state = inventory();
        state.selected_nic_services = vec!["NetKVM".into()];
        state.existing_services.push("NetKVM".into());
        state.driver_services.push("NetKVM".into());
        state.driver_boot_flags.insert("netkvm".into(), 4);
        let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
        assert!(plan
            .changes
            .iter()
            .any(|change| change.key.ends_with("Services\\NetKVM")
                && change.name == "Start"
                && matches!(change.value, RegistryArmValue::Dword(0))));
        assert!(plan
            .changes
            .iter()
            .any(|change| change.key.ends_with("Services\\NetKVM")
                && change.name == "BootFlags"
                && matches!(change.value, RegistryArmValue::Dword(5))));
        assert!(plan
            .warnings
            .iter()
            .any(|warning| warning.contains("NetKVM")
                && warning.contains("no native Windows adapter binding")));
        state.native_nic_services.push("netkvm".into());
        let bound = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
        assert!(!bound
            .warnings
            .iter()
            .any(|warning| warning.contains("no native Windows adapter binding")));
    }

    #[test]
    fn normalizes_malformed_msiscsi_image_path() {
        let mut state = inventory();
        state.msiscsi_image_path =
            Some("\\SystemRoot\\C:\\Windows\\System32\\svchost.exe -k netsvcs -p".into());
        let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
        assert!(plan.changes.iter().any(|change| {
            change.key.ends_with("Services\\MSiSCSI")
                && change.name == "ImagePath"
                && matches!(&change.value, RegistryArmValue::ExpandString(v) if v == "C:\\Windows\\System32\\svchost.exe -k netsvcs -p")
        }));
    }

    #[test]
    fn leaves_correct_msiscsi_image_path_unchanged() {
        let mut state = inventory();
        state.msiscsi_image_path = Some("C:\\Windows\\System32\\svchost.exe -k netsvcs -p".into());
        let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.key.ends_with("Services\\MSiSCSI") && change.name == "ImagePath"));
    }

    #[test]
    fn disables_wfp_lightweight_filter_when_enabled() {
        let mut state = inventory();
        state.wfp_lwf_start = Some(0);
        let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
        assert!(plan
            .changes
            .iter()
            .any(|change| change.key.ends_with("Services\\WFPLWFS")
                && change.name == "Start"
                && matches!(change.value, RegistryArmValue::Dword(4))));
        assert!(plan.changes.iter().any(|change| change
            .key
            .ends_with("Services\\WFPLWFS\\StartOverride")
            && change.name == "0"
            && matches!(change.value, RegistryArmValue::Dword(4))));
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.name == "StartOverride"));
    }

    #[test]
    fn disables_wfp_filter_reenabled_by_a_start_override() {
        let mut state = inventory();
        state.wfp_lwf_start = Some(4);
        state.wfp_lwf_start_override = Some(0);
        let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
        assert!(plan.changes.iter().any(|change| change
            .key
            .ends_with("Services\\WFPLWFS\\StartOverride")
            && change.name == "0"
            && matches!(change.value, RegistryArmValue::Dword(4))));
    }

    #[test]
    fn leaves_already_disabled_wfp_filter_alone() {
        let mut state = inventory();
        state.wfp_lwf_start = Some(4);
        let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
        assert!(!plan
            .changes
            .iter()
            .any(|change| change.key.ends_with("Services\\WFPLWFS")));
    }

    #[test]
    fn warns_when_boot_nic_has_no_offline_mapping() {
        let mut state = inventory();
        state.enum_pci_devices.clear();
        state.critical_device_database.clear();
        let config = WindowsBootArmConfig {
            expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            ..Default::default()
        };
        let plan = build_plan(&state, &config).unwrap();
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.contains("no Enum/CriticalDeviceDatabase mapping")));
    }

    #[test]
    fn strict_shared_image_rejects_a_pci_key_without_a_boot_driver() {
        let mut state = inventory();
        let nic = r"VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05";
        state.enum_pci_devices.push(nic.into());
        let config = WindowsBootArmConfig {
            expected_boot_nic_groups: vec![vec![format!(r"PCI\{nic}")]],
            require_boot_nic_binding: true,
            ..Default::default()
        };

        assert!(build_plan(&state, &config).is_err());
    }

    #[test]
    fn no_warning_when_boot_nic_is_mapped() {
        let mut state = inventory();
        state
            .enum_pci_devices
            .push("VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into());
        state.enum_pci_services.insert(
            r"ven_10ec&dev_8125&subsys_b0021f4c&rev_05\3&0".into(),
            BTreeSet::from(["e2fexpress".into()]),
        );
        let config = WindowsBootArmConfig {
            expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            ..Default::default()
        };
        let plan = build_plan(&state, &config).unwrap();
        assert!(!plan
            .warnings
            .iter()
            .any(|w| w.contains("no Enum/CriticalDeviceDatabase mapping")));
    }

    #[test]
    fn binding_report_names_a_recorded_device_instance() {
        let mut state = inventory();
        state
            .enum_pci_devices
            .push("VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into());
        state.enum_pci_services.insert(
            r"ven_10ec&dev_8125&subsys_b0021f4c&rev_05\3&0".into(),
            BTreeSet::from(["e2fexpress".into()]),
        );
        let config = WindowsBootArmConfig {
            expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            ..Default::default()
        };
        let plan = build_plan(&state, &config).unwrap();
        let report = plan.boot_nic_bindings.first().unwrap();
        assert_eq!(report.state, BootNicBindingState::DeviceInstance);
        assert_eq!(
            report.enum_pci_keys,
            vec!["VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05"]
        );
        assert!(!report.planned_critical_device_database);
    }

    #[test]
    fn binding_report_shows_class_binding_alone_does_not_satisfy_the_gate() {
        let mut state = inventory();
        state.selected_nic_services = vec!["e2fexpress".into()];
        let config = WindowsBootArmConfig {
            expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            ..Default::default()
        };
        let plan = build_plan(&state, &config).unwrap();
        let report = plan.boot_nic_bindings.first().unwrap();
        assert_eq!(report.state, BootNicBindingState::ClassBinding);
        assert_eq!(report.class_binding_services, vec!["e2fexpress"]);
        assert!(plan
            .warnings
            .iter()
            .any(|warning| warning.contains("no Enum/CriticalDeviceDatabase mapping")));
    }

    #[test]
    fn binding_report_names_existing_critical_device_database_entry() {
        let mut state = inventory();
        state.critical_device_database.push(ExistingCriticalDevice {
            key: "pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05".into(),
            service: Some("e2fexpress".into()),
            class_guid: Some(NET_CLASS_GUID.into()),
        });
        let config = WindowsBootArmConfig {
            expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            ..Default::default()
        };
        let plan = build_plan(&state, &config).unwrap();
        let report = plan.boot_nic_bindings.first().unwrap();
        assert_eq!(report.state, BootNicBindingState::CriticalDeviceDatabase);
        assert_eq!(
            report.critical_device_database_keys,
            vec!["pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05"]
        );
    }

    #[test]
    fn existing_cddb_binding_satisfies_boot_nic_gate() {
        let mut state = inventory();
        state.critical_device_database.push(ExistingCriticalDevice {
            key: "pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05".into(),
            service: Some("e2fexpress".into()),
            class_guid: Some(NET_CLASS_GUID.into()),
        });
        let config = WindowsBootArmConfig {
            expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            require_boot_nic_binding: true,
            ..Default::default()
        };
        let plan = build_plan(&state, &config).unwrap();
        assert!(!plan
            .warnings
            .iter()
            .any(|warning| warning.contains("no Enum/CriticalDeviceDatabase mapping")));
    }

    #[test]
    fn stale_cddb_entry_without_valid_driver_and_network_class_does_not_satisfy_binding() {
        let mut state = inventory();
        state.enum_pci_devices.clear();
        let key = "pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05";
        let config = WindowsBootArmConfig {
            expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            require_boot_nic_binding: true,
            ..Default::default()
        };
        for (service, class_guid) in [
            (None, Some(NET_CLASS_GUID)),
            (Some("missingnic"), Some(NET_CLASS_GUID)),
            (Some("e2fexpress"), Some("{invalid}")),
        ] {
            state.critical_device_database = vec![ExistingCriticalDevice {
                key: key.into(),
                service: service.map(str::to_owned),
                class_guid: class_guid.map(str::to_owned),
            }];
            assert!(build_plan(&state, &config)
                .unwrap_err()
                .to_string()
                .contains("no Enum/CriticalDeviceDatabase mapping"));
        }
    }

    #[test]
    fn reads_service_and_class_values_from_registry_output() {
        assert_eq!(
            parse_reg_sz_value("    Service    REG_SZ    e2fexpress", "Service").as_deref(),
            Some("e2fexpress")
        );
        assert_eq!(
            parse_reg_sz_value(
                "    ClassGUID    REG_SZ    {4d36e972-e325-11ce-bfc1-08002be10318}",
                "ClassGUID"
            )
            .as_deref(),
            Some(NET_CLASS_GUID)
        );
        assert!(parse_reg_sz_value("    Service    REG_DWORD    1", "Service").is_none());
    }

    #[test]
    fn enum_parser_reads_only_services_on_concrete_pci_instances() {
        let output = r"
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125
    Service    REG_SZ    category
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125\3&0
    Service    REG_SZ    rt640x64
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125\3&0\Device Parameters
    Service    REG_SZ    nested
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_8086&DEV_15F3\4&0
    Service    REG_SZ    e2fexpress
";
        assert_eq!(
            parse_enum_pci_values(output, "Service"),
            BTreeMap::from([
                (r"ven_10ec&dev_8125\3&0".into(), "rt640x64".into()),
                (r"ven_8086&dev_15f3\4&0".into(), "e2fexpress".into()),
            ])
        );
    }

    #[test]
    fn sibling_registry_values_cannot_be_joined_into_a_boot_binding() {
        let services = r"
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_8086&DEV_15F3\3&11583659&0&FE
    Service    REG_SZ    e2fexpress
";
        let classes = r"
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_8086&DEV_15F3\3&2A3B4C5D&0&00E0
    Driver    REG_SZ    {4d36e972-e325-11ce-bfc1-08002be10318}\0002
";
        let mut inventory = identity_inventory();
        inventory.enum_pci_instance_paths = parse_enum_pci_instance_paths(classes);
        inventory.enum_pci_services = parse_enum_pci_values(services, "Service")
            .into_iter()
            .map(|(instance, service)| (instance, BTreeSet::from([service])))
            .collect();
        inventory.enum_pci_driver_classes = parse_enum_pci_values(classes, "Driver");
        assert!(boot_nic_donor(&inventory, IDENTITY_INSTANCE_B, "e2fexpress").is_err());
        let mut config = identity_config(IDENTITY_INSTANCE_B);
        let error = build_plan(&inventory, &config).unwrap_err();
        assert!(error.to_string().contains("has no usable binding"));

        config.require_boot_nic_identity = false;
        let plan = build_plan(&inventory, &config).unwrap();
        assert!(plan
            .warnings
            .iter()
            .any(|warning| warning.contains("has no usable binding")));
        assert_ne!(
            plan.boot_nic_bindings[0].state,
            BootNicBindingState::DeviceInstance
        );
    }

    #[test]
    fn enum_pci_inspection_keeps_the_device_id_without_the_instance_suffix() {
        let line = r"HKEY_LOCAL_MACHINE\DISKLESS_MANAGER_OFFLINE\ControlSet001\Enum\PCI\VEN_8086&DEV_15F3&SUBSYS_00018086\3&11583659&0&10";
        assert_eq!(
            enum_pci_device_key(line).as_deref(),
            Some("VEN_8086&DEV_15F3&SUBSYS_00018086")
        );
        assert!(enum_pci_device_key(
            r"HKEY_LOCAL_MACHINE\DISKLESS_MANAGER_OFFLINE\ControlSet001\Enum\PCI"
        )
        .is_none());
    }

    #[test]
    fn enum_parser_keeps_only_concrete_device_instance_paths() {
        let output = r"
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125
    Service    REG_SZ    category
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125\3&0
    Service    REG_SZ    rt640x64
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125\3&0\Device Parameters
    Service    REG_SZ    nested
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_8086&DEV_15F3\4&11583659&0&10
    Service    REG_SZ    e2fexpress
";
        assert_eq!(
            parse_enum_pci_instance_paths(output),
            vec![
                r"ven_10ec&dev_8125\3&0".to_string(),
                r"ven_8086&dev_15f3\4&11583659&0&10".to_string(),
            ]
        );
    }

    #[test]
    fn require_boot_nic_binding_turns_warning_into_error() {
        let mut state = inventory();
        state.enum_pci_devices.clear();
        state.critical_device_database.clear();
        let config = WindowsBootArmConfig {
            expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            require_boot_nic_binding: true,
            ..Default::default()
        };
        assert!(build_plan(&state, &config).is_err());
    }

    #[test]
    fn planned_critical_device_database_satisfies_boot_nic_gate() {
        let mut state = inventory();
        state.selected_nic_services = vec!["rt640x64".into()];
        state.existing_services.push("rt640x64".into());
        state.driver_services.push("rt640x64".into());
        state.enum_pci_devices.clear();
        state.critical_device_database.clear();
        let config = WindowsBootArmConfig {
            expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            require_boot_nic_binding: true,
            critical_device_boot_nic: Some(BootNicCriticalDevice {
                service: "rt640x64".into(),
                class_guid: Some(NET_CLASS_GUID.into()),
                hardware_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            }),
            ..Default::default()
        };
        let plan = build_plan(&state, &config).unwrap();
        assert!(plan.changes.iter().any(|change| {
            change
                .key
                .contains("CriticalDeviceDatabase\\pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05")
        }));
        let report = plan.boot_nic_bindings.first().unwrap();
        assert!(report.planned_critical_device_database);
        assert_eq!(report.state, BootNicBindingState::Missing);
    }

    #[test]
    fn shared_image_requires_and_arms_each_client_boot_nic() {
        let mut state = inventory();
        state.selected_nic_services = vec!["e2fexpress".into(), "NetKVM".into()];
        state.existing_services.push("NetKVM".into());
        state.driver_services.push("NetKVM".into());
        let first_id = "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05";
        let second_id = "PCI\\VEN_1AF4&DEV_1000";
        let config = WindowsBootArmConfig {
            expected_boot_nic_groups: vec![vec![first_id.into()], vec![second_id.into()]],
            require_boot_nic_binding: true,
            critical_device_boot_nics: vec![
                BootNicCriticalDevice {
                    service: "e2fexpress".into(),
                    class_guid: Some(NET_CLASS_GUID.into()),
                    hardware_ids: vec![first_id.into()],
                },
                BootNicCriticalDevice {
                    service: "NetKVM".into(),
                    class_guid: Some(NET_CLASS_GUID.into()),
                    hardware_ids: vec![second_id.into()],
                },
            ],
            ..Default::default()
        };

        let plan = build_plan(&state, &config).unwrap();
        for id in [first_id, second_id] {
            let key = id.replace('\\', "#").to_ascii_lowercase();
            assert!(plan.changes.iter().any(|change| {
                change
                    .key
                    .ends_with(&format!("CriticalDeviceDatabase\\{key}"))
                    && change.name == "Service"
            }));
        }

        let mut incomplete = config.clone();
        incomplete.critical_device_boot_nics.pop();
        assert!(build_plan(&state, &incomplete)
            .unwrap_err()
            .to_string()
            .contains("no Enum/CriticalDeviceDatabase mapping"));

        state.selected_nic_services = vec!["e2fexpress".into()];
        assert!(build_plan(&state, &config)
            .unwrap_err()
            .to_string()
            .contains("not a selected NIC driver"));
    }

    #[test]
    fn planned_cddb_writes_one_canonical_binding_and_rejects_conflicts() {
        let mut state = inventory();
        state.selected_nic_services = vec!["e2fexpress".into(), "NetKVM".into()];
        state.existing_services.push("NetKVM".into());
        state.driver_services.push("NetKVM".into());
        let id = r"PCI\VEN_8086&DEV_15F3";
        let mut config = WindowsBootArmConfig {
            expected_boot_nic_ids: vec![id.into()],
            require_boot_nic_binding: true,
            critical_device_boot_nic: Some(BootNicCriticalDevice {
                service: "e2fexpress".into(),
                class_guid: None,
                hardware_ids: vec![r#" "PCI/VEN_8086&DEV_15F3" "#.into()],
            }),
            critical_device_boot_nics: vec![BootNicCriticalDevice {
                service: "e2fexpress".into(),
                class_guid: Some(NET_CLASS_GUID.into()),
                hardware_ids: vec![id.to_ascii_lowercase()],
            }],
            ..Default::default()
        };

        let plan = build_plan(&state, &config).unwrap();
        assert!(plan.boot_nic_bindings[0].planned_critical_device_database);
        let cddb: Vec<_> = plan
            .changes
            .iter()
            .filter(|change| change.key.contains("\\CriticalDeviceDatabase\\"))
            .collect();
        assert_eq!(cddb.len(), 2);
        assert!(cddb.iter().all(|change| change
            .key
            .ends_with(r"\CriticalDeviceDatabase\pci#ven_8086&dev_15f3")));
        assert!(cddb.iter().any(|change| change.name == "Service"));
        assert!(cddb.iter().any(|change| change.name == "ClassGUID"));

        config.critical_device_boot_nics[0].service = "NetKVM".into();
        let error = build_plan(&state, &config).unwrap_err();
        assert!(error
            .to_string()
            .contains("conflicting CriticalDeviceDatabase services"));
    }

    #[test]
    fn critical_device_database_entries_are_opt_in() {
        let mut state = inventory();
        state.selected_nic_services = vec!["rt640x64".into()];
        state.existing_services.push("rt640x64".into());
        state.driver_services.push("rt640x64".into());
        let config = WindowsBootArmConfig {
            critical_device_boot_nic: Some(BootNicCriticalDevice {
                service: "rt640x64".into(),
                class_guid: Some("{4d36e972-e325-11ce-bfc1-08002be10318}".into()),
                hardware_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
            }),
            ..Default::default()
        };
        let plan = build_plan(&state, &config).unwrap();
        assert!(plan.changes.iter().any(|change| {
            change
                .key
                .contains("CriticalDeviceDatabase\\pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05")
        }));
    }

    #[test]
    fn selected_driver_must_be_registered_as_a_driver() {
        let mut state = inventory();
        state.selected_nic_services = vec!["missingnic".into()];
        assert!(build_plan(&state, &WindowsBootArmConfig::default())
            .unwrap_err()
            .to_string()
            .contains("not registered"));
        state.selected_nic_services = vec!["MSiSCSI".into()];
        assert!(build_plan(&state, &WindowsBootArmConfig::default())
            .unwrap_err()
            .to_string()
            .contains("not a kernel"));
    }

    #[cfg(windows)]
    #[test]
    fn native_registry_arms_an_unbound_service_in_a_disposable_hive() {
        let armer = WindowsBootArmer::new().unwrap();
        let root = tempfile::tempdir().unwrap();
        let hive = root.path().join("SYSTEM");
        let fixture = format!(
            "HKCU\\Software\\DisklessManagerBootArmTest{}",
            std::process::id()
        );
        let setup = (|| -> Result<()> {
            for (key, name, value) in [
                (format!("{fixture}\\Select"), "Current", "1"),
                (
                    format!("{fixture}\\ControlSet001\\Services\\TestNic"),
                    "Type",
                    "1",
                ),
                (
                    format!("{fixture}\\ControlSet001\\Services\\TestNic"),
                    "Start",
                    "3",
                ),
                (
                    format!("{fixture}\\ControlSet001\\Services\\TestNic"),
                    "BootFlags",
                    "4",
                ),
            ] {
                let output = armer.query(&[
                    "add",
                    &key,
                    "/v",
                    name,
                    "/t",
                    "REG_DWORD",
                    "/d",
                    value,
                    "/f",
                ])?;
                anyhow::ensure!(output.status.success(), "{}", command_error(&output));
            }
            let output = armer.query(&["save", &fixture, hive.to_str().unwrap(), "/y"])?;
            anyhow::ensure!(output.status.success(), "{}", command_error(&output));
            Ok(())
        })();
        let cleanup = armer.query(&["delete", &fixture, "/f"]).unwrap();
        setup.unwrap();
        assert!(cleanup.status.success());

        let result = armer
            .arm_with_services(
                &hive,
                &WindowsBootArmConfig::default(),
                true,
                &["TestNic".into()],
            )
            .unwrap();
        assert!(result.plan.native_nic_services.is_empty());
        assert_eq!(result.plan.selected_nic_services, vec!["TestNic"]);
        let mount = format!("HKLM\\DISKLESS_VERIFY_{}", std::process::id());
        armer.load_hive(&mount, &hive).unwrap();
        let key = format!("{mount}\\ControlSet001\\Services\\TestNic");
        let start = armer.query_dword(&key, "Start");
        let flags = armer.query_dword(&key, "BootFlags");
        armer.unload_hive(&mount).unwrap();
        assert_eq!(start.unwrap(), Some(0));
        assert_eq!(flags.unwrap(), Some(5));
        let profile = super::super::windows_inf::InfBootService {
            name: "NewNic".into(),
            binary: r"\SystemRoot\System32\DriverStore\FileRepository\nic\newnic.sys".into(),
            group: Some("NDIS".into()),
            display_name: Some("Test adapter".into()),
            description: None,
            event_log: vec![
                (
                    "EventMessageFile".into(),
                    super::super::windows_inf::InfServiceValue::ExpandString(
                        r"%SystemRoot%\System32\netevent.dll".into(),
                    ),
                ),
                (
                    "TypesSupported".into(),
                    super::super::windows_inf::InfServiceValue::Dword(7),
                ),
            ],
            error_control: 1,
            boot_flags: 4,
            dependencies: Vec::new(),
            parameters: vec![(
                "Parameters".into(),
                "Option".into(),
                super::super::windows_inf::InfServiceValue::Dword(3),
            )],
        };
        let result = armer
            .arm_with_profiles(
                &hive,
                &WindowsBootArmConfig::default(),
                true,
                &["NewNic".into()],
                &[profile],
            )
            .unwrap();
        assert!(result.plan.changes.iter().any(|c| c.name == "ImagePath"));
        armer.load_hive(&mount, &hive).unwrap();
        let key = format!("{mount}\\ControlSet001\\Services\\NewNic");
        let start = armer.query_dword(&key, "Start");
        let flags = armer.query_dword(&key, "BootFlags");
        let option = armer.query_dword(&format!("{key}\\Parameters"), "Option");
        let event_key = format!("{mount}\\ControlSet001\\Services\\EventLog\\System\\NewNic");
        let event_types = armer.query_dword(&event_key, "TypesSupported");
        let event_message = armer
            .query(&["query", &event_key, "/v", "EventMessageFile"])
            .unwrap();
        armer.unload_hive(&mount).unwrap();
        assert_eq!(start.unwrap(), Some(0));
        assert_eq!(flags.unwrap(), Some(5));
        assert_eq!(option.unwrap(), Some(3));
        assert_eq!(event_types.unwrap(), Some(7));
        assert!(String::from_utf8_lossy(&event_message.stdout).contains("REG_EXPAND_SZ"));
        assert!(String::from_utf8_lossy(&event_message.stdout)
            .contains(r"%SystemRoot%\System32\netevent.dll"));
    }

    /// The staging write is the contract that lets a cloned image start its
    /// own Boot NIC before disk-based PnP. Exercise it through Windows' real
    /// registry loader so a reg.exe-visible key shape regression (for example
    /// the historic `Enum\PCI\PCI` nesting) fails here.
    #[test]
    fn offline_mounts_are_unique_within_one_process() {
        let first = super::offline_mount_name();
        let second = super::offline_mount_name();
        assert_ne!(first, second);
        assert!(first.starts_with("HKLM\\DISKLESS_MANAGER_OFFLINE_"));
    }

    #[cfg(windows)]
    #[test]
    fn native_registry_stages_the_exact_enum_pci_instance_of_a_new_client() {
        const NET_GUID: &str = "{4d36e972-e325-11ce-bfc1-08002be10318}";
        let device_id = r"VEN_1AF4&DEV_1000&SUBSYS_00011AF4&REV_00";
        let hardware_id = format!(r"PCI\{device_id}");
        let client_instance = format!(r"{hardware_id}\4&22222222&0&00E0");
        let sibling_instance = format!(r"{hardware_id}\4&33333333&0&00E0");
        let armer = WindowsBootArmer::new().unwrap();
        let root = tempfile::tempdir().unwrap();
        let hive = root.path().join("SYSTEM");
        let fixture = format!(
            "HKCU\\Software\\DisklessManagerInstanceStagingTest{}",
            std::process::id()
        );
        let setup = (|| -> Result<()> {
            let donor_key =
                format!("{fixture}\\ControlSet001\\Enum\\PCI\\{device_id}\\4&11111111&0&00E0");
            let class_key = format!("{fixture}\\ControlSet001\\Control\\Class\\{NET_GUID}\\0000");
            let service_key = format!("{fixture}\\ControlSet001\\Services\\TestNic");
            for (key, name, kind, value) in [
                (
                    format!("{fixture}\\Select"),
                    "Current",
                    "REG_DWORD",
                    "1".to_string(),
                ),
                (service_key.clone(), "Type", "REG_DWORD", "1".to_string()),
                (service_key.clone(), "Start", "REG_DWORD", "3".to_string()),
                (class_key.clone(), "Class", "REG_SZ", "Net".to_string()),
                (
                    class_key.clone(),
                    "Service",
                    "REG_SZ",
                    "TestNic".to_string(),
                ),
                (
                    donor_key.clone(),
                    "Service",
                    "REG_SZ",
                    "TestNic".to_string(),
                ),
                (
                    donor_key.clone(),
                    "Driver",
                    "REG_SZ",
                    format!("{NET_GUID}\\0000"),
                ),
                (
                    donor_key.clone(),
                    "ConfigFlags",
                    "REG_DWORD",
                    "1".to_string(),
                ),
            ] {
                let output =
                    armer.query(&["add", &key, "/v", name, "/t", kind, "/d", &value, "/f"])?;
                anyhow::ensure!(output.status.success(), "{}", command_error(&output));
            }
            let output = armer.query(&["save", &fixture, hive.to_str().unwrap(), "/y"])?;
            anyhow::ensure!(output.status.success(), "{}", command_error(&output));
            Ok(())
        })();
        let cleanup = armer.query(&["delete", &fixture, "/f"]).unwrap();
        setup.unwrap();
        assert!(cleanup.status.success());

        let config = WindowsBootArmConfig {
            critical_device_boot_nic: Some(BootNicCriticalDevice {
                service: "TestNic".into(),
                class_guid: Some(NET_GUID.into()),
                hardware_ids: vec![hardware_id.clone()],
            }),
            expected_boot_nic_ids: vec![hardware_id.clone()],
            expected_boot_nic_instances: vec![client_instance.clone()],
            require_boot_nic_identity: true,
            ..Default::default()
        };
        let result = armer
            .arm_with_services(&hive, &config, true, &["TestNic".into()])
            .unwrap();
        assert!(result.applied);
        let staged_key = format!(r"ControlSet001\Enum\PCI\{device_id}\4&22222222&0&00E0");
        let staged_changes: Vec<_> = result
            .plan
            .changes
            .iter()
            .filter(|change| change.key == staged_key)
            .collect();
        assert_eq!(staged_changes.len(), 5, "{staged_changes:#?}");
        assert!(
            result
                .plan
                .changes
                .iter()
                .all(|change| !change.key.to_ascii_lowercase().contains(r"\enum\pci\pci")),
            "staged key must not repeat the PCI bus level: {:#?}",
            result.plan.changes
        );
        let binding = result
            .plan
            .boot_nic_bindings
            .first()
            .expect("the plan reports the expected Boot NIC group");
        assert_eq!(binding.state, BootNicBindingState::DeviceInstance);
        assert_eq!(binding.instance_ids, vec![client_instance.clone()]);

        let mount = format!("HKLM\\DISKLESS_VERIFY_INSTANCE_{}", std::process::id());
        armer.load_hive(&mount, &hive).unwrap();
        let key = format!(r"{mount}\{staged_key}");
        let value = |name: &str| -> String {
            let output = armer.query(&["query", &key, "/v", name]).unwrap();
            assert!(output.status.success(), "{}", command_error(&output));
            String::from_utf8_lossy(&output.stdout).to_string()
        };
        let service = value("Service");
        let driver = value("Driver");
        let class_guid = value("ClassGUID");
        let hardware_ids = value("HardwareID");
        let config_flags = armer.query_dword(&key, "ConfigFlags");
        let duplicated = armer.query(&["query", &format!(r"{mount}\ControlSet001\Enum\PCI\PCI")]);
        let donor_config_flags = armer.query_dword(
            &format!(r"{mount}\ControlSet001\Enum\PCI\{device_id}\4&11111111&0&00E0"),
            "ConfigFlags",
        );
        armer.unload_hive(&mount).unwrap();
        assert!(service.contains("REG_SZ") && service.contains("TestNic"));
        assert!(driver.contains("REG_SZ") && driver.contains(&format!(r"{NET_GUID}\0000")));
        assert!(class_guid.contains("REG_SZ") && class_guid.contains(NET_GUID));
        assert!(
            hardware_ids.contains("REG_MULTI_SZ") && hardware_ids.contains(hardware_id.as_str())
        );
        assert_eq!(config_flags.unwrap(), Some(0));
        assert!(
            !duplicated.unwrap().status.success(),
            "the hive must not contain an Enum\\PCI\\PCI level"
        );
        assert_eq!(donor_config_flags.unwrap(), Some(1));

        // The exact instance is now present, so re-arming must not rewrite it.
        let repeat = armer
            .arm_with_services(&hive, &config, true, &["TestNic".into()])
            .unwrap();
        assert!(
            repeat
                .plan
                .changes
                .iter()
                .all(|change| change.key != staged_key),
            "an already staged instance must not be staged again"
        );
        assert!(
            repeat
                .plan
                .warnings
                .iter()
                .all(|warning| !warning.contains("staged Boot NIC instance")),
            "an already staged instance must not be staged again: {:#?}",
            repeat.plan.warnings
        );

        // A sibling at another location is a different machine, so it must be
        // staged as its own instance instead of being treated as present.
        let sibling = WindowsBootArmConfig {
            expected_boot_nic_instances: vec![sibling_instance.clone()],
            ..config
        };
        let result = armer
            .arm_with_services(&hive, &sibling, true, &["TestNic".into()])
            .unwrap();
        let sibling_key = format!(r"ControlSet001\Enum\PCI\{device_id}\4&33333333&0&00E0");
        assert_eq!(
            result
                .plan
                .changes
                .iter()
                .filter(|change| change.key == sibling_key)
                .count(),
            5
        );
    }
}
