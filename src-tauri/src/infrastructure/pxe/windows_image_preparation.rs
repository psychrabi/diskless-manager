//! Transactional Windows image preparation.
//!
//! One mount operation owns both driver installation and SYSTEM-hive boot arming.
//! Any failure discards the DISM mount so partial changes are not committed.

use super::windows_boot_arming::{BootNicCriticalDevice, NETWORK_ADAPTER_CLASS_GUID};
use super::windows_driver_injection::collect_inf_files_with_recursion;
use super::windows_inf::{
    associated_service_names_for_architecture, boot_service_profiles_for_architecture,
    inspect_inf_file, installed_boot_nic_services, InfBootService,
};
use super::windows_personalization::{WindowsPersonalizationOutcome, WindowsPersonalizationPlan};
use super::{WindowsBootArmConfig, WindowsBootArmResult, WindowsBootArmer, WindowsDriverInjector};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowsReporterInstallConfig {
    pub server_url: String,
    pub export_package: bool,
    #[serde(default)]
    pub installation_verification: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_revision: Option<String>,
}

fn default_image_index() -> u32 {
    1
}

fn default_recursive() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum WindowsDriverInstallStrategy {
    #[default]
    OfflineDism,
    NexbootBootTime,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowsImagePreparationRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updates: Option<WindowsUpdatePlan>,
    #[serde(default)]
    pub image_path: PathBuf,
    pub driver_root: PathBuf,
    #[serde(default)]
    pub mount_root: Option<PathBuf>,
    #[serde(default = "default_image_index")]
    pub image_index: u32,
    #[serde(default = "default_recursive")]
    pub recursive: bool,
    #[serde(default)]
    pub commit: bool,
    #[serde(default)]
    pub boot_arm: WindowsBootArmConfig,
    #[serde(default)]
    pub iscsi: Option<super::windows_iscsi_servicing::WindowsIscsiConnection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reporter: Option<WindowsReporterInstallConfig>,
    #[serde(default)]
    pub driver_install_strategy: WindowsDriverInstallStrategy,
    /// Prefer registered drivers matching every expected boot NIC on this volume.
    #[serde(default)]
    pub prefer_installed_boot_drivers: bool,
    /// Opt-in identity, network and drive-letter cleanup for this clone. Only
    /// offline volume servicing applies it; the source image is never edited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personalization: Option<WindowsPersonalizationPlan>,
}

/// A trusted administrator supplies the expected digest independently of DISM.
/// Only sibling CAB/MSU files are allowed, in manifest order.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsUpdate {
    pub file: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsUpdatePlan {
    pub directory: PathBuf,
    pub packages: Vec<WindowsUpdate>,
}

impl WindowsUpdatePlan {
    /// Worker-local paths only. UNC paths and traversal must never cause a
    /// credential-bearing network access from the elevated worker.
    pub fn validate(&self, image: &Path) -> Result<()> {
        let local = |path: &Path| {
            let value = path.to_string_lossy();
            let bytes = value.as_bytes();
            bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'/' | b'\\')
                && !value[2..].contains(':')
                && !value.chars().any(char::is_control)
                && !value.split(['/', '\\']).any(|part| part == "..")
        };
        anyhow::ensure!(
            local(image)
                && image
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("wim"))
                && local(&self.directory),
            "updates require a local drive path for the WIM and package folder"
        );
        validate_packages(&self.packages)
    }
}

fn validate_packages(updates: &[WindowsUpdate]) -> Result<()> {
    anyhow::ensure!(
        (1..=32).contains(&updates.len()),
        "expected 1 to 32 update packages"
    );
    let mut names = BTreeSet::new();
    for update in updates {
        let name = update.file.to_ascii_lowercase();
        anyhow::ensure!(
            (name.ends_with(".msu") || name.ends_with(".cab"))
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && names.insert(name)
                && update.sha256.len() == 64
                && update.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid or duplicate update package"
        );
    }
    Ok(())
}

