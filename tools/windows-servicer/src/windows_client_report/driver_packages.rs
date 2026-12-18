//! Local driver package inventory, capture and installation for the reporting CLI and GUI.

use super::{run_bounded, run_with_timeout_accepting, ClientLog, COMMAND_TIMEOUT};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};

fn is_exportable_published_inf(inf_name: &str) -> bool {
    let inf_name = inf_name.to_ascii_lowercase();
    let Some(number) = inf_name
        .strip_prefix("oem")
        .and_then(|name| name.strip_suffix(".inf"))
    else {
        return false;
    };
    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
}

pub(super) fn collect_published_nic_infs() -> Result<Vec<String>> {
    let json = run_bounded(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ids = @(Get-NetAdapter -Physical | ForEach-Object { $d = Get-PnpDevice -InstanceId $_.PnPDeviceID -ErrorAction SilentlyContinue; if ($d) { @(Get-CimInstance Win32_PnPSignedDriver | Where-Object { $_.DeviceID -eq $d.InstanceId } | Select-Object -ExpandProperty InfName) } } | Where-Object { $_ -match '^oem\\d+\\.inf$' } | Sort-Object -Unique); $ids | ConvertTo-Json -Compress",
        ],
    )?;
    parse_published_nic_infs(&json)
}

fn parse_published_nic_infs(json: &str) -> Result<Vec<String>> {
    let json = json.trim();
    let mut infs: Vec<String> = if json.starts_with('[') {
        serde_json::from_str(json).context("invalid NIC INF inventory JSON")?
    } else if json.is_empty() || json == "null" {
        Vec::new()
    } else {
        vec![serde_json::from_str(json).context("invalid NIC INF inventory JSON")?]
    };
    infs.retain(|inf| is_exportable_published_inf(inf));
    anyhow::ensure!(
        !infs.is_empty(),
        "no exportable third-party NIC driver packages were found"
    );
    Ok(infs)
}

/// Outcome of one `pnputil /add-driver <inf> /install` attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NicDriverInstallOutcome {
    /// The package installed for a present device.
    Installed,
    /// The package installed; the device uses it after the next reboot.
    InstalledRebootRequired,
    /// pnputil exit 259: the package joined the driver store but no present
    /// device matched it (or a better driver is already bound). Benign; the
    /// package still serves future devices. Matches `assets/auto-adapt.ps1`.
    NoMatchingDevice,
}

impl std::fmt::Display for NicDriverInstallOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Installed => "installed",
            Self::InstalledRebootRequired => "installed; reboot required",
            Self::NoMatchingDevice => "no matching device",
        })
    }
}

/// One installed INF package and what happened to it.
#[derive(Debug, Clone, Serialize)]
pub struct NicDriverPackageResult {
    pub inf: String,
    pub outcome: NicDriverInstallOutcome,
}

#[derive(Debug, Clone, Serialize)]
pub struct NicDriverInstallResult {
    pub inf_count: usize,
    pub packages: Vec<NicDriverPackageResult>,
}

impl NicDriverInstallResult {
    /// Packages that installed for a present device (exit 0 or 3010).
    pub fn installed_count(&self) -> usize {
        self.packages
            .iter()
            .filter(|package| package.outcome != NicDriverInstallOutcome::NoMatchingDevice)
            .count()
    }

    pub fn no_matching_device_count(&self) -> usize {
        self.packages
            .iter()
            .filter(|package| package.outcome == NicDriverInstallOutcome::NoMatchingDevice)
            .count()
    }

    pub fn reboot_required(&self) -> bool {
        self.packages
            .iter()
            .any(|package| package.outcome == NicDriverInstallOutcome::InstalledRebootRequired)
    }
}

fn pnputil_install_outcome(exit_code: i32) -> Result<NicDriverInstallOutcome> {
    match exit_code {
        0 => Ok(NicDriverInstallOutcome::Installed),
        3010 => Ok(NicDriverInstallOutcome::InstalledRebootRequired),
        259 => Ok(NicDriverInstallOutcome::NoMatchingDevice),
        _ => bail!("pnputil failed with exit code {exit_code}"),
    }
}

