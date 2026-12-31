//! The network cards a Windows image can already boot from, read from its
//! offline SYSTEM hive.
//!
//! Windows only starts a boot network card early enough when the image holds
//! the card's device entry and its network class entry; naming the model in
//! the CriticalDeviceDatabase is not enough. Both entries are kept as `.reg`
//! text below [`REGISTRY_ROOT`], where the WinPE installer imports them to copy
//! the card into another image. The network interface is not part of a card:
//! each image has its own, and the card takes it over.

use super::{
    driver_selection::normalize_hardware_ids,
    windows_boot_arming::RegistryArmValue,
    windows_linux_registry::{LinuxRegistryHive, RegistryHiveSnapshot},
    windows_volume_safety::{checked_system_hive, hive_dirty},
};
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Scratch key the WinPE installer imports a card to.
const REGISTRY_ROOT: &str = r"HKEY_LOCAL_MACHINE\SOFTWARE\DisklessSavedNic";
const NET_CLASS: &str = "{4d36e972-e325-11ce-bfc1-08002be10318}";
const ETHERNET: u32 = 6;
const MAX_REGISTRY_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsNic {
    /// PnP device instance path. It includes the slot or serial number, so a
    /// saved card fits PCs where Windows gives the card the same path.
    pub instance_id: String,
    pub name: String,
    pub hardware_ids: Vec<String>,
    /// Checksum of the driver INF the class entry was installed from.
    pub inf_sha256: String,
    pub registry: String,
}

/// Every wired PCI card the Windows volume at `root` starts at boot.
pub(crate) fn read_boot_nics(root: &Path) -> Result<Vec<WindowsNic>> {
    let root = root.canonicalize()?;
    let hive = checked_system_hive(&root)?;
    ensure!(
        !hive_dirty(&hive)?,
        "Windows SYSTEM hive is dirty; shut down Windows fully first"
    );
    let (export, hive) = LinuxRegistryHive::new()?.read_with_export(&hive)?;
    nics_in(&export, &hive, |inf| inf_checksum(&root, inf))
}

fn nics_in(
    export: &str,
    hive: &RegistryHiveSnapshot,
    inf_checksum: impl Fn(&str) -> Result<Option<String>>,
) -> Result<Vec<WindowsNic>> {
    let current = hive
        .dword("Select", "Current")
        .filter(|current| (1..=999).contains(current))
        .context("the SYSTEM hive has no current control set")?;
    let control_set = format!("ControlSet{current:03}");
    let devices = format!(r"\{control_set}\Enum\");
    let mut nics = Vec::new();
    // The snapshot folds case, so instance paths come from the export itself.
    for instance_id in export
        .lines()
        .filter_map(|line| line.strip_prefix('[')?.strip_suffix(']'))
        .filter_map(|key| strip_prefix_ignore_case(key, &devices))
        .filter(|path| valid_pci_instance(path))
    {
        let device = format!(r"{control_set}\Enum\{instance_id}");
        let text = |key: &str, name: &str| hive.string(key, name);
        let Some(driver) = text(&device, "Driver") else {
            continue;
        };
        let class = format!(r"{control_set}\Control\Class\{driver}");
        let (Some(service), Some(inf)) = (text(&device, "Service"), text(&class, "InfPath")) else {
            continue;
        };
        let service = format!(r"{control_set}\Services\{service}");
        let is_wired_nic = driver
            .to_ascii_lowercase()
            .strip_prefix(NET_CLASS)
            .and_then(|slot| slot.strip_prefix('\\'))
            .is_some_and(|slot| slot.len() == 4 && slot.bytes().all(|b| b.is_ascii_digit()))
            && hive.dword(&class, "*IfType") == Some(ETHERNET);
        let starts_at_boot =
            hive.dword(&service, "Type") == Some(1) && hive.dword(&service, "Start") == Some(0);
        if !is_wired_nic || !starts_at_boot {
            continue;
        }
        let hardware_ids = ["HardwareID", "CompatibleIDs"]
            .iter()
            .flat_map(|name| strings(hive, &device, name))
            .collect::<Vec<_>>();
        let hardware_ids = normalize_hardware_ids(&hardware_ids).map_err(anyhow::Error::msg)?;
        let Some(inf_sha256) = inf_checksum(&inf)? else {
            continue;
        };
        // Bindings name the interface of this image.
        let mut registry = subtree(export, &control_set, &device, None);
        registry.push_str(&subtree(export, &control_set, &class, Some("Linkage")));
        if hardware_ids.is_empty() || registry.len() > MAX_REGISTRY_BYTES {
            continue;
        }
        nics.push(WindowsNic {
            instance_id: instance_id.to_owned(),
            name: text(&class, "DriverDesc").unwrap_or_else(|| hardware_ids[0].clone()),
            hardware_ids,
            inf_sha256,
            registry: format!("Windows Registry Editor Version 5.00\n\n{registry}"),
        });
    }
    Ok(nics)
}

fn strings(hive: &RegistryHiveSnapshot, key: &str, name: &str) -> Vec<String> {
    match hive
        .values
        .get(&key.to_lowercase())
        .and_then(|values| values.get(&name.to_lowercase()))
    {
        Some(RegistryArmValue::MultiString(values)) => values.clone(),
        Some(RegistryArmValue::String(value)) => vec![value.clone()],
        _ => Vec::new(),
    }
}

/// `PCI\<device>\<instance>`, in the characters the installer accepts.
fn valid_pci_instance(path: &str) -> bool {
    let mut parts = path.split('\\');
    parts
        .next()
        .is_some_and(|bus| bus.eq_ignore_ascii_case("PCI"))
        && path.len() <= 200
        && parts.clone().count() == 2
        && parts.all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_&.-".contains(&b))
        })
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|start| start.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}