fn stage_updates(parent: &Path, updates: &[WindowsUpdate], stage: &Path) -> Result<()> {
    validate_packages(updates)?;
    for update in updates {
        let source = parent.join(&update.file);
        anyhow::ensure!(
            source.symlink_metadata()?.is_file(),
            "expected a regular update file"
        );
        // Service the private copy we hashed, even if the source is replaced.
        let copy = stage.join(&update.file);
        fs::copy(source, &copy)?;
        let mut hash = Sha256::new();
        std::io::copy(&mut fs::File::open(copy)?, &mut hash)?;
        anyhow::ensure!(
            format!("{:x}", hash.finalize()).eq_ignore_ascii_case(&update.sha256),
            "update package SHA-256 mismatch for {}",
            update.file
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowsImagePreparationResult {
    #[serde(default)]
    pub update_packages: Vec<WindowsUpdate>,
    /// Offline preparation does not prove firmware or OS handoff.
    #[serde(default)]
    pub cold_boot_validated: bool,
    pub image_path: String,
    pub image_index: u32,
    pub driver_root: String,
    pub mount_path: String,
    pub system_hive_path: String,
    pub drivers_added: usize,
    pub boot_arm: WindowsBootArmResult,
    pub committed: bool,
    /// Diff and apply status when the request carried a personalization plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personalization: Option<WindowsPersonalizationOutcome>,
}

#[derive(Debug, Clone)]
pub struct WindowsImagePreparer {
    driver_injector: WindowsDriverInjector,
    boot_armer: WindowsBootArmer,
}

/// Check an offline client volume before any driver or registry change.
///
/// A hibernated volume is refused: Windows would resume the saved session on
/// next boot and ignore the drivers and registry values written here.
fn validate_volume_request(request: &WindowsImagePreparationRequest) -> Result<()> {
    anyhow::ensure!(
        request.updates.is_none(),
        "updates are unavailable for client volumes"
    );
    if request.iscsi.is_some() || !request.image_path.is_dir() {
        bail!("an offline Windows volume is required");
    }
    super::windows_volume_safety::ensure_not_hibernated(&request.image_path)
}

struct OfflineWindowsImage<'a> {
    root: &'a Path,
    hive: &'a Path,
    architecture: &'a str,
}

impl WindowsImagePreparer {
    pub fn new() -> Result<Self> {
        Ok(Self {
            driver_injector: WindowsDriverInjector::new()?,
            boot_armer: WindowsBootArmer::new()?,
        })
    }

    pub fn prepare(
        &self,
        request: WindowsImagePreparationRequest,
    ) -> Result<WindowsImagePreparationResult> {
        if let Some(plan) = &request.updates {
            plan.validate(&request.image_path)?;
            anyhow::ensure!(
                request.iscsi.is_none() && request.mount_root.is_none(),
                "updates are limited to offline WIM preparation"
            );
        }
        self.prepare_with_updates(request, None)
    }

    /// Optional updates are restricted to a transactionally mounted WIM.
    pub fn prepare_with_updates(
        &self,
        request: WindowsImagePreparationRequest,
        manifest: Option<&Path>,
    ) -> Result<WindowsImagePreparationResult> {
        if let Some(connection) = &request.iscsi {
            anyhow::ensure!(manifest.is_none(), "updates require an offline WIM");
            return super::windows_iscsi_servicing::prepare(connection, &request);
        }
        validate_request(&request)?;

        let update_stage = (manifest.is_some() || request.updates.is_some())
            .then(TempDir::new)
            .transpose()?;
        let updates = match (manifest, update_stage.as_ref()) {
            (Some(path), Some(dir)) => {
                let packages: Vec<WindowsUpdate> = serde_json::from_slice(&fs::read(path)?)?;
                stage_updates(
                    path.parent().context("missing manifest directory")?,
                    &packages,
                    dir.path(),
                )?;
                packages
            }
            (None, Some(dir)) => {
                let plan = request.updates.as_ref().context("missing update plan")?;
                stage_updates(&plan.directory, &plan.packages, dir.path())?;
                plan.packages.clone()
            }
            _ => Vec::new(),
        };

        let temporary_mount = if request.mount_root.is_none() {
            Some(TempDir::new().context("failed to create temporary DISM mount directory")?)
        } else {
            None
        };

        let mount_path = request
            .mount_root
            .clone()
            .or_else(|| temporary_mount.as_ref().map(|dir| dir.path().to_path_buf()))
            .expect("mount path must exist");

        fs::create_dir_all(&mount_path)
            .with_context(|| format!("failed to create mount path {}", mount_path.display()))?;

        self.driver_injector
            .mount_index(&request.image_path, &mount_path, request.image_index)?;

        let operation = (|| -> Result<(usize, PathBuf, WindowsBootArmResult)> {
            if let Some(dir) = &update_stage {
                for update in &updates {
                    self.driver_injector
                        .add_update(&mount_path, &dir.path().join(&update.file))?;
                }
            }
            let (resolved_driver_root, _driver_archive_temp) =
                super::windows_driver_injection::resolve_driver_root(&request.driver_root)?;
            let architecture = windows_image_architecture(&mount_path)?;
            let selected_services =
                selected_driver_services(&resolved_driver_root, request.recursive, architecture)?;
            let drivers_added = self.driver_injector.add_drivers(
                &mount_path,
                &resolved_driver_root,
                request.recursive,
            )?;

            let system_hive = find_system_hive(&mount_path)?;
            let boot_arm = self.arm_prepared_image(
                OfflineWindowsImage {
                    root: &mount_path,
                    hive: &system_hive,
                    architecture,
                },
                &request,
                std::slice::from_ref(&resolved_driver_root),
                &selected_services,
            )?;

            Ok((drivers_added, system_hive, boot_arm))
        })();

        let (drivers_added, system_hive, boot_arm) = match operation {
            Ok(value) => value,
            Err(error) => {
                let cleanup = self.driver_injector.discard_mount(&mount_path);
                return match cleanup {
                    Ok(()) => Err(error),
                    Err(cleanup_error) => Err(error.context(format!(
                        "additionally failed to discard mounted Windows image: {cleanup_error:#}"
                    ))),
                };
            }
        };

        if request.commit {
            if let Err(error) = self.driver_injector.commit_mount(&mount_path) {
                if let Err(cleanup) = self.driver_injector.discard_mount(&mount_path) {
                    return Err(error.context(format!(
                        "commit failed and mount discard also failed: {cleanup:#}"
                    )));
                }
                return Err(error).context("failed to commit prepared Windows image");
            }
        } else {
            self.driver_injector
                .discard_mount(&mount_path)
                .context("failed to discard Windows image after dry-run preparation")?;
        }

        Ok(WindowsImagePreparationResult {
            cold_boot_validated: false,
            update_packages: updates,
            image_path: request.image_path.display().to_string(),
            image_index: request.image_index,
            driver_root: request.driver_root.display().to_string(),
            mount_path: mount_path.display().to_string(),
            system_hive_path: system_hive.display().to_string(),
            drivers_added,
            boot_arm,
            committed: request.commit,
            personalization: None,
        })
    }

    pub fn prepare_volume(
        &self,
        mut request: WindowsImagePreparationRequest,
        allow_empty_drivers: bool,
    ) -> Result<WindowsImagePreparationResult> {
        validate_volume_request(&request)?;
        // A personalization-only run carries no driver folder: the clone keeps
        // its installed drivers and only its identity is edited.
        let has_driver_root = request.driver_root.is_dir()
            || (request.driver_root.is_file()
                && request
                    .driver_root
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value.eq_ignore_ascii_case("zip")));
        let personalization_only = !has_driver_root && request.personalization.is_some();
        if !has_driver_root && !personalization_only {
            bail!("offline Windows volume and driver directory/zip are required");
        }
        let (resolved_driver_root, _driver_archive_temp) = if has_driver_root {
            super::windows_driver_injection::resolve_driver_root(&request.driver_root)?
        } else {
            (request.driver_root.clone(), None)
        };
        let architecture = windows_image_architecture(&request.image_path)?;
        let system_hive = find_system_hive(&request.image_path)?;
        let live_hive =
            PathBuf::from(std::env::var_os("SystemRoot").context("SystemRoot is not set")?)
                .join("System32/config/SYSTEM");
        if fs::canonicalize(&system_hive)? == fs::canonicalize(&live_hive)? {
            bail!("refusing to service the running Windows installation");
        }
        if request.commit {
            if let Some(reporter) = &request.reporter {
                validate_reporter_config(reporter)?;
            }
        }
        let offline_dism =
            request.driver_install_strategy == WindowsDriverInstallStrategy::OfflineDism;
        let catalog_services = if has_driver_root {
            selected_driver_services(&resolved_driver_root, request.recursive, architecture)
        } else {
            Ok(Vec::new())
        };
        // Without a catalog driver the image itself is the only possible source.
        let image_is_only_source = !personalization_only
            && allow_empty_drivers
            && catalog_services.as_ref().is_ok_and(Vec::is_empty);
        let existing =
            if offline_dism && (request.prefer_installed_boot_drivers || image_is_only_source) {
                self.installed_boot_nics(&system_hive, architecture, &request.boot_arm)?
            } else {
                None
            };
        let in_box = if existing.is_none() && offline_dism && image_is_only_source {
            self.driver_store_boot_nics(
                &request.image_path,
                &system_hive,
                architecture,
                &request.boot_arm,
            )?
        } else {
            None
        };
        let (selected, drivers_added, staged_driver_roots) = if let Some(bindings) = existing {
            let selected = bindings
                .iter()
                .map(|binding| binding.service.clone())
                .collect();
            request.boot_arm.critical_device_boot_nic = None;
            request.boot_arm.critical_device_boot_nics = bindings;
            (selected, 0, Vec::new())
        } else if let Some(in_box) = in_box {
            // Already staged in the image, so there is nothing for DISM to add.
            // Arming reflects the service exactly as for an injected package.
            let selected = in_box
                .bindings
                .iter()
                .map(|binding| binding.service.clone())
                .collect();
            request.boot_arm.critical_device_boot_nic = None;
            request.boot_arm.critical_device_boot_nics = in_box.bindings;
            (selected, 0, in_box.packages)
        } else {
            let selected = catalog_services?;
            ensure_driver_selection(&selected, allow_empty_drivers || personalization_only)?;
            let added = if selected.is_empty() {
                0
            } else {
                self.driver_injector.add_drivers(
                    &request.image_path,
                    &resolved_driver_root,
                    request.recursive,
                )?
            };
            (selected, added, vec![resolved_driver_root.clone()])
        };
        let boot_arm = self.arm_prepared_image(
            OfflineWindowsImage {
                root: &request.image_path,
                hive: &system_hive,
                architecture,
            },
            &request,
            &staged_driver_roots,
            &selected,
        )?;
        // Identity and network personalization runs after boot arming so a
        // failure leaves the boot contract in place, and before the reporter is
        // installed so the reported identity matches the personalized one.
        // A dry run returns the diff without writing.
        let personalization = match request.personalization.as_ref() {
            Some(plan) => Some(super::windows_personalization::apply(
                &system_hive,
                plan,
                request.boot_arm.allow_dirty_hive,
                request.commit,
            )?),
            None => None,
        };
        if request.driver_install_strategy == WindowsDriverInstallStrategy::NexbootBootTime {
            super::windows_nexboot_adaptation::stage(
                &request.image_path,
                &resolved_driver_root,
                request.recursive,
            )?;
        }
        if request.commit {
            if let Some(reporter) = &request.reporter {
                install_reporter(&request.image_path, &system_hive, reporter)?;
            }
        }
        Ok(WindowsImagePreparationResult {
            cold_boot_validated: false,
            update_packages: Vec::new(),
            image_path: request.image_path.display().to_string(),
            image_index: 0,
            driver_root: request.driver_root.display().to_string(),
            mount_path: request.image_path.display().to_string(),
            system_hive_path: system_hive.display().to_string(),
            drivers_added,
            boot_arm,
            committed: request.commit,
            personalization,
        })
    }

    /// Arm the offline SYSTEM hive. Packages that are staged but not installed
    /// need service profiles; installed drivers already have service entries.
    fn arm_prepared_image(
        &self,
        image: OfflineWindowsImage<'_>,
        request: &WindowsImagePreparationRequest,
        staged_driver_roots: &[PathBuf],
        selected: &[String],
    ) -> Result<WindowsBootArmResult> {
        let profiles = if staged_driver_roots.is_empty() {
            Vec::new()
        } else {
            missing_service_profiles(MissingServiceProfileRequest {
                armer: &self.boot_armer,
                hive: image.hive,
                root: image.root,
                drivers: staged_driver_roots,
                recursive: request.recursive,
                selected,
                architecture: image.architecture,
                boot_nic_groups: request.boot_arm.expected_nic_groups(),
                allow_dirty_hive: request.boot_arm.allow_dirty_hive,
            })?
        };
        self.boot_armer
            .arm_with_profiles(
                image.hive,
                &request.boot_arm,
                request.commit,
                selected,
                &profiles,
            )
            .context("failed to prepare Windows SYSTEM hive for network boot")
    }

    fn installed_boot_nics(
        &self,
        hive: &Path,
        architecture: &str,
        config: &WindowsBootArmConfig,
    ) -> Result<Option<Vec<BootNicCriticalDevice>>> {
        let windows = hive
            .ancestors()
            .nth(3)
            .context("SYSTEM hive has no Windows directory")?;
        let candidates = scan_installed_nics(windows, architecture, config.expected_nic_groups())?;
        if candidates.iter().any(|(_, services)| services.is_empty()) || candidates.is_empty() {
            return Ok(None);
        }
        let paths = self.boot_armer.installed_driver_paths(
            hive,
            candidates
                .iter()
                .flat_map(|(_, services)| services.iter().cloned())
                .collect(),
            config.allow_dirty_hive,
        )?;
        Ok(bind_installed_nics(windows, candidates, &paths))
    }

    /// Find boot NIC drivers that ship in the image's driver store but were
    /// never installed, because the image was built on different hardware.
    fn driver_store_boot_nics(
        &self,
        image_root: &Path,
        hive: &Path,
        architecture: &str,
        config: &WindowsBootArmConfig,
    ) -> Result<Option<DriverStoreBootNics>> {
        let Some(found) = scan_driver_store_nics(
            image_root,
            architecture,
            config.expected_nic_groups(),
            config.boot_driver_inf_sha256.as_deref(),
        )?
        else {
            return Ok(None);
        };
        // A service that is registered but was not accepted as installed has a
        // broken registration. Arming would keep it, so do not touch it.
        let registered = self.boot_armer.inspect_with_policy(
            hive,
            &found
                .bindings
                .iter()
                .map(|binding| binding.service.clone())
                .collect::<Vec<_>>(),
            config.allow_dirty_hive,
        )?;
        if let Some(binding) = found.bindings.iter().find(|binding| {
            registered
                .existing_services
                .iter()
                .any(|service| service.eq_ignore_ascii_case(&binding.service))
        }) {
            bail!(
                "boot NIC service {} is registered in the image without a usable driver binary; repair or reinstall that driver first",
                binding.service
            );
        }
        Ok(Some(found))
    }
}

/// Boot NIC drivers taken from the image's own driver store.
#[derive(Debug)]
struct DriverStoreBootNics {
    bindings: Vec<BootNicCriticalDevice>,
    packages: Vec<PathBuf>,
}

/// Match every boot NIC to one staged driver package. `None` means that some
/// NIC has no staged driver; several candidates for one NIC are an error,
/// because choosing between them is Plug and Play's job, not ours. A saved card
/// settles it with the checksum of the INF that Plug and Play chose for it.
fn scan_driver_store_nics(
    image_root: &Path,
    architecture: &str,
    groups: &[Vec<String>],
    inf_sha256: Option<&str>,
) -> Result<Option<DriverStoreBootNics>> {
    let ids_by_group = boot_nic_pci_ids(groups);
    let store = image_root.join("Windows/System32/DriverStore/FileRepository");
    if ids_by_group.is_empty() || ids_by_group.iter().any(Vec::is_empty) || !store.is_dir() {
        return Ok(None);
    }
    let mut found = vec![BTreeSet::new(); ids_by_group.len()];
    for folder in fs::read_dir(&store).context("failed to list the image's driver store")? {
        let folder = folder?;
        if !folder.file_type()?.is_dir() {
            continue;
        }
        for file in fs::read_dir(folder.path())? {
            let file = file?;
            if !file.file_type()?.is_file()
                || !file
                    .path()
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("inf"))
                || file.metadata()?.len() > MAX_INF_BYTES
            {
                continue;
            }
            // An INF this parser cannot read is not a usable candidate.
            let Ok(services) =
                installed_boot_nic_services(&file.path(), architecture, &ids_by_group)
            else {
                continue;
            };
            for (matches, services) in found.iter_mut().zip(services) {
                matches.extend(
                    services
                        .into_iter()
                        .map(|service| (service.to_ascii_lowercase(), folder.path())),
                );
            }
        }
    }
    let mut bindings = Vec::new();
    let mut packages = BTreeSet::new();
    for (hardware_ids, mut matches) in ids_by_group.into_iter().zip(found) {
        if let Some(inf_sha256) = inf_sha256.filter(|_| matches.len() > 1) {
            let mut chosen = BTreeSet::new();
            for entry in &matches {
                if holds_inf(&entry.1, inf_sha256)? {
                    chosen.insert(entry.clone());
                }
            }
            if !chosen.is_empty() {
                matches = chosen;
            }
        }
        if matches.len() > 1 {
            let names: Vec<_> = matches
                .iter()
                .filter_map(|(_, package)| package.file_name())
                .map(|name| name.to_string_lossy())
                .collect();
            bail!(
                "several drivers in the image match the boot NIC ({}); import the right one into the driver catalog",
                names.join(", ")
            );
        }
        let Some((service, package)) = matches.into_iter().next() else {
            return Ok(None);
        };
        bindings.push(BootNicCriticalDevice {
            service,
            class_guid: Some(NETWORK_ADAPTER_CLASS_GUID.to_owned()),
            hardware_ids,
        });
        packages.insert(package);
    }
    Ok(Some(DriverStoreBootNics {
        bindings,
        packages: packages.into_iter().collect(),
    }))
}