/// Install collected or administrator-approved NIC packages into the local OS.
/// Exit 0 installs for a present device, 3010 installs with a reboot pending,
/// and 259 records a package that matched no present device (benign).
pub fn install_nic_drivers(root: &Path) -> Result<NicDriverInstallResult> {
    let log = ClientLog::for_directory(root.parent().unwrap_or(root));
    log.write(&format!(
        "NIC driver installation started from {}",
        root.display()
    ));
    let result = install_nic_drivers_with_log(root, &log);
    match &result {
        Ok(summary) => log.write(&format!(
            "NIC driver installation finished: {} package(s), {} installed, {} without a matching device, reboot required: {}",
            summary.inf_count,
            summary.installed_count(),
            summary.no_matching_device_count(),
            summary.reboot_required()
        )),
        Err(error) => log.write(&format!("NIC driver installation failed: {error:#}")),
    }
    result
}

fn install_nic_drivers_with_log(root: &Path, log: &ClientLog) -> Result<NicDriverInstallResult> {
    anyhow::ensure!(cfg!(windows), "NIC driver installation runs on Windows");
    anyhow::ensure!(
        crate::is_elevated(),
        "Run as administrator to install NIC drivers"
    );
    let infs = network_driver_infs(root)?;
    let mut packages = Vec::new();
    for inf in &infs {
        let (_, exit_code) = run_with_timeout_accepting(
            "pnputil",
            &[
                "/add-driver",
                inf.to_str()
                    .context("NIC driver path is not valid Unicode")?,
                "/install",
            ],
            COMMAND_TIMEOUT,
            &[0, 3010, 259],
        )
        .with_context(|| {
            format!(
                "failed to install NIC driver {}; earlier packages may already be installed",
                inf.display()
            )
        })?;
        let outcome = pnputil_install_outcome(exit_code)?;
        log.write(&format!("{}: {outcome}", inf.display()));
        packages.push(NicDriverPackageResult {
            inf: inf.display().to_string(),
            outcome,
        });
    }
    Ok(NicDriverInstallResult {
        inf_count: infs.len(),
        packages,
    })
}

fn network_driver_infs(root: &Path) -> Result<Vec<PathBuf>> {
    anyhow::ensure!(
        root.is_dir(),
        "NIC driver directory does not exist: {}",
        root.display()
    );
    let mut infs = Vec::new();
    collect_inf_files(root, &mut infs)?;
    infs.sort();
    infs.dedup();
    // An empty staging directory is a valid no-op: there is nothing to install.
    // A directory holding only non-network INFs is still an error below.
    if infs.is_empty() {
        return Ok(Vec::new());
    }
    let mut network_infs = Vec::new();
    for inf in infs {
        if crate::windows_inf::inspect_inf_file(&inf)?.is_network_class {
            network_infs.push(inf);
        }
    }
    anyhow::ensure!(
        !network_infs.is_empty(),
        "no network-class INF packages found under {}",
        root.display()
    );
    Ok(network_infs)
}

fn collect_inf_files(root: &Path, output: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        anyhow::ensure!(
            !entry.file_type()?.is_symlink(),
            "driver directory must not contain symbolic links"
        );
        let path = entry.path();
        if path.is_dir() {
            collect_inf_files(&path, output)?;
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("inf"))
        {
            output.push(path);
        }
    }
    Ok(())
}

/// Export every third-party driver package in this OS's driver store into
/// `dest` with `pnputil /export-driver *`. This is the local "capture all
/// drivers" operation: the server's NIC catalog only accepts NIC packages,
/// so a full capture stays on disk for an administrator to stage or archive.
/// Returns the number of INF packages written under `dest`.
pub fn collect_all_drivers(dest: &Path) -> Result<usize> {
    anyhow::ensure!(cfg!(windows), "driver capture runs on Windows");
    anyhow::ensure!(
        !dest.as_os_str().is_empty(),
        "a destination directory is required"
    );
    std::fs::create_dir_all(dest).with_context(|| {
        format!(
            "failed to create the driver capture directory {}",
            dest.display()
        )
    })?;
    // Log beside the capture directory so the export stays clean.
    let log = ClientLog::for_directory(dest.parent().unwrap_or(dest));
    log.write(&format!("driver capture started into {}", dest.display()));
    let result = collect_all_drivers_with_log(dest, &log);
    match &result {
        Ok(count) => log.write(&format!("driver capture finished: {count} package(s)")),
        Err(error) => log.write(&format!("driver capture failed: {error:#}")),
    }
    result
}

