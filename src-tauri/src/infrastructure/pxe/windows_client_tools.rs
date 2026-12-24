//! Add the client tools to a job-owned, offline Windows volume from Linux.
//!
//! The tools are the UltraVNC files, the Windows servicer registered as the
//! boot reporter that starts them, and the boot-stage program that applies a
//! client's computer name and address before Windows reads them. Callers own
//! the volume: it must be an unassigned clone with no iSCSI session or mount.
//!
//! Files are written before the SYSTEM hive, which is replaced atomically, so
//! an interrupted run leaves unreferenced files and never a half-edited hive.

use super::windows_acl::protect;
use super::windows_boot_arming::{RegistryArmChange, RegistryArmValue};
use super::windows_image_preparation::{REPORTER_IMAGE_PATH, REPORTER_SERVICE};
use super::windows_linux_registry::{LinuxRegistryHive, RegistryHiveSnapshot};
use super::windows_super_candidate::{with_windows_volume, VolumeAccess};
use super::windows_volume_safety::{checked_system_hive, hive_dirty};
use crate::infrastructure::image::ImageBackend;
use anyhow::{ensure, Context, Result};
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

pub const SERVICER: &str = "diskless-windows-servicer.exe";
/// The desktop window for installed Windows; optional on the server.
pub const SERVICER_GUI: &str = "diskless-windows-servicer-gui.exe";
const EARLY_BOOT: &str = "diskless-early-boot";
const SESSION_MANAGER: &str = "Control\\Session Manager";
/// Windows' own entry, restored if the image has no `BootExecute` value.
const DEFAULT_BOOT_EXECUTE: &str = "autocheck autochk *";
/// Read by the boot-stage program; see `tools/windows-servicer/early-boot`.
const POLICY_KEY: &str = "Control\\Diskless Manager";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientToolsOptions {
    /// Give each client its own computer name at boot.
    pub set_computer_name: bool,
    /// Pin the address the client booted with, using this gateway.
    pub static_address_gateway: Option<Ipv4Addr>,
}

/// Published files the tools are copied from.
#[derive(Debug, Clone)]
pub struct ClientToolsSource {
    servicer: PathBuf,
    /// The desktop window, copied when this server publishes it.
    gui: Option<PathBuf>,
    early_boot: PathBuf,
    ultravnc: Vec<PathBuf>,
}

impl ClientToolsSource {
    /// Locate every file under the boot root, so a missing one is reported
    /// before any image is cloned.
    pub fn locate(root: &Path) -> Result<Self> {
        let published = |name: &str| -> Result<PathBuf> {
            let path = root.join("tools/windows-servicer").join(name);
            let present = fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file());
            ensure!(
                present,
                "{name} is not published on this server; copy it to {}",
                path.display()
            );
            Ok(path)
        };
        let manifest = super::ultravnc::installed(root)?
            .context("UltraVNC has not been downloaded to this server yet")?;
        Ok(Self {
            servicer: published(SERVICER)?,
            gui: published(SERVICER_GUI).ok(),
            early_boot: published(&format!("{EARLY_BOOT}.exe"))?,
            ultravnc: manifest
                .files
                .iter()
                .filter_map(|file| super::ultravnc::file_path(root, &file.name))
                .collect(),
        })
    }
}

/// Mount the clone's Windows volume, add the tools, and unmount it again.
pub fn install(
    backend: &dyn ImageBackend,
    clone: &str,
    source: &ClientToolsSource,
    server_url: &str,
    options: ClientToolsOptions,
) -> Result<()> {
    backend.settle_device_changes()?;
    let found = with_windows_volume(backend, clone, VolumeAccess::ReadWrite, |root| {
        install_into(root, source, server_url, options)?;
        Ok(true)
    })?;
    ensure!(found, "no Windows installation was found in the image");
    backend.settle_device_changes()?;
    backend.validate_unmounted(clone)
}