/// Whether a driver package contains the INF with this SHA-256.
fn holds_inf(package: &Path, inf_sha256: &str) -> Result<bool> {
    for inf in collect_inf_files_with_recursion(package, false)? {
        if format!("{:x}", Sha256::digest(fs::read(&inf)?)).eq_ignore_ascii_case(inf_sha256) {
            return Ok(true);
        }
    }
    Ok(false)
}

const MAX_INF_BYTES: u64 = 4 * 1024 * 1024;

/// The most specific PCI hardware IDs of each boot NIC.
fn boot_nic_pci_ids(groups: &[Vec<String>]) -> Vec<Vec<String>> {
    groups
        .iter()
        .map(|group| {
            let mut ids: Vec<_> = group
                .iter()
                .filter(|id| {
                    let id = id.to_ascii_uppercase();
                    id.starts_with("PCI\\VEN_") && id.contains("&DEV_") && !id[4..].contains('\\')
                })
                .cloned()
                .collect();
            if ids
                .iter()
                .any(|id| id.to_ascii_uppercase().contains("&SUBSYS_"))
            {
                ids.retain(|id| id.to_ascii_uppercase().contains("&SUBSYS_"));
            }
            ids
        })
        .collect()
}

fn scan_installed_nics(
    windows: &Path,
    architecture: &str,
    groups: &[Vec<String>],
) -> Result<Vec<(Vec<String>, BTreeSet<String>)>> {
    let ids_by_group = boot_nic_pci_ids(groups);
    if ids_by_group.is_empty() || ids_by_group.iter().any(Vec::is_empty) {
        return Ok(Vec::new());
    }
    let entries = match fs::read_dir(windows.join("INF")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("failed to list the image's published drivers"),
    };
    let mut services_by_group = vec![BTreeSet::new(); ids_by_group.len()];
    for (index, entry) in entries.enumerate() {
        // shortcut: fall back to catalog selection on unusually large INF stores, until indexed scanning is needed.
        if index == 8192 {
            return Ok(Vec::new());
        }
        let entry = entry?;
        if !entry.file_type()?.is_file()
            || !entry
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("inf"))
            || entry.metadata()?.len() > MAX_INF_BYTES
        {
            continue;
        }
        if let Ok(found) = installed_boot_nic_services(&entry.path(), architecture, &ids_by_group) {
            for (services, found) in services_by_group.iter_mut().zip(found) {
                services.extend(
                    found
                        .into_iter()
                        .map(|service| service.to_ascii_lowercase()),
                );
            }
        }
    }
    Ok(ids_by_group.into_iter().zip(services_by_group).collect())
}