fn collect_all_drivers_with_log(dest: &Path, log: &ClientLog) -> Result<usize> {
    run_bounded(
        "pnputil",
        &[
            "/export-driver",
            "*",
            dest.to_str()
                .context("driver capture path is not valid Unicode")?,
        ],
    )
    .context("pnputil could not export the driver store")?;
    let mut infs = Vec::new();
    collect_inf_files(dest, &mut infs)?;
    anyhow::ensure!(
        !infs.is_empty(),
        "pnputil exported no third-party driver packages to {}",
        dest.display()
    );
    log.write(&format!("exported {} driver package(s)", infs.len()));
    Ok(infs.len())
}

/// Export the same driver bundle used by the managed-client upload.
pub fn export_nic_bundle(destination: &Path) -> Result<()> {
    anyhow::ensure!(cfg!(windows), "NIC collection runs on Windows");
    let (_staging, archive) = export_driver_packages(&collect_published_nic_infs()?)?;
    let directory = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut output = tempfile::NamedTempFile::new_in(directory)?;
    std::io::copy(&mut std::fs::File::open(archive)?, &mut output)?;
    output.as_file().sync_all()?;
    output.persist_noclobber(destination)?;
    Ok(())
}

fn write_nic_registry_manifest(
    root: &Path,
    adapters: &[crate::windows_local_boot::BootAdapter],
    flags: &std::collections::BTreeMap<String, u32>,
) -> Result<()> {
    let bindings: Vec<_> = adapters
        .iter()
        .map(|adapter| {
            serde_json::json!({
                "instance_id": adapter.id,
                "hardware_ids": adapter.hardware_ids,
                "service": adapter.service,
                "boot_flags": flags.get(&adapter.service.to_ascii_lowercase()),
            })
        })
        .collect();
    let mut manifest = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(root.join("diskless-nic-registry.json"))?;
    serde_json::to_writer_pretty(
        &mut manifest,
        &serde_json::json!({
            "schema_version": 1,
            "bindings": bindings,
        }),
    )?;
    Ok(())
}

