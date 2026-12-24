//! Hardware of a client, as read by iPXE at its latest network boot.
//!
//! iPXE runs before any operating system, so the report works for every image
//! and needs no software in it. It carries SMBIOS strings and numbers plus PCI
//! IDs; device names come from the server's own PCI ID list when displayed.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

const MAX_ITEMS: usize = 32;
const MAX_TEXT: usize = 128;
/// Where the `hwdata` and `pci.ids` packages install the PCI ID list.
const PCI_ID_LISTS: [&str; 2] = ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hardware {
    pub firmware: Option<String>,
    pub architecture: Option<String>,
    pub boot_mac: Option<String>,
    pub system_manufacturer: Option<String>,
    pub system_product: Option<String>,
    pub system_serial: Option<String>,
    pub board_manufacturer: Option<String>,
    pub board_product: Option<String>,
    pub board_version: Option<String>,
    pub board_serial: Option<String>,
    pub bios_vendor: Option<String>,
    pub bios_version: Option<String>,
    pub bios_date: Option<String>,
    pub processors: Vec<Processor>,
    pub memory_slots: usize,
    pub memory: Vec<MemoryModule>,
    pub devices: Vec<PciDevice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Processor {
    pub model: Option<String>,
    pub socket: Option<String>,
    pub cores: Option<u32>,
    pub threads: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryModule {
    pub slot: Option<String>,
    /// Absent when the firmware does not know the module's size.
    pub size_mb: Option<u32>,
    pub kind: Option<String>,
    pub speed_mts: Option<u32>,
    pub manufacturer: Option<String>,
    pub part_number: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Storage,
    Network,
    Display,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PciDevice {
    pub kind: DeviceKind,
    pub address: String,
    pub vendor_id: String,
    pub device_id: String,
    pub revision: String,
    /// The network adapter this client booted from.
    pub boot: bool,
    #[serde(default)]
    pub vendor: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

/// A firmware string, without the fillers board makers leave in unused fields.
fn text(value: Option<&String>) -> Option<String> {
    let cleaned: String = value?
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_TEXT)
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let filler = [
        "",
        "to be filled by o.e.m.",
        "default string",
        "not specified",
        "not applicable",
        "system manufacturer",
        "system product name",
        "system serial number",
        "unknown",
        "none",
        "n/a",
    ];
    (!filler.contains(&cleaned.to_lowercase().as_str())).then_some(cleaned)
}

/// A little-endian SMBIOS number sent as raw hexadecimal bytes.
fn number(value: Option<&String>) -> Option<u32> {
    let value = value?;
    if value.is_empty() || value.len() > 8 || value.len() % 2 != 0 || !value.is_ascii() {
        return None;
    }
    (0..value.len()).step_by(2).try_fold(0, |total, index| {
        let byte = u32::from_str_radix(&value[index..index + 2], 16).ok()?;
        Some(total | byte << (index * 4))
    })
}

/// A count whose one-byte field holds FF when the real value is in the wider one.
fn count(narrow: Option<&String>, wide: Option<&String>) -> Option<u32> {
    match number(narrow) {
        Some(0xff) => number(wide).filter(|value| (1..0xffff).contains(value)),
        value => value.filter(|value| *value != 0),
    }
}

/// SMBIOS type 17 size: megabytes, or kilobytes when the top bit is set.
fn module_size(size: u32, extended: Option<u32>) -> Option<u32> {
    match size {
        0xffff => None,
        0x7fff => extended.map(|size| size & 0x7fff_ffff),
        kilobytes if kilobytes & 0x8000 != 0 => Some((kilobytes & 0x7fff) / 1024),
        megabytes => Some(megabytes),
    }
}

fn memory_kind(code: u32) -> Option<&'static str> {
    Some(match code {
        0x12 => "DDR",
        0x13 => "DDR2",
        0x18 => "DDR3",
        0x1a => "DDR4",
        0x1b => "LPDDR",
        0x1c => "LPDDR2",
        0x1d => "LPDDR3",
        0x1e => "LPDDR4",
        0x20 => "HBM",
        0x21 => "HBM2",
        0x22 => "DDR5",
        0x23 => "LPDDR5",
        _ => return None,
    })
}

fn pci_device(value: &str, boot_address: Option<&str>) -> Option<PciDevice> {
    let fields: Vec<_> = value.split('~').collect();
    let [address, class, vendor_id, device_id, revision] = fields[..] else {
        return None;
    };
    let hex = |value: &str, length| {
        value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    let kind = match class {
        "01" => DeviceKind::Storage,
        "02" => DeviceKind::Network,
        "03" => DeviceKind::Display,
        _ => return None,
    };
    let valid_address = address.len() <= 16
        && address
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b':' | b'.'));
    (valid_address && hex(vendor_id, 4) && hex(device_id, 4) && hex(revision, 2)).then(|| {
        PciDevice {
            kind,
            address: address.into(),
            vendor_id: vendor_id.to_lowercase(),
            device_id: device_id.to_lowercase(),
            revision: revision.to_lowercase(),
            boot: kind == DeviceKind::Network && boot_address == Some(address),
            vendor: None,
            name: None,
        }
    })
}

/// Read the form body iPXE posts. iPXE encodes a space as `%20` and leaves a
/// plus sign as it is, unlike a browser, so `+` must not become a space.
pub fn parse_form(body: &str) -> Hardware {
    let query = body.replace('+', "%2B");
    let form = reqwest::Url::parse("http://client/").map(|mut url| {
        url.set_query(Some(&query));
        url.query_pairs().into_owned().collect()
    });
    parse(&form.unwrap_or_default())
}

/// Unknown, missing and malformed fields are left out.
fn parse(form: &HashMap<String, String>) -> Hardware {
    let string = |key: &str| text(form.get(key));
    let cpu_model = string("cpu_model");
    let mut processors = Vec::new();
    for index in 0..MAX_ITEMS {
        let field = |name: &str| form.get(&format!("cpu{index}_{name}"));
        let Some(status) = number(field("status")) else {
            break;
        };
        // Bit 6 is clear for an empty socket.
        if status & 0x40 == 0 {
            continue;
        }
        processors.push(Processor {
            // CPUID names the processor even where the firmware does not.
            model: cpu_model.clone().or_else(|| text(field("model"))),
            socket: text(field("socket")),
            cores: count(field("cores"), field("cores2")),
            threads: count(field("threads"), field("threads2")),
        });
    }
    if processors.is_empty() && cpu_model.is_some() {
        processors.push(Processor {
            model: cpu_model,
            socket: None,
            cores: None,
            threads: None,
        });
    }

    let mut memory_slots = 0;
    let mut memory = Vec::new();
    for index in 0..MAX_ITEMS {
        let field = |name: &str| form.get(&format!("mem{index}_{name}"));
        let Some(size) = number(field("size")) else {
            break;
        };
        memory_slots += 1;
        if size == 0 {
            continue;
        }
        let speed = |name| number(field(name)).filter(|speed| (1..0xffff).contains(speed));
        memory.push(MemoryModule {
            slot: text(field("slot")),
            size_mb: module_size(size, number(field("size2"))),
            kind: number(field("type")).and_then(memory_kind).map(Into::into),
            speed_mts: speed("speed2").or_else(|| speed("speed")),
            manufacturer: text(field("manufacturer")),
            part_number: text(field("part")),
        });
    }

    let boot_address = form.get("boot_address").map(String::as_str);
    Hardware {
        firmware: string("platform"),
        architecture: string("arch"),
        boot_mac: string("boot_mac"),
        system_manufacturer: string("system_manufacturer"),
        system_product: string("system_product"),
        system_serial: string("system_serial"),
        board_manufacturer: string("board_manufacturer"),
        board_product: string("board_product"),
        board_version: string("board_version"),
        board_serial: string("board_serial"),
        bios_vendor: string("bios_vendor"),
        bios_version: string("bios_version"),
        bios_date: string("bios_date"),
        processors,
        memory_slots,
        memory,
        devices: (0..MAX_ITEMS)
            .map_while(|index| form.get(&format!("pci{index}")))
            .filter_map(|value| pci_device(value, boot_address))
            .collect(),
    }
}

/// Replace the stored report with a newer one.
pub async fn save(pool: &SqlitePool, client_id: &str, hardware: &Hardware) -> Result<()> {
    sqlx::query(
        "INSERT INTO client_hardware (client_id, report, reported_at) VALUES (?, ?, ?)
         ON CONFLICT(client_id) DO UPDATE SET report = excluded.report, reported_at = excluded.reported_at",
    )
    .bind(client_id)
    .bind(serde_json::to_string(hardware)?)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .context("failed to store the client's hardware")?;
    Ok(())
}

/// The latest report and when it arrived, with PCI devices named.
pub async fn load(pool: &SqlitePool, client_id: &str) -> Result<Option<(Hardware, String)>> {
    let stored: Option<(String, String)> =
        sqlx::query_as("SELECT report, reported_at FROM client_hardware WHERE client_id = ?")
            .bind(client_id)
            .fetch_optional(pool)
            .await
            .context("failed to read the client's hardware")?;
    let Some((report, reported_at)) = stored else {
        return Ok(None);
    };
    let mut hardware: Hardware =
        serde_json::from_str(&report).context("the stored hardware report is invalid")?;
    let hardware = tokio::task::spawn_blocking(move || {
        match PCI_ID_LISTS.iter().map(PathBuf::from).find(|path| path.is_file()) {
            Some(path) => {
                if let Err(error) = name_devices(&mut hardware.devices, &path) {
                    tracing::warn!(error = %format_args!("{error:#}"), "could not name PCI devices");
                }
            }
            None => tracing::debug!("no PCI ID list is installed; showing device IDs only"),
        }
        hardware
    })
    .await
    .context("PCI device naming task failed")?;
    Ok(Some((hardware, reported_at)))
}

fn name_devices(devices: &mut [PciDevice], list: &Path) -> Result<()> {
    let bytes =
        std::fs::read(list).with_context(|| format!("failed to read {}", list.display()))?;
    apply_names(devices, &String::from_utf8_lossy(&bytes));
    Ok(())
}

/// Vendors start a line, their devices follow behind one tab, and subsystems
/// behind two. The vendor section ends at the device class list ("C 00").
fn apply_names(devices: &mut [PciDevice], list: &str) {
    let mut vendor = "";
    for line in list.lines() {
        if line.starts_with("C ") {
            break;
        }
        if line.is_empty() || line.starts_with('#') || line.starts_with("\t\t") {
            continue;
        }
        let nested = line.strip_prefix('\t');
        let Some((id, name)) = nested.unwrap_or(line).split_once("  ") else {
            continue;
        };
        if nested.is_none() {
            vendor = id;
        }
        for device in devices
            .iter_mut()
            .filter(|device| device.vendor_id == vendor)
        {
            if nested.is_none() {
                device.vendor = Some(name.trim().into());
            } else if device.device_id == id {
                device.name = Some(name.trim().into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(fields: &[(&str, &str)]) -> HashMap<String, String> {
        fields
            .iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect()
    }

    #[test]
    fn a_report_is_decoded_and_firmware_fillers_are_dropped() {
        let hardware = parse(&form(&[
            ("platform", "efi"),
            ("boot_address", "0000:02:00.0"),
            ("cpu_model", "Example CPU 9000  "),
            ("system_product", "To Be Filled By O.E.M."),
            ("board_product", "X1\u{7} Board"),
            ("cpu0_status", "41"),
            ("cpu0_cores", "ff"),
            ("cpu0_cores2", "2c01"),
            ("cpu0_threads", "20"),
            ("cpu1_status", "00"),
            ("mem0_size", "0040"),
            ("mem0_type", "22"),
            ("mem0_speed", "c012"),
            ("mem0_speed2", "f015"),
            ("mem1_size", "0000"),
            ("mem2_size", "ff7f"),
            ("mem2_size2", "00800000"),
            ("mem3_size", "0084"),
            ("pci0", "0000:01:00.0~03~10de~2684~a1"),
            ("pci1", "0000:02:00.0~02~10EC~8125~05"),
            ("pci2", "0000:03:00.0~02~<x>~8125~05"),
        ]));

        assert_eq!(hardware.firmware.as_deref(), Some("efi"));
        assert_eq!(hardware.system_product, None);
        assert_eq!(hardware.board_product.as_deref(), Some("X1 Board"));
        assert_eq!(hardware.processors.len(), 1);
        assert_eq!(
            hardware.processors[0].model.as_deref(),
            Some("Example CPU 9000")
        );
        assert_eq!(hardware.processors[0].cores, Some(300));
        assert_eq!(hardware.processors[0].threads, Some(32));
        assert_eq!(hardware.memory_slots, 4);
        let sizes: Vec<_> = hardware
            .memory
            .iter()
            .map(|module| module.size_mb)
            .collect();
        assert_eq!(sizes, [Some(16384), Some(32768), Some(1)]);
        assert_eq!(hardware.memory[0].kind.as_deref(), Some("DDR5"));
        assert_eq!(hardware.memory[0].speed_mts, Some(5616));
        assert_eq!(hardware.devices.len(), 2);
        assert_eq!(hardware.devices[0].kind, DeviceKind::Display);
        assert!(!hardware.devices[0].boot);
        assert!(hardware.devices[1].boot);
    }

    #[test]
    fn an_ipxe_form_keeps_plus_signs_and_bars() {
        let hardware = parse_form(
            "system_product=Standard%20PC%20(Q35%20+%20ICH9,%202009)&board_product=Z1%20%23%20Pro%20||%20x&board_serial=",
        );
        assert_eq!(
            hardware.system_product.as_deref(),
            Some("Standard PC (Q35 + ICH9, 2009)")
        );
        assert_eq!(hardware.board_product.as_deref(), Some("Z1 # Pro || x"));
        assert_eq!(hardware.board_serial, None);
    }

    #[test]
    fn an_empty_or_hostile_report_is_harmless() {
        assert_eq!(parse(&HashMap::new()), Hardware::default());
        let hardware = parse(&form(&[
            ("cpu0_status", "é1"),
            ("mem0_size", "zz"),
            ("pci0", "~~~~~~~"),
            ("board_product", &"x".repeat(5000)),
        ]));
        assert!(hardware.processors.is_empty() && hardware.memory.is_empty());
        assert!(hardware.devices.is_empty());
        assert_eq!(
            hardware.board_product.map(|name| name.len()),
            Some(MAX_TEXT)
        );
    }

    #[test]
    fn devices_are_named_only_from_their_own_vendor() {
        let mut devices: Vec<_> = ["10ec~8125", "8086~8125", "ffff~0001"]
            .iter()
            .map(|ids| pci_device(&format!("0000:00:00.0~02~{ids}~00"), None).unwrap())
            .collect();
        apply_names(
            &mut devices,
            "# comment\n10ec  Realtek\n\t8125  RTL8125 2.5GbE\n\t\t10ec 8125  Subsystem\n8086  Intel\n\t0001  Other\nC 02  Network\n\t8125  Wrong\n",
        );
        assert_eq!(devices[0].vendor.as_deref(), Some("Realtek"));
        assert_eq!(devices[0].name.as_deref(), Some("RTL8125 2.5GbE"));
        assert_eq!(devices[1].vendor.as_deref(), Some("Intel"));
        assert_eq!(devices[1].name, None);
        assert_eq!(devices[2].vendor, None);
    }
}