fn bind_installed_nics(
    windows: &Path,
    candidates: Vec<(Vec<String>, BTreeSet<String>)>,
    paths: &BTreeMap<String, String>,
) -> Option<Vec<BootNicCriticalDevice>> {
    let windows = windows.canonicalize().ok()?;
    candidates
        .into_iter()
        .map(|(hardware_ids, services)| {
            let mut available = services.into_iter().filter(|service| {
                paths
                    .get(service)
                    .is_some_and(|path| installed_driver_binary(&windows, path))
            });
            let service = available.next()?;
            if available.next().is_some() {
                return None;
            }
            Some(BootNicCriticalDevice {
                service,
                class_guid: Some(NETWORK_ADAPTER_CLASS_GUID.to_owned()),
                hardware_ids,
            })
        })
        .collect()
}

fn installed_driver_binary(windows: &Path, path: &str) -> bool {
    super::windows_boot_arming::resolve_nic_driver_binary(windows, path).is_some()
}

pub(crate) const REPORTER_SERVICE: &str = "DisklessManagerReporter";
pub(crate) const REPORTER_IMAGE_PATH: &str = r#""%ProgramFiles%\Diskless Manager\diskless-windows-servicer.exe" report-service "%ProgramData%\Diskless Manager\client-report.json""#;

fn install_reporter(
    image_root: &Path,
    system_hive: &Path,
    config: &WindowsReporterInstallConfig,
) -> Result<()> {
    let source =
        std::env::current_exe().context("failed to locate the Windows reporter executable")?;
    let install_dir = image_root.join("Program Files/Diskless Manager");
    let data_dir = image_root.join("ProgramData/Diskless Manager");
    let executable = install_dir.join("diskless-windows-servicer.exe");
    let config_path = data_dir.join("client-report.json");
    fs::create_dir_all(&install_dir).context("failed to create offline reporter directory")?;
    fs::create_dir_all(&data_dir).context("failed to create offline reporter config directory")?;
    fs::copy(source, &executable).context("failed to copy reporter into offline Windows image")?;
    fs::write(&config_path, serde_json::to_vec(config)?)
        .context("failed to write offline reporter config")?;

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock is before Unix epoch")?
        .as_nanos();
    let mount = format!(
        "HKLM\\DISKLESS_MANAGER_REPORTER_{}_{}",
        std::process::id(),
        nonce
    );
    let load = run_reg(&["load", &mount, &system_hive.display().to_string()]);
    if let Err(error) = load {
        let _ = fs::remove_file(executable);
        let _ = fs::remove_file(config_path);
        return Err(error).context("failed to load offline SYSTEM hive for reporter service");
    }
    let operation = (|| -> Result<()> {
        let select = format!("{mount}\\Select");
        let mut control_sets = Vec::new();
        for name in ["Current", "Default", "LastKnownGood"] {
            let output = run_reg(&["query", &select, "/v", name])?;
            if output.status.success() {
                let value = parse_select_value(&String::from_utf8_lossy(&output.stdout), name)?;
                if value == 0 && name != "LastKnownGood" {
                    bail!("offline SYSTEM Select\\{name} must identify an existing control set");
                }
                if value != 0 && !control_sets.contains(&value) {
                    control_sets.push(value);
                }
            } else if name != "LastKnownGood" {
                bail!(
                    "failed to read offline SYSTEM Select\\{name}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
        }
        for control_set in control_sets {
            let key = format!("{mount}\\ControlSet{control_set:03}\\Services\\{REPORTER_SERVICE}");
            for (name, kind, value) in [
                (
                    "ImagePath",
                    "REG_EXPAND_SZ",
                    REPORTER_IMAGE_PATH.to_string(),
                ),
                ("ObjectName", "REG_SZ", "LocalSystem".to_string()),
                ("Start", "REG_DWORD", "2".to_string()),
                ("Type", "REG_DWORD", "16".to_string()),
                ("ErrorControl", "REG_DWORD", "1".to_string()),
                (
                    "DisplayName",
                    "REG_SZ",
                    "Diskless Manager Reporter".to_string(),
                ),
            ] {
                let args = registry_add_args(&key, name, kind, &value);
                let output = run_reg(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
                if !output.status.success() {
                    bail!(
                        "failed to configure offline reporter service {name}: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    );
                }
            }
        }
        Ok(())
    })();
    let unload = run_reg(&["unload", &mount]).and_then(|output| {
        if output.status.success() {
            Ok(())
        } else {
            bail!(
                "failed to unload offline SYSTEM hive: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
        }
    });
    match (operation, unload) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error),
        (Err(error), Err(unload_error)) => Err(error.context(format!(
            "additionally failed to unload offline SYSTEM hive: {unload_error:#}"
        ))),
    }
}

fn validate_reporter_config(config: &WindowsReporterInstallConfig) -> Result<()> {
    validate_report_origin(&config.server_url)?;
    let valid_revision = config
        .image_revision
        .as_deref()
        .is_some_and(|revision| !revision.trim().is_empty() && revision.len() <= 128);
    if !config.installation_verification && (!config.export_package || !valid_revision) {
        bail!("offline reporter configuration must contain an HTTP(S) origin, package export, and valid image revision");
    }
    Ok(())
}

pub fn validate_report_origin(value: &str) -> Result<()> {
    let authority = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .context("report server URL must be an HTTP(S) origin")?;
    if authority.is_empty() || authority.contains(['/', '?', '#', '@', ' ', '\\']) {
        bail!("report server URL must be an HTTP(S) origin without credentials, path, query, or fragment");
    }
    let (host, port) = if authority.starts_with('[') {
        let end = authority
            .find(']')
            .context("invalid IPv6 report server host")?;
        authority[1..end].parse::<std::net::Ipv6Addr>()?;
        let suffix = &authority[end + 1..];
        let port = if suffix.is_empty() {
            None
        } else {
            Some(
                suffix
                    .strip_prefix(':')
                    .context("invalid report server port")?,
            )
        };
        ("ipv6", port)
    } else {
        let (host, port) = authority
            .split_once(':')
            .map_or((authority, None), |(host, port)| (host, Some(port)));
        if host.contains(':') {
            bail!("IPv6 report server hosts must use brackets");
        }
        (host, port)
    };
    if host.is_empty()
        || (!host.eq("ipv6")
            && (!host
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == b'.' || ch == b'-')
                || host.starts_with('.')
                || host.ends_with('.')
                || host.contains("..")))
        || port.is_some_and(|value| value.is_empty() || value.parse::<u16>().is_err())
    {
        bail!("report server URL has an invalid host or port");
    }
    Ok(())
}

fn run_reg(args: &[&str]) -> Result<std::process::Output> {
    std::process::Command::new("reg.exe")
        .args(args)
        .output()
        .context("failed to execute reg.exe")
}

fn parse_select_value(output: &str, name: &str) -> Result<u32> {
    let current = output
        .lines()
        .filter_map(|line| {
            let words = line.split_whitespace().collect::<Vec<_>>();
            if !words.first()?.eq_ignore_ascii_case(name) {
                return None;
            }
            let index = words.iter().position(|word| *word == "REG_DWORD")?;
            words
                .get(index + 1)?
                .strip_prefix("0x")?
                .parse::<u32>()
                .ok()
        })
        .next()
        .filter(|value| *value <= 999)
        .with_context(|| format!("offline SYSTEM hive has no valid Select\\{name} DWORD"))?;
    Ok(current)
}

fn registry_add_args(key: &str, name: &str, kind: &str, value: &str) -> Vec<String> {
    ["add", key, "/v", name, "/t", kind, "/d", value, "/f"]
        .into_iter()
        .map(str::to_string)
        .collect()
}

struct MissingServiceProfileRequest<'a> {
    armer: &'a WindowsBootArmer,
    hive: &'a Path,
    root: &'a Path,
    drivers: &'a [PathBuf],
    recursive: bool,
    selected: &'a [String],
    architecture: &'a str,
    boot_nic_groups: &'a [Vec<String>],
    allow_dirty_hive: bool,
}

/// Locate the exact INF that DISM staged, rather than trusting a binary
/// supplied alongside the uploaded INF. An ambiguous digest is not reusable.
struct StagedDriverStore {
    packages: HashMap<[u8; 32], Vec<PathBuf>>,
}

impl StagedDriverStore {
    fn scan(image_root: &Path) -> Result<Self> {
        let store = image_root.join("Windows/System32/DriverStore/FileRepository");
        let mut packages: HashMap<_, Vec<_>> = HashMap::new();
        if store.is_dir() {
            for entry in fs::read_dir(&store)? {
                let folder = entry?.path();
                if !folder.is_dir() {
                    continue;
                }
                for file in fs::read_dir(&folder)? {
                    let file = file?.path();
                    if file
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("inf"))
                    {
                        packages
                            .entry(inf_digest(&file)?)
                            .or_default()
                            .push(folder.clone());
                    }
                }
            }
        }
        Ok(Self { packages })
    }

    fn package_for(&self, inf: &Path, service: &str) -> Result<&Path> {
        let digest = inf_digest(inf)?;
        match self.packages.get(&digest).map(Vec::as_slice) {
            Some([package]) => Ok(package),
            _ => bail!("DISM-staged package must be uniquely identifiable for {service}"),
        }
    }
}