/// Export published third-party NIC packages with pnputil. Export failure is
/// fatal: the caller must not report a successful collection with partial data.
pub(super) fn export_driver_packages(inf_names: &[String]) -> Result<(tempfile::TempDir, PathBuf)> {
    anyhow::ensure!(
        !inf_names.is_empty(),
        "no NIC driver packages were selected for export"
    );
    for inf_name in inf_names {
        anyhow::ensure!(
            is_exportable_published_inf(inf_name),
            "NIC INF is not an exportable third-party package: {inf_name}"
        );
    }
    let staging = tempfile::tempdir().context("failed to create driver export directory")?;
    let target = staging.path().join("export");
    std::fs::create_dir_all(&target)?;
    for inf_name in inf_names {
        run_bounded(
            "pnputil",
            &[
                "/export-driver",
                inf_name,
                target
                    .to_str()
                    .context("driver export path is not valid Unicode")?,
            ],
        )
        .with_context(|| format!("failed to export driver package {inf_name}"))?;
    }
    // Best-effort: include NIC binding/boot registry metadata in the bundle.
    if let Ok(adapters) = crate::windows_local_boot::list_adapters() {
        let services: Vec<_> = adapters
            .iter()
            .map(|adapter| adapter.service.clone())
            .collect();
        if let Ok(armer) = crate::WindowsBootArmer::new() {
            if let Ok(inventory) = armer.inspect_running(&services) {
                let _ =
                    write_nic_registry_manifest(&target, &adapters, &inventory.driver_boot_flags);
            }
        }
    }
    let archive = staging.path().join("driver.zip");
    crate::windows_nexboot_adaptation::write_driver_bundle(&archive, &target, true)
        .context("failed to archive the exported driver package")?;
    Ok((staging, archive))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_published_oem_inf_names_are_exportable() {
        assert!(is_exportable_published_inf("oem10.inf"));
        assert!(is_exportable_published_inf("OEM10.INF"));
        assert!(!is_exportable_published_inf("nete1.inf"));
        assert!(!is_exportable_published_inf(""));
        assert!(!is_exportable_published_inf("oem.inf"));
    }

    #[test]
    fn pnputil_install_exit_codes_map_to_outcomes() {
        assert_eq!(
            pnputil_install_outcome(0).unwrap(),
            NicDriverInstallOutcome::Installed
        );
        assert_eq!(
            pnputil_install_outcome(3010).unwrap(),
            NicDriverInstallOutcome::InstalledRebootRequired
        );
        assert_eq!(
            pnputil_install_outcome(259).unwrap(),
            NicDriverInstallOutcome::NoMatchingDevice
        );
        assert!(pnputil_install_outcome(1).is_err());
    }

    #[test]
    fn install_result_counts_and_reboot_flag_aggregate_the_packages() {
        let summary = NicDriverInstallResult {
            inf_count: 3,
            packages: vec![
                NicDriverPackageResult {
                    inf: "a.inf".to_string(),
                    outcome: NicDriverInstallOutcome::Installed,
                },
                NicDriverPackageResult {
                    inf: "b.inf".to_string(),
                    outcome: NicDriverInstallOutcome::InstalledRebootRequired,
                },
                NicDriverPackageResult {
                    inf: "c.inf".to_string(),
                    outcome: NicDriverInstallOutcome::NoMatchingDevice,
                },
            ],
        };
        assert_eq!(summary.installed_count(), 2);
        assert_eq!(summary.no_matching_device_count(), 1);
        assert!(summary.reboot_required());
        assert_eq!(
            summary.packages[1].outcome.to_string(),
            "installed; reboot required"
        );
    }

    #[test]
    fn collected_driver_directory_is_scanned_recursively() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("one.inf"), b"[Version]").unwrap();
        std::fs::write(dir.path().join("nested/two.INF"), b"[Version]").unwrap();
        std::fs::write(dir.path().join("nested/ignored.txt"), b"not a driver").unwrap();
        let mut files = Vec::new();
        collect_inf_files(dir.path(), &mut files).unwrap();
        files.sort();
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|path| path
            .extension()
            .unwrap()
            .to_string_lossy()
            .eq_ignore_ascii_case("inf")));
    }

    #[test]
    fn nic_install_preflight_excludes_other_device_classes() {
        let root = tempfile::tempdir().unwrap();
        let nic = root.path().join("nic.inf");
        std::fs::write(&nic, "[Version]\nSignature=\"$Windows NT$\"\nClass=Net\nClassGuid={4d36e972-e325-11ce-bfc1-08002be10318}\n").unwrap();
        std::fs::write(
            root.path().join("gpu.inf"),
            "[Version]\nSignature=\"$Windows NT$\"\nClass=Display\n",
        )
        .unwrap();
        assert_eq!(network_driver_infs(root.path()).unwrap(), vec![nic.clone()]);
        std::fs::remove_file(nic).unwrap();
        assert!(network_driver_infs(root.path()).is_err());
    }

    #[test]
    fn nic_install_preflight_accepts_an_empty_driver_root() {
        let root = tempfile::tempdir().unwrap();
        assert!(network_driver_infs(root.path()).unwrap().is_empty());
    }

    #[test]
    fn nic_registry_manifest_records_adapter_bindings_and_boot_flags() {
        let dir = tempfile::tempdir().unwrap();
        let adapters = vec![crate::windows_local_boot::BootAdapter {
            id: r"PCI\VEN_8086&DEV_15F3\0".to_string(),
            name: "Ethernet".to_string(),
            description: "Intel".to_string(),
            mac: "AA-BB-CC-DD-EE-FF".to_string(),
            status: "Up".to_string(),
            service: "e1dexpress".to_string(),
            hardware_ids: vec!["PCI\\VEN_8086&DEV_15F3".to_string()],
        }];
        let mut flags = std::collections::BTreeMap::new();
        flags.insert("e1dexpress".to_string(), 0u32);

        write_nic_registry_manifest(dir.path(), &adapters, &flags).unwrap();

        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("diskless-nic-registry.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["schema_version"], 1);
        assert_eq!(manifest["bindings"][0]["service"], "e1dexpress");
        assert_eq!(manifest["bindings"][0]["boot_flags"], 0);
        assert_eq!(
            manifest["bindings"][0]["hardware_ids"][0],
            "PCI\\VEN_8086&DEV_15F3"
        );
    }

    #[test]
    fn published_nic_inventory_accepts_powershell_scalar_and_array_output() {
        assert_eq!(
            parse_published_nic_infs(r#" "OEM10.INF" "#).unwrap(),
            ["OEM10.INF"]
        );
        assert_eq!(
            parse_published_nic_infs(r#"["nete1.inf","oem11.inf"]"#).unwrap(),
            ["oem11.inf"]
        );
        for invalid in ["", "null", "[]", r#"["nete1.inf"]"#, "not json"] {
            assert!(parse_published_nic_infs(invalid).is_err(), "{invalid}");
        }
    }
}