/// The export of `key` and everything below it except the child `without`,
/// moved from the control set to [`REGISTRY_ROOT`].
fn subtree(export: &str, control_set: &str, key: &str, without: Option<&str>) -> String {
    let key = format!(r"\{key}");
    let below = format!(r"{key}\");
    let skipped = without.map(|child| format!("{below}{child}"));
    let mut text = String::new();
    let mut copying = false;
    for line in export.lines() {
        if let Some(section) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            copying = (section.eq_ignore_ascii_case(&key)
                || strip_prefix_ignore_case(section, &below).is_some())
                && !skipped.as_deref().is_some_and(|skipped| {
                    strip_prefix_ignore_case(section, skipped)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
                });
            if copying {
                // `\ControlSet001` is the first part of every copied section.
                text.push_str(&format!(
                    "[{REGISTRY_ROOT}{}]\n",
                    &section[control_set.len() + 1..]
                ));
            }
        } else if copying {
            text.push_str(line);
            text.push('\n');
        }
    }
    text
}

fn inf_checksum(root: &Path, name: &str) -> Result<Option<String>> {
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Ok(None);
    }
    // Linux sees Windows file names case-sensitively.
    let folder = entry(&root.join("Windows"), "INF")?.context("the image has no INF folder")?;
    let Some(inf) = entry(&folder, name)? else {
        return Ok(None);
    };
    Ok(Some(format!("{:x}", Sha256::digest(std::fs::read(inf)?))))
}