fn inf_digest(path: &Path) -> Result<[u8; 32]> {
    Ok(Sha256::digest(fs::read(path)?).into())
}

/// Resolve the declared SYS file inside its staged package. DIRID 12 needs
/// the driver in System32/drivers; DIRID 13 loads from the DriverStore itself.
fn staged_service_binary(image_root: &Path, package: &Path, declaration: &str) -> Result<String> {
    let (directory, filename) = declaration
        .split_once('\\')
        .context("unsupported service binary path")?;
    if !["%12%", "%13%"].contains(&directory)
        || filename.contains(['\\', '/', '%', ':'])
        || filename == ".."
        || filename.is_empty()
    {
        bail!("unsupported service binary {declaration}; install this NIC in the image first");
    }
    let binary = package.join(filename);
    let canonical = fs::canonicalize(&binary)?;
    if !canonical.starts_with(fs::canonicalize(package)?) || !binary.is_file() {
        bail!("service binary escaped its staged package");
    }
    let relative = if directory == "%13%" {
        binary
            .strip_prefix(image_root)?
            .to_string_lossy()
            .replace('/', "\\")
    } else {
        let destination = image_root.join("Windows/System32/drivers").join(filename);
        if destination.exists() && fs::read(&destination)? != fs::read(&binary)? {
            bail!("refusing to replace a different existing boot driver binary");
        }
        if !destination.exists() {
            fs::copy(&binary, &destination)?;
        }
        format!("Windows\\System32\\drivers\\{filename}")
    };
    let relative = relative
        .strip_prefix("Windows\\")
        .context("invalid staged driver path")?;
    Ok(format!("\\SystemRoot\\{relative}"))
}

fn missing_service_profiles(
    request: MissingServiceProfileRequest<'_>,
) -> Result<Vec<InfBootService>> {
    let MissingServiceProfileRequest {
        armer,
        hive,
        root,
        drivers,
        recursive,
        selected,
        architecture,
        boot_nic_groups,
        allow_dirty_hive,
    } = request;
    let inventory = armer.inspect_with_policy(hive, selected, allow_dirty_hive)?;
    if selected.is_empty() {
        return Ok(Vec::new());
    }
    let missing: BTreeSet<_> = selected
        .iter()
        .filter(|s| {
            !inventory
                .existing_services
                .iter()
                .any(|e| e.eq_ignore_ascii_case(s))
        })
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let mut profiles = BTreeMap::new();
    let mut store = None;
    let mut infs = Vec::new();
    for root in drivers.iter().filter(|root| root.is_dir()) {
        infs.extend(collect_inf_files_with_recursion(root, recursive)?);
    }
    for inf in infs {
        let metadata = inspect_inf_file(&inf)?;
        if !metadata.is_network_class
            || !metadata
                .associated_service_names
                .iter()
                .any(|s| missing.contains(&s.to_ascii_lowercase()))
        {
            continue;
        }
        let mut reflected =
            boot_service_profiles_for_architecture(&inf, architecture, boot_nic_groups)?
                .into_iter()
                .filter(|profile| missing.contains(&profile.name.to_ascii_lowercase()))
                .peekable();
        let Some(first) = reflected.peek() else {
            continue;
        };
        if store.is_none() {
            store = Some(StagedDriverStore::scan(root)?);
        }
        let package = store
            .as_ref()
            .context("missing staged DriverStore index")?
            .package_for(&inf, &first.name)?;
        for mut profile in reflected {
            profile.binary = staged_service_binary(root, package, &profile.binary)?;
            let key = profile.name.to_ascii_lowercase();
            if let Some(old) = profiles.insert(key, profile.clone()) {
                if old != profile {
                    bail!("selected packages have conflicting service declarations");
                }
            }
        }
    }
    Ok(profiles.into_values().collect())
}

fn selected_driver_services(
    driver_root: &Path,
    recursive: bool,
    architecture: &str,
) -> Result<Vec<String>> {
    let mut services = BTreeSet::new();
    for inf in collect_inf_files_with_recursion(driver_root, recursive)? {
        let metadata = inspect_inf_file(&inf)?;
        if metadata.is_network_class {
            let associated_services =
                associated_service_names_for_architecture(&inf, architecture)?;
            if associated_services.is_empty() {
                bail!("cannot resolve the associated NIC service in {}; Include/Needs or unresolved INF flags require Windows installation before boot arming", inf.display());
            }
            services.extend(associated_services);
        }
    }
    Ok(services.into_iter().collect())
}

fn ensure_driver_selection(services: &[String], allow_empty_drivers: bool) -> Result<()> {
    anyhow::ensure!(
        allow_empty_drivers || !services.is_empty(),
        "driver root contains no supported Windows driver packages"
    );
    Ok(())
}

pub fn servicing_available() -> bool {
    WindowsDriverInjector::new().is_ok() && WindowsBootArmer::new().is_ok()
}