fn install_into(
    root: &Path,
    source: &ClientToolsSource,
    server_url: &str,
    options: ClientToolsOptions,
) -> Result<()> {
    let root = root.canonicalize()?;
    let hive = checked_system_hive(&root)?;
    // ntfs-3g mounts an unclean volume read-only instead of failing.
    ensure!(
        !hive_dirty(&hive)? && tempfile::tempfile_in(&root).is_ok(),
        "Windows was not shut down cleanly in this snapshot; boot it once, shut it down fully, and take a new snapshot"
    );
    // Plan first: an unsupported hive is refused before any file is written.
    let registry = LinuxRegistryHive::new()?;
    let changes = registry_changes(&registry.read(&hive)?, options)?;

    let tools = directory(&root, "Program Files/Diskless Manager")?;
    let console = directory(&root, "Program Files/Diskless Manager/UltraVNC")?;
    let data = directory(&root, "ProgramData/Diskless Manager")?;
    // The reporter runs as SYSTEM from these directories.
    for path in [&tools, &console, &data] {
        protect(path)?;
    }
    copy(&source.servicer, &tools)?;
    if let Some(gui) = &source.gui {
        copy(gui, &tools)?;
    }
    for file in &source.ultravnc {
        copy(file, &console)?;
    }
    copy(&source.early_boot, &directory(&root, "Windows/System32")?)?;
    let config = data.join("client-report.json");
    write_reporter_config(&config, server_url)?;
    protect(&config)?;
    registry.apply(&hive, &changes)
}

/// Point the reporter at this server. Other settings of an image prepared by
/// the servicer are kept, such as the driver revision it is testing. The
/// installation check is not: it belongs to the finished installation session
/// and would delay the console on every boot.
fn write_reporter_config(path: &Path, server_url: &str) -> Result<()> {
    // Writing through a link could leave the volume.
    ensure!(
        !fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.is_file()),
        "the image's reporter configuration is not a regular file"
    );
    let mut config = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes)
            .context("the image's reporter configuration is invalid")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(error) => return Err(error).context("failed to read the reporter configuration"),
    };
    config.insert("server_url".into(), server_url.into());
    config.remove("installation_verification");
    config.entry("export_package").or_insert(false.into());
    fs::write(path, serde_json::to_vec(&config)?)
        .context("failed to write the reporter configuration")
}

/// Create a directory and refuse one that leaves the volume through a link.
pub(super) fn directory(root: &Path, relative: &str) -> Result<PathBuf> {
    let path = root.join(relative);
    fs::create_dir_all(&path)
        .with_context(|| format!("failed to create '{relative}' in the image"))?;
    let path = path.canonicalize()?;
    ensure!(
        path.starts_with(root),
        "'{relative}' points outside the volume"
    );
    Ok(path)
}

/// Copy a tool file that ordinary Windows users must not be able to replace.
fn copy(source: &Path, directory: &Path) -> Result<()> {
    protect(&replace(source, directory)?)
}

pub(super) fn replace(source: &Path, directory: &Path) -> Result<PathBuf> {
    let name = source.file_name().context("tool file has no name")?;
    let target = directory.join(name);
    // Replace the entry itself: writing through a link could leave the volume.
    match fs::remove_file(&target) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).context(format!("failed to replace {}", name.to_string_lossy()))
        }
        _ => {}
    }
    fs::copy(source, &target)
        .with_context(|| format!("failed to copy {} into the image", name.to_string_lossy()))?;
    Ok(target)
}