fn entry(folder: &Path, name: &str) -> Result<Option<std::path::PathBuf>> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|found| found.eq_ignore_ascii_case(name))
            && !entry.file_type()?.is_symlink()
        {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::pxe::windows_linux_registry::parse_export;

    fn text(value: &str) -> String {
        let bytes = value
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>();
        format!("hex(1):{}", bytes.join(","))
    }

    fn device(id: &str, slot: &str, service: &str, start: u32, if_type: u32) -> String {
        format!(
            "[\\ControlSet001\\Enum\\{id}]\n\"Driver\"={driver}\n\"Service\"={svc}\n\"HardwareID\"={hw}\n\n\
             [\\ControlSet001\\Enum\\{id}\\Properties\\{{Ab}}]\n@=hex(ffff0012):41,00\n\n\
             [\\ControlSet001\\Control\\Class\\{NET_CLASS}\\{slot}]\n\"DriverDesc\"={desc}\n\"InfPath\"={inf}\n\"*IfType\"=dword:{if_type:08x}\n\n\
             [\\ControlSet001\\Control\\Class\\{NET_CLASS}\\{slot}\\Linkage]\n\"Export\"={desc}\n\n\
             [\\ControlSet001\\Control\\Class\\{NET_CLASS}\\{slot}\\Ndi]\n\"Kept\"=dword:00000001\n\n\
             [\\ControlSet001\\Services\\{service}]\n\"Type\"=dword:00000001\n\"Start\"=dword:{start:08x}\n\n",
            driver = text(&format!("{NET_CLASS}\\{slot}")),
            svc = text(service),
            hw = text(r"PCI\VEN_10EC&DEV_8125"),
            desc = text(&format!("Card {slot}")),
            inf = text("nic.inf"),
        )
    }

    fn nics(devices: &[String]) -> Vec<WindowsNic> {
        let export = format!(
            "Windows Registry Editor Version 5.00\n\n[\\Select]\n\"Current\"=dword:00000001\n\n{}",
            devices.concat()
        );
        let hive = parse_export(&export).unwrap();
        nics_in(&export, &hive, |_| Ok(Some("ab".into()))).unwrap()
    }

    #[test]
    fn saves_the_device_and_class_entries_without_the_image_interface() {
        let id = r"PCI\VEN_10EC&DEV_8125&SUBSYS_7D991462&REV_05\01000000684CE00000";
        // A longer path with the same start belongs to another card.
        let other = r"PCI\VEN_10EC&DEV_8125&SUBSYS_7D991462&REV_05\01000000684CE000001";
        let found = nics(&[
            device(id, "0000", "rt640x64", 0, 6),
            device(other, "0004", "rt640x64", 0, 6),
        ]);
        assert_eq!(found.len(), 2);
        let nic = &found[0];
        assert_eq!(nic.instance_id, id);
        assert_eq!(nic.name, "Card 0000");
        assert_eq!(nic.hardware_ids, [r"PCI\VEN_10EC&DEV_8125"]);
        let sections = nic
            .registry
            .lines()
            .filter(|line| line.starts_with('['))
            .collect::<Vec<_>>();
        assert_eq!(
            sections,
            [
                format!(r"[{REGISTRY_ROOT}\Enum\{id}]"),
                format!(r"[{REGISTRY_ROOT}\Enum\{id}\Properties\{{Ab}}]"),
                format!(r"[{REGISTRY_ROOT}\Control\Class\{NET_CLASS}\0000]"),
                format!(r"[{REGISTRY_ROOT}\Control\Class\{NET_CLASS}\0000\Ndi]"),
            ]
        );
        assert!(nic.registry.contains("@=hex(ffff0012):41,00"));
    }

    #[test]
    fn ignores_wireless_cards_and_cards_that_do_not_start_at_boot() {
        assert!(nics(&[
            device(r"PCI\VEN_8086&DEV_7A70\3&1", "0003", "Netwtw14", 0, 71),
            device(r"PCI\VEN_8086&DEV_15F3\3&2", "0004", "e2f", 3, 6),
            device(r"ROOT\KDNIC\0000", "0001", "kdnic", 0, 6),
        ])
        .is_empty());
    }

    /// `DISKLESS_WINDOWS_ROOT=<mounted Windows volume>`; needs hivexregedit.
    #[test]
    #[ignore = "needs a mounted Windows volume"]
    fn reads_the_cards_of_a_real_windows_volume() {
        let root = std::env::var("DISKLESS_WINDOWS_ROOT").expect("DISKLESS_WINDOWS_ROOT");
        for nic in read_boot_nics(Path::new(&root)).unwrap() {
            println!(
                "{} | {} | {} bytes",
                nic.name,
                nic.instance_id,
                nic.registry.len()
            );
        }
    }
}