fn validate_request(request: &WindowsImagePreparationRequest) -> Result<()> {
    // A WIM is a master to be published, not a client volume: personalizing it
    // would bake one client's identity into every clone of the image.
    if request.personalization.is_some() {
        bail!("personalization requires offline servicing of a job-owned Windows volume");
    }
    if request.driver_install_strategy == WindowsDriverInstallStrategy::NexbootBootTime
        && !request.image_path.is_dir()
    {
        bail!("NexBoot boot-time adaptation is only supported for offline Windows volume servicing; WIM preparation uses Offline DISM");
    }
    if request.image_index == 0 {
        bail!("Windows image index must be greater than zero");
    }
    if !request.image_path.is_file() {
        bail!(
            "Windows image does not exist: {}",
            request.image_path.display()
        );
    }
    if !request.driver_root.is_dir()
        && !(request.driver_root.is_file()
            && request
                .driver_root
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("zip")))
    {
        bail!(
            "driver root does not exist or is not a directory/zip: {}",
            request.driver_root.display()
        );
    }
    if request
        .mount_root
        .as_ref()
        .is_some_and(|path| path.exists() && !path.is_dir())
    {
        bail!(
            "mount path is not a directory: {}",
            request
                .mount_root
                .as_ref()
                .expect("mount root was validated as present")
                .display()
        );
    }
    Ok(())
}

fn find_system_hive(mount_path: &Path) -> Result<PathBuf> {
    let canonical = mount_path.join("Windows").join("System32").join("config");
    if canonical.is_dir() {
        if let Some(path) = find_case_insensitive_file(&canonical, "SYSTEM")? {
            return Ok(path);
        }
    }

    bail!(
        "mounted image does not contain Windows/System32/config/SYSTEM under {}",
        mount_path.display()
    )
}

fn windows_image_architecture(image_root: &Path) -> Result<&'static str> {
    let kernel = image_root.join("Windows/System32/ntoskrnl.exe");
    let bytes = fs::read(&kernel)
        .with_context(|| format!("failed to read target Windows kernel {}", kernel.display()))?;
    if bytes.get(..2) != Some(b"MZ") || bytes.len() < 0x40 {
        bail!("target Windows kernel has an invalid PE header");
    }
    let pe_offset = u32::from_le_bytes(
        bytes[0x3c..0x40]
            .try_into()
            .context("target Windows kernel PE offset is invalid")?,
    ) as usize;
    let signature = bytes
        .get(pe_offset..pe_offset.saturating_add(4))
        .context("target Windows kernel PE signature is truncated")?;
    if signature != b"PE\0\0" {
        bail!("target Windows kernel has an invalid PE signature");
    }
    let machine = u16::from_le_bytes(
        bytes
            .get(pe_offset + 4..pe_offset + 6)
            .context("target Windows kernel machine field is truncated")?
            .try_into()
            .context("target Windows kernel machine field is invalid")?,
    );
    match machine {
        0x014c => Ok("x86"),
        0x8664 => Ok("x64"),
        0xaa64 => Ok("arm64"),
        _ => bail!("unsupported target Windows kernel machine type 0x{machine:04x}"),
    }
}