/// Registry edits for every control set Windows may boot.
fn registry_changes(
    hive: &RegistryHiveSnapshot,
    options: ClientToolsOptions,
) -> Result<Vec<RegistryArmChange>> {
    let mut control_sets = Vec::new();
    for name in ["Current", "Default"] {
        let number = hive
            .dword("select", name)
            .filter(|number| (1..=999).contains(number))
            .with_context(|| format!("the SYSTEM hive has no valid Select\\{name}"))?;
        if !control_sets.contains(&number) {
            control_sets.push(number);
        }
    }
    let early_boot = options.set_computer_name || options.static_address_gateway.is_some();
    let mut changes = Vec::new();
    for number in control_sets {
        let set = format!("ControlSet{number:03}");
        let mut change = |key: String, name: &str, value: RegistryArmValue| {
            changes.push(RegistryArmChange {
                key: format!("{set}\\{key}"),
                name: name.into(),
                value,
                reason: "client tools".into(),
            });
        };
        let service = format!("Services\\{REPORTER_SERVICE}");
        for (name, value) in [
            (
                "ImagePath",
                RegistryArmValue::ExpandString(REPORTER_IMAGE_PATH.into()),
            ),
            ("ObjectName", RegistryArmValue::String("LocalSystem".into())),
            ("Start", RegistryArmValue::Dword(2)),
            ("Type", RegistryArmValue::Dword(16)),
            ("ErrorControl", RegistryArmValue::Dword(1)),
            (
                "DisplayName",
                RegistryArmValue::String("Diskless Manager Reporter".into()),
            ),
        ] {
            change(service.clone(), name, value);
        }
        let gateway = options.static_address_gateway;
        for (name, value) in [
            ("SetComputerName", u32::from(options.set_computer_name)),
            ("PinStaticAddress", u32::from(gateway.is_some())),
            ("Gateway", gateway.map_or(0, u32::from)),
        ] {
            change(POLICY_KEY.into(), name, RegistryArmValue::Dword(value));
        }
        let existing = hive
            .values
            .get(&format!("{set}\\{SESSION_MANAGER}").to_lowercase())
            .and_then(|values| values.get("bootexecute"));
        change(
            SESSION_MANAGER.into(),
            "BootExecute",
            RegistryArmValue::MultiString(boot_execute(existing, early_boot)?),
        );
    }
    Ok(changes)
}