fn find_case_insensitive_file(directory: &Path, name: &str) -> Result<Option<PathBuf>> {
    for entry in fs::read_dir(directory)
        .with_context(|| format!("failed to read {}", directory.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|value| value.eq_ignore_ascii_case(name))
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_are_verified_in_a_private_copy_before_mount() {
        let src = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        let package = src.path().join("kb.msu");
        fs::write(&package, b"known").unwrap();
        let mut plan = WindowsUpdatePlan {
            directory: r"C:\Updates".into(),
            packages: vec![WindowsUpdate {
                file: "kb.msu".into(),
                sha256: format!("{:x}", Sha256::digest(b"known")),
            }],
        };
        let image = Path::new(r"C:\Images\master.wim");
        plan.validate(image).unwrap();
        assert!(plan
            .validate(Path::new(r"\\host\share\master.wim"))
            .is_err());
        stage_updates(src.path(), &plan.packages, stage.path()).unwrap();
        fs::write(&package, b"changed").unwrap();
        assert_eq!(fs::read(stage.path().join("kb.msu")).unwrap(), b"known");
        assert!(stage_updates(
            src.path(),
            &plan.packages,
            tempfile::tempdir().unwrap().path()
        )
        .is_err());
        plan.packages[0].file = "../kb.msu".into();
        assert!(plan.validate(image).is_err());
    }

    #[test]
    fn reuses_a_registered_nic_matching_the_image_architecture_and_client() {
        let root = tempfile::tempdir().unwrap();
        let windows = root.path().join("Windows");
        let inf = windows.join("INF");
        let drivers = windows.join("System32/drivers");
        fs::create_dir_all(&inf).unwrap();
        fs::create_dir_all(&drivers).unwrap();
        fs::write(drivers.join("BootNic.sys"), "fixture").unwrap();
        fs::write(
            inf.join("oem11.inf"),
            r#"
[Version]
Class=Net
[Manufacturer]
Vendor=Models,NTamd64,NTarm64
[Models.NTamd64]
Adapter=Nic,PCI\VEN_1234&DEV_ABCD
DifferentAdapter=Other,PCI\VEN_1234&DEV_1111
[Models.NTarm64]
ArmAdapter=Arm,PCI\VEN_1234&DEV_ABCD
[Nic.NTamd64.Services]
AddService=BootNic,0x2,Driver
AddService=Filter,0,Driver
[Other.NTamd64.Services]
AddService=WrongNic,0x2,Driver
[Arm.NTarm64.Services]
AddService=WrongArch,0x2,Driver
"#,
        )
        .unwrap();
        let client = vec![vec![
            r"PCI\VEN_1234&DEV_ABCD&SUBSYS_00011111".to_owned(),
            r"PCI\CC_020000".to_owned(),
        ]];
        let groups = scan_installed_nics(&windows, "amd64", &client).unwrap();
        assert_eq!(groups[0].1, BTreeSet::from(["bootnic".to_owned()]));

        assert!(bind_installed_nics(&windows, groups.clone(), &BTreeMap::new()).is_none());
        let mut paths = BTreeMap::from([(
            "bootnic".to_owned(),
            r"\SystemRoot\System32\drivers\missing.sys".to_owned(),
        )]);
        assert!(bind_installed_nics(&windows, groups.clone(), &paths).is_none());
        paths.insert(
            "bootnic".to_owned(),
            r"\SystemRoot\System32\drivers\BootNic.sys".to_owned(),
        );
        let bindings = bind_installed_nics(&windows, groups.clone(), &paths).unwrap();
        assert_eq!(bindings[0].hardware_ids, client[0][..1]);
        assert_eq!(bindings[0].service, "bootnic");
        assert_eq!(
            bindings[0].class_guid.as_deref(),
            Some(NETWORK_ADAPTER_CLASS_GUID)
        );

        // One published INF supports both adapters, but the first adapter's
        // service cannot substitute for a missing driver on the second.
        let two_clients = vec![client[0].clone(), vec![r"PCI\VEN_1234&DEV_1111".to_owned()]];
        let two_groups = scan_installed_nics(&windows, "amd64", &two_clients).unwrap();
        assert!(bind_installed_nics(&windows, two_groups.clone(), &paths).is_none());
        fs::write(drivers.join("OtherNic.sys"), "fixture").unwrap();
        paths.insert("wrongnic".into(), r"System32\drivers\OtherNic.sys".into());
        let bindings = bind_installed_nics(&windows, two_groups, &paths).unwrap();
        assert_eq!(
            bindings
                .iter()
                .map(|binding| binding.service.as_str())
                .collect::<Vec<_>>(),
            ["bootnic", "wrongnic"]
        );

        let mut ambiguous = groups;
        ambiguous[0].1.insert("anothernic".to_owned());
        paths.insert(
            "anothernic".to_owned(),
            r"%SystemRoot%\System32\drivers\BootNic.sys".to_owned(),
        );
        assert!(bind_installed_nics(&windows, ambiguous, &paths).is_none());
        assert!(!installed_driver_binary(
            &windows,
            r"System32\..\BootNic.sys"
        ));
    }

    #[test]
    fn a_staged_but_never_installed_driver_covers_the_boot_nic() {
        let image = tempfile::tempdir().unwrap();
        let store = image
            .path()
            .join("Windows/System32/DriverStore/FileRepository");
        let inf = |service: &str, device: &str| {
            format!(
                r#"
[Version]
Class=Net
[Manufacturer]
Vendor=Models,NTamd64.10.0.1
[Models.NTamd64.10.0.1]
Adapter=Nic.10.0.1,PCI\VEN_8086&DEV_{device}
[Nic.10.0.1.Services]
AddService={service},2,Driver
[Driver]
ServiceType=1
StartType=3
ErrorControl=1
ServiceBinary=%12%\{service}.sys
"#
            )
        };
        let package = store.join("net1ic64.inf_amd64_one");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("net1ic64.inf"), inf("e1i68x64", "10D3")).unwrap();
        fs::write(package.join("e1i68x64.sys"), b"driver").unwrap();
        let nic = |device: &str| vec![format!(r"PCI\VEN_8086&DEV_{device}&SUBSYS_00008086")];

        let found = scan_driver_store_nics(image.path(), "amd64", &[nic("10D3")], None)
            .unwrap()
            .unwrap();
        assert_eq!(found.packages, std::slice::from_ref(&package));
        assert_eq!(found.bindings[0].service, "e1i68x64");
        assert_eq!(found.bindings[0].hardware_ids, nic("10D3"));

        // Every NIC must be covered, and an unknown NIC never borrows a driver.
        assert!(
            scan_driver_store_nics(image.path(), "amd64", &[nic("10D3"), nic("FFFF")], None)
                .unwrap()
                .is_none()
        );
        assert!(
            scan_driver_store_nics(image.path(), "amd64", &[Vec::new()], None)
                .unwrap()
                .is_none()
        );

        // Two versions of a driver are ambiguous, even for the same service.
        let newer = store.join("net1ic64.inf_amd64_two");
        fs::create_dir_all(&newer).unwrap();
        fs::write(
            newer.join("net1ic64.inf"),
            inf("e1i68x64", "10D3") + "; newer",
        )
        .unwrap();
        let error =
            scan_driver_store_nics(image.path(), "amd64", &[nic("10D3")], None).unwrap_err();
        assert!(error.to_string().contains("several drivers"), "{error:#}");

        // A saved card names the one it was set up with.
        let digest = format!(
            "{:X}",
            Sha256::digest(fs::read(newer.join("net1ic64.inf")).unwrap())
        );
        let scan =
            |digest| scan_driver_store_nics(image.path(), "amd64", &[nic("10D3")], Some(digest));
        let found = scan(digest.as_str()).unwrap().unwrap();
        assert_eq!(found.packages, [newer]);
        assert!(scan("another driver").is_err());
    }

    #[test]
    fn personalization_is_opt_in_and_refused_for_wim_masters() {
        let mut request: WindowsImagePreparationRequest = serde_json::from_value(
            serde_json::json!({"driver_root": "drivers", "image_path": "image.wim"}),
        )
        .unwrap();
        assert!(request.personalization.is_none());
        assert!(serde_json::to_value(&request)
            .unwrap()
            .get("personalization")
            .is_none());

        request.personalization = Some(WindowsPersonalizationPlan {
            computer_name: Some("pc-01".into()),
            ..Default::default()
        });
        let error = validate_request(&request).unwrap_err().to_string();
        assert!(
            error.contains("job-owned Windows volume"),
            "a WIM master must never be personalized: {error}"
        );
    }

    #[test]
    fn driver_store_requires_one_exact_staged_inf() {
        let image = tempfile::tempdir().unwrap();
        let store = image
            .path()
            .join("Windows/System32/DriverStore/FileRepository");
        let package = store.join("nic.inf_amd64_one");
        let other = store.join("nic.inf_amd64_two");
        fs::create_dir_all(&package).unwrap();
        fs::create_dir_all(&other).unwrap();
        let uploaded = image.path().join("nic.inf");
        fs::write(&uploaded, b"selected INF").unwrap();
        fs::write(other.join("nic.inf"), b"different INF").unwrap();
        assert!(StagedDriverStore::scan(image.path())
            .unwrap()
            .package_for(&uploaded, "nic")
            .is_err());

        fs::write(package.join("nic.inf"), b"selected INF").unwrap();
        let index = StagedDriverStore::scan(image.path()).unwrap();
        assert_eq!(index.package_for(&uploaded, "nic").unwrap(), package);

        fs::write(other.join("nic.inf"), b"selected INF").unwrap();
        let index = StagedDriverStore::scan(image.path()).unwrap();
        let error = index.package_for(&uploaded, "nic").unwrap_err();
        assert!(error.to_string().contains("uniquely identifiable"));
    }

    #[test]
    fn stages_driver_binary_without_overwriting_a_different_existing_driver() {
        let image = tempfile::tempdir().unwrap();
        let root = image.path();
        let package = root.join("Windows/System32/DriverStore/FileRepository/nic.inf_amd64_one");
        let drivers = root.join("Windows/System32/drivers");
        fs::create_dir_all(&package).unwrap();
        fs::create_dir_all(&drivers).unwrap();
        fs::write(package.join("nic.sys"), b"staged driver").unwrap();
        let installed = drivers.join("nic.sys");
        assert_eq!(
            staged_service_binary(root, &package, r"%13%\nic.sys").unwrap(),
            r"\SystemRoot\System32\DriverStore\FileRepository\nic.inf_amd64_one\nic.sys"
        );
        assert!(!installed.exists());
        assert_eq!(
            staged_service_binary(root, &package, r"%12%\nic.sys").unwrap(),
            r"\SystemRoot\System32\drivers\nic.sys"
        );
        assert_eq!(fs::read(&installed).unwrap(), b"staged driver");
        assert!(staged_service_binary(root, &package, r"%12%\nic.sys").is_ok());

        fs::write(&installed, b"existing driver").unwrap();
        assert!(staged_service_binary(root, &package, r"%12%\nic.sys").is_err());
        assert_eq!(fs::read(installed).unwrap(), b"existing driver");
        assert!(staged_service_binary(root, &package, r"%13%\..\nic.sys").is_err());
    }

    #[test]
    fn dirty_hive_refused_before_service_inspection_can_load_it() {
        let root = tempfile::tempdir().unwrap();
        let hive = root.path().join("SYSTEM");
        let mut bytes = vec![0; 0x200];
        bytes[..4].copy_from_slice(b"regf");
        bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        fs::write(&hive, bytes).unwrap();
        let armer = WindowsBootArmer::with_reg(root.path().join("must-not-execute"));
        let error = missing_service_profiles(MissingServiceProfileRequest {
            armer: &armer,
            hive: &hive,
            root: root.path(),
            drivers: &[root.path().to_path_buf()],
            recursive: true,
            selected: &[],
            architecture: "x64",
            boot_nic_groups: &[],
            allow_dirty_hive: false,
        })
        .unwrap_err();
        assert!(error.to_string().contains("hive is dirty"), "{error:#}");
        let error = missing_service_profiles(MissingServiceProfileRequest {
            armer: &armer,
            hive: &hive,
            root: root.path(),
            drivers: &[root.path().to_path_buf()],
            recursive: true,
            selected: &[],
            architecture: "x64",
            boot_nic_groups: &[],
            allow_dirty_hive: true,
        })
        .unwrap_err();
        assert!(!error.to_string().contains("hive is dirty"), "{error:#}");
    }

    #[test]
    fn selects_only_network_function_drivers_and_rejects_unresolved_services() {
        let root = tempfile::tempdir().unwrap();
        let inf = root.path().join("nic.inf");
        fs::write(&inf, "[Version]\nClass=Net\n[Install.NT.Services]\nAddService=Filter,0,FilterInstall\nAddService=NetKVM,2,NicInstall\n").unwrap();
        fs::write(root.path().join("storage.inf"), "[Version]\nClass=SCSIAdapter\n[Install.NT.Services]\nAddService=StorageDriver,2,Install\n").unwrap();
        assert_eq!(
            selected_driver_services(root.path(), true, "x64").unwrap(),
            vec!["NetKVM"]
        );
        fs::write(&inf, "[Version]\nClass=Net\n[Install.NT.Services]\nInclude=other.inf\nNeeds=Other.Services\n").unwrap();
        assert!(selected_driver_services(root.path(), true, "x64")
            .unwrap_err()
            .to_string()
            .contains("associated NIC service"));
    }

    #[test]
    fn adaptation_can_continue_without_a_matching_network_driver() {
        assert!(ensure_driver_selection(&[], true).is_ok());
        assert!(ensure_driver_selection(&[], false).is_err());
        assert!(ensure_driver_selection(&["e1d".into()], false).is_ok());
    }

    #[test]
    fn default_request_is_dry_run_and_index_one() {
        let request: WindowsImagePreparationRequest = serde_json::from_str(
            r#"{
                "image_path":"image.wim",
                "driver_root":"drivers"
            }"#,
        )
        .unwrap();

        assert_eq!(request.image_index, 1);
        assert!(request.recursive);
        assert!(!request.commit);
    }

    #[test]
    fn reporter_config_round_trips_without_a_client_identity() {
        let request: WindowsImagePreparationRequest = serde_json::from_value(serde_json::json!({
            "image_path":"C:/offline",
            "driver_root":"C:/drivers",
            "commit":true,
            "reporter":{"server_url":"https://manager.example","export_package":true,"image_revision":"rev-1"}
        })).unwrap();
        let encoded = serde_json::to_value(request).unwrap();
        assert_eq!(encoded["reporter"]["server_url"], "https://manager.example");
        assert_eq!(encoded["reporter"]["export_package"], true);
        assert_eq!(encoded["reporter"]["image_revision"], "rev-1");
        assert!(encoded["reporter"].get("client_id").is_none());
    }

    #[test]
    fn registry_service_values_use_current_control_set_and_expected_command_line() {
        assert_eq!(
            parse_select_value(
                "HKEY_LOCAL_MACHINE\\TEMP\\Select\n    Current    REG_DWORD    0x2\n",
                "Current",
            )
            .unwrap(),
            2
        );
        assert_eq!(
            parse_select_value("    Default REG_DWORD 0x3", "Default").unwrap(),
            3
        );
        assert!(parse_select_value("Current REG_SZ 2", "Current").is_err());
        assert_eq!(
            registry_add_args(
                "HKLM\\TEMP\\ControlSet002\\Services\\DisklessManagerReporter",
                "ImagePath",
                "REG_EXPAND_SZ",
                REPORTER_IMAGE_PATH
            ),
            [
                "add",
                "HKLM\\TEMP\\ControlSet002\\Services\\DisklessManagerReporter",
                "/v",
                "ImagePath",
                "/t",
                "REG_EXPAND_SZ",
                "/d",
                REPORTER_IMAGE_PATH,
                "/f"
            ]
            .map(str::to_string)
        );
    }

    #[test]
    fn finds_system_hive_case_insensitively() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("Windows").join("System32").join("config");
        fs::create_dir_all(&config).unwrap();
        let expected = config.join("system");
        fs::write(&expected, b"regf").unwrap();

        assert_eq!(find_system_hive(root.path()).unwrap(), expected);
    }

    #[test]
    fn detects_target_image_architecture_from_windows_kernel_pe_header() {
        let root = tempfile::tempdir().unwrap();
        let system32 = root.path().join("Windows/System32");
        fs::create_dir_all(&system32).unwrap();
        let mut kernel = vec![0; 0x80];
        kernel[..2].copy_from_slice(b"MZ");
        kernel[0x3c..0x40].copy_from_slice(&0x40_u32.to_le_bytes());
        kernel[0x40..0x44].copy_from_slice(b"PE\0\0");
        kernel[0x44..0x46].copy_from_slice(&0x8664_u16.to_le_bytes());
        fs::write(system32.join("ntoskrnl.exe"), kernel).unwrap();

        assert_eq!(windows_image_architecture(root.path()).unwrap(), "x64");
    }

    #[test]
    fn rejects_zero_image_index_before_servicing() {
        let request = WindowsImagePreparationRequest {
            updates: None,
            image_path: PathBuf::from("missing.wim"),
            driver_root: PathBuf::from("missing-drivers"),
            mount_root: None,
            image_index: 0,
            recursive: true,
            commit: false,
            boot_arm: WindowsBootArmConfig::default(),
            iscsi: None,
            reporter: None,
            driver_install_strategy: WindowsDriverInstallStrategy::OfflineDism,
            prefer_installed_boot_drivers: false,
            personalization: None,
        };

        assert!(validate_request(&request)
            .unwrap_err()
            .to_string()
            .contains("image index"));
    }

    #[test]
    fn rejects_nexboot_strategy_for_wim_preparation() {
        let root = tempfile::tempdir().unwrap();
        let image = root.path().join("image.wim");
        let drivers = root.path().join("drivers");
        fs::write(&image, b"synthetic WIM placeholder").unwrap();
        fs::create_dir(&drivers).unwrap();
        let request = WindowsImagePreparationRequest {
            updates: None,
            image_path: image,
            driver_root: drivers,
            mount_root: None,
            image_index: 1,
            recursive: true,
            commit: false,
            boot_arm: WindowsBootArmConfig::default(),
            iscsi: None,
            reporter: None,
            driver_install_strategy: WindowsDriverInstallStrategy::NexbootBootTime,
            prefer_installed_boot_drivers: false,
            personalization: None,
        };

        let error = validate_request(&request).unwrap_err();

        assert!(
            error.to_string().contains("offline Windows volume"),
            "{error:#}"
        );
    }

    #[test]
    fn validate_request_accepts_zip_driver_root() {
        let root = tempfile::tempdir().unwrap();
        let image = root.path().join("image.wim");
        fs::write(&image, b"synthetic WIM placeholder").unwrap();
        let zip_path = root.path().join("drivers.zip");
        let file = fs::File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file("driver.inf", zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut zip, b"[Version]\r\nClass=Net\r\n").unwrap();
        zip.finish().unwrap();

        let request = WindowsImagePreparationRequest {
            updates: None,
            image_path: image,
            driver_root: zip_path,
            mount_root: None,
            image_index: 1,
            recursive: true,
            commit: false,
            boot_arm: WindowsBootArmConfig::default(),
            iscsi: None,
            reporter: None,
            driver_install_strategy: WindowsDriverInstallStrategy::OfflineDism,
            prefer_installed_boot_drivers: false,
            personalization: None,
        };

        assert!(validate_request(&request).is_ok());
    }

    #[test]
    fn hibernated_client_volume_is_refused_before_servicing() {
        let root = tempfile::tempdir().unwrap();
        let request = WindowsImagePreparationRequest {
            updates: None,
            image_path: root.path().to_path_buf(),
            driver_root: root.path().join("drivers"),
            mount_root: None,
            image_index: 1,
            recursive: true,
            commit: false,
            boot_arm: WindowsBootArmConfig::default(),
            iscsi: None,
            reporter: None,
            driver_install_strategy: WindowsDriverInstallStrategy::OfflineDism,
            prefer_installed_boot_drivers: false,
            personalization: None,
        };
        assert!(validate_volume_request(&request).is_ok());

        fs::write(root.path().join("hiberfil.sys"), b"HIBR").unwrap();
        let error = validate_volume_request(&request).unwrap_err();
        assert!(error.to_string().contains("hibernated"), "{error:#}");
    }
}