/// `BootExecute` with the boot-stage program present exactly when wanted.
/// Other programs keep their order and run first.
fn boot_execute(existing: Option<&RegistryArmValue>, wanted: bool) -> Result<Vec<String>> {
    let mut entries = match existing {
        Some(RegistryArmValue::MultiString(entries)) => entries.clone(),
        None => vec![DEFAULT_BOOT_EXECUTE.to_owned()],
        Some(_) => anyhow::bail!("BootExecute has an unexpected registry type"),
    };
    entries.retain(|entry| !entry.is_empty() && !entry.eq_ignore_ascii_case(EARLY_BOOT));
    if wanted {
        entries.push(EARLY_BOOT.to_owned());
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const ALL: ClientToolsOptions = ClientToolsOptions {
        set_computer_name: true,
        static_address_gateway: Some(Ipv4Addr::new(192, 0, 2, 1)),
    };

    fn hive(boot_execute: RegistryArmValue) -> RegistryHiveSnapshot {
        let mut values = BTreeMap::new();
        values.insert(
            "select".to_owned(),
            BTreeMap::from([
                ("current".to_owned(), RegistryArmValue::Dword(1)),
                ("default".to_owned(), RegistryArmValue::Dword(1)),
            ]),
        );
        values.insert(
            "controlset001\\control\\session manager".to_owned(),
            BTreeMap::from([("bootexecute".to_owned(), boot_execute)]),
        );
        RegistryHiveSnapshot { values }
    }

    fn value<'a>(changes: &'a [RegistryArmChange], key: &str, name: &str) -> &'a RegistryArmValue {
        let matching = changes
            .iter()
            .filter(|change| change.key == key && change.name == name)
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 1, "{key}\\{name}");
        &matching[0].value
    }

    #[test]
    fn the_reporter_and_boot_program_are_registered_once() {
        let existing = RegistryArmValue::MultiString(vec!["autocheck autochk *".into()]);
        let changes = registry_changes(&hive(existing), ALL).unwrap();
        let service = "ControlSet001\\Services\\DisklessManagerReporter";
        assert!(matches!(
            value(&changes, service, "Start"),
            RegistryArmValue::Dword(2)
        ));
        let policy = "ControlSet001\\Control\\Diskless Manager";
        assert!(matches!(
            value(&changes, policy, "Gateway"),
            RegistryArmValue::Dword(0xc000_0201)
        ));
        let RegistryArmValue::MultiString(entries) = value(
            &changes,
            "ControlSet001\\Control\\Session Manager",
            "BootExecute",
        ) else {
            panic!("BootExecute must stay a multi-string");
        };
        assert_eq!(entries, &["autocheck autochk *", "diskless-early-boot"]);
    }

    #[test]
    fn repeated_runs_keep_other_boot_programs_and_can_opt_out() {
        let existing = RegistryArmValue::MultiString(vec![
            "autocheck autochk *".into(),
            "Diskless-Early-Boot".into(),
            "vendor-tool".into(),
        ]);
        assert_eq!(
            boot_execute(Some(&existing), true).unwrap(),
            ["autocheck autochk *", "vendor-tool", "diskless-early-boot"]
        );
        assert_eq!(
            boot_execute(Some(&existing), false).unwrap(),
            ["autocheck autochk *", "vendor-tool"]
        );
        assert_eq!(boot_execute(None, false).unwrap(), ["autocheck autochk *"]);
        assert!(boot_execute(Some(&RegistryArmValue::Dword(1)), true).is_err());
    }

    #[test]
    fn a_hive_without_a_boot_control_set_is_refused() {
        let empty = RegistryHiveSnapshot::default();
        assert!(registry_changes(&empty, ALL).is_err());
    }

    #[test]
    fn missing_published_files_are_reported_before_servicing() {
        let root = tempfile::tempdir().unwrap();
        let error = ClientToolsSource::locate(root.path()).unwrap_err();
        assert!(error.to_string().contains("UltraVNC"), "{error:#}");
    }

    #[test]
    fn an_existing_reporter_keeps_its_revision_but_not_the_installation_check() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("client-report.json");
        let read =
            || -> serde_json::Value { serde_json::from_slice(&fs::read(&path).unwrap()).unwrap() };
        write_reporter_config(&path, "http://192.0.2.1:4237").unwrap();
        let fresh =
            serde_json::json!({"server_url": "http://192.0.2.1:4237", "export_package": false});
        assert_eq!(read(), fresh);

        fs::write(&path, r#"{"server_url":"http://old","export_package":true,"image_revision":"rev-1","installation_verification":true}"#).unwrap();
        write_reporter_config(&path, "http://192.0.2.1:4237").unwrap();
        assert_eq!(
            read(),
            serde_json::json!({"server_url": "http://192.0.2.1:4237", "export_package": true, "image_revision": "rev-1"})
        );
    }

    #[test]
    fn links_out_of_the_volume_are_never_followed() {
        let outside = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("Program Files")).unwrap();
        assert!(directory(&root, "Program Files/Diskless Manager").is_err());

        let victim = outside.path().join("victim");
        fs::write(&victim, "keep").unwrap();
        let source = root.join("tool.exe");
        fs::write(&source, "new").unwrap();
        let target = directory(&root, "target").unwrap();
        std::os::unix::fs::symlink(&victim, target.join("tool.exe")).unwrap();
        replace(&source, &target).unwrap();
        std::os::unix::fs::symlink(&victim, target.join("client-report.json")).unwrap();
        let config = target.join("client-report.json");
        assert!(write_reporter_config(&config, "http://192.0.2.1:4237").is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(fs::read_to_string(target.join("tool.exe")).unwrap(), "new");
    }

    /// Opt-in: service an already mounted, disposable Windows volume with the
    /// real files, for a boot test on a virtual machine.
    #[test]
    #[ignore = "needs a mounted disposable Windows volume in DM_CLIENT_TOOLS_VOLUME"]
    fn services_a_real_volume() {
        let variable = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
        let source =
            ClientToolsSource::locate(Path::new(&variable("DM_CLIENT_TOOLS_BOOT_ROOT"))).unwrap();
        let options = ClientToolsOptions {
            set_computer_name: true,
            static_address_gateway: Some(variable("DM_CLIENT_TOOLS_GATEWAY").parse().unwrap()),
        };
        install_into(
            Path::new(&variable("DM_CLIENT_TOOLS_VOLUME")),
            &source,
            &variable("DM_CLIENT_TOOLS_SERVER"),
            options,
        )
        .unwrap();
    }
}
