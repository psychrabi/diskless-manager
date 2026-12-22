//! Firmware iBFT discovery: the boot NIC for the WinPE installer, and the boot
//! target for the client console.

use anyhow::{anyhow, Result};

/// Firmware implementations use both the original `iBFT` spelling and the
/// ACPI table-name spelling `IBFT`.
const IBFT_SIGNATURES: [&[u8; 4]; 2] = [b"iBFT", b"IBFT"];

/// ACPI table signatures are passed to `GetSystemFirmwareTable` as the four
/// bytes packed little-endian into a DWORD.
fn firmware_table_id(signature: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*signature)
}

fn read_boot_mac_from_signatures(
    mut table_for: impl FnMut(&[u8; 4]) -> Result<Option<Vec<u8>>>,
) -> Result<Option<String>> {
    for signature in IBFT_SIGNATURES {
        let Some(table) = table_for(signature)? else {
            continue;
        };
        let mac = crate::ibft::boot_mac(&table).map_err(|error| {
            anyhow!(
                "{} firmware table: {error}",
                String::from_utf8_lossy(signature)
            )
        })?;
        return Ok(mac.map(|mac| format_mac(&mac)));
    }
    Ok(None)
}

/// Format a MAC address as lowercase colon-separated hex.
fn format_mac(mac: &[u8; 6]) -> String {
    let mut text = String::with_capacity(17);
    for (index, byte) in mac.iter().enumerate() {
        if index > 0 {
            text.push(':');
        }
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// The iSCSI target firmware booted this Windows from, if any.
#[cfg(windows)]
pub(crate) fn read_ibft_boot_target() -> Result<Option<String>> {
    windows::read_ibft_boot_target()
}

#[cfg(windows)]
pub(crate) fn read_ibft_boot_mac() -> Result<Option<String>> {
    windows::read_ibft_boot_mac()
}

#[cfg(windows)]
mod windows {
    use super::{firmware_table_id, read_boot_mac_from_signatures, IBFT_SIGNATURES};
    use anyhow::{anyhow, ensure, Context, Result};
    use std::{io, ptr::null_mut};
    use windows_sys::Win32::System::SystemInformation::{
        GetSystemFirmwareTable, ACPI, FIRMWARE_TABLE_PROVIDER,
    };

    const MAX_FIRMWARE_TABLE_BYTES: u32 = 16 * 1024 * 1024;

    fn firmware_table(signature: &[u8; 4]) -> Result<Option<Vec<u8>>> {
        let provider: FIRMWARE_TABLE_PROVIDER = ACPI;
        let table_id = firmware_table_id(signature);
        // The first call with a null buffer returns the required table size.
        let size = unsafe { GetSystemFirmwareTable(provider, table_id, null_mut(), 0) };
        if size == 0 {
            return Ok(None);
        }
        let name = String::from_utf8_lossy(signature);
        ensure!(
            size <= MAX_FIRMWARE_TABLE_BYTES,
            "firmware table {name} exceeds {MAX_FIRMWARE_TABLE_BYTES} bytes"
        );
        let mut buffer = vec![0u8; size as usize];
        // The buffer is allocated for the queried size and stays alive through the call.
        let written =
            unsafe { GetSystemFirmwareTable(provider, table_id, buffer.as_mut_ptr(), size) };
        if written == 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("read {name} firmware table"));
        }
        if written > size {
            return Err(anyhow!(
                "{name} firmware table grew between size and read calls"
            ));
        }
        buffer.truncate(written as usize);
        Ok(Some(buffer))
    }

    pub(super) fn read_ibft_boot_target() -> Result<Option<String>> {
        for signature in IBFT_SIGNATURES {
            if let Some(table) = firmware_table(signature)? {
                return crate::ibft::boot_target(&table)
                    .map(|target| target.map(str::to_owned))
                    .map_err(|error| anyhow!("iSCSI boot firmware table: {error}"));
            }
        }
        Ok(None)
    }

    pub(super) fn read_ibft_boot_mac() -> Result<Option<String>> {
        read_boot_mac_from_signatures(firmware_table)
    }
}

#[cfg(test)]
mod tests {
    use super::{firmware_table_id, read_boot_mac_from_signatures};

    const CONTROL_OFFSET: usize = 48;
    const CONTROL_LEN: usize = 10;
    const NIC_BLOCK_LEN: usize = 102;
    const NIC_MAC_OFFSET: usize = 90;
    const BLOCK_FLAG_VALID: u8 = 0x01;
    const BLOCK_FLAG_BOOT_SELECTED: u8 = 0x02;

    fn mac(last: u8) -> [u8; 6] {
        [0x02, 0x00, 0x00, 0x00, 0x00, last]
    }

    fn table(signature: &[u8; 4], address: [u8; 6]) -> Vec<u8> {
        let mut table = vec![0u8; CONTROL_OFFSET + CONTROL_LEN];
        table[..4].copy_from_slice(signature);
        table[CONTROL_OFFSET] = 1;
        table[CONTROL_OFFSET + 1] = 1;
        table[CONTROL_OFFSET + 2..CONTROL_OFFSET + 4]
            .copy_from_slice(&(CONTROL_LEN as u16).to_le_bytes());
        let nic_offset = table.len() as u16;
        table[CONTROL_OFFSET + 8..CONTROL_OFFSET + 10].copy_from_slice(&nic_offset.to_le_bytes());
        table.resize(table.len() + NIC_BLOCK_LEN, 0);
        let nic = &mut table[nic_offset as usize..];
        nic[0] = 3;
        nic[1] = 1;
        nic[2..4].copy_from_slice(&(NIC_BLOCK_LEN as u16).to_le_bytes());
        nic[5] = BLOCK_FLAG_VALID | BLOCK_FLAG_BOOT_SELECTED;
        nic[NIC_MAC_OFFSET..NIC_MAC_OFFSET + 6].copy_from_slice(&address);
        let length = table.len() as u32;
        table[4..8].copy_from_slice(&length.to_le_bytes());
        table
    }

    #[test]
    fn firmware_table_ids_use_little_endian_signatures() {
        assert_eq!(firmware_table_id(b"iBFT"), 0x5446_4269);
        assert_eq!(firmware_table_id(b"IBFT"), 0x5446_4249);
        assert_eq!(u32::from_be_bytes(*b"ACPI"), 0x4143_5049);
    }

    #[test]
    fn first_present_signature_wins() {
        let mut asked = Vec::new();
        let result = read_boot_mac_from_signatures(|signature| {
            asked.push(*signature);
            Ok(Some(table(signature, mac(1))))
        })
        .unwrap();
        assert_eq!(result.as_deref(), Some("02:00:00:00:00:01"));
        assert_eq!(asked, vec![*b"iBFT"]);
    }

    #[test]
    fn legacy_signature_is_queried_when_ibft_is_absent() {
        let mut asked = Vec::new();
        let result = read_boot_mac_from_signatures(|signature| {
            asked.push(*signature);
            Ok((signature == b"IBFT").then(|| table(signature, mac(2))))
        })
        .unwrap();
        assert_eq!(result.as_deref(), Some("02:00:00:00:00:02"));
        assert_eq!(asked, vec![*b"iBFT", *b"IBFT"]);
    }

    #[test]
    fn absent_tables_are_not_an_error() {
        let mut asked = Vec::new();
        let result = read_boot_mac_from_signatures(|signature| {
            asked.push(*signature);
            Ok(None)
        })
        .unwrap();
        assert_eq!(result, None);
        assert_eq!(asked, vec![*b"iBFT", *b"IBFT"]);
    }

    #[test]
    fn malformed_ibft_is_reported_with_its_signature() {
        let mut asked = Vec::new();
        let error = read_boot_mac_from_signatures(|signature| {
            asked.push(*signature);
            Ok(Some(vec![0u8; 4]))
        })
        .unwrap_err();
        assert!(error.to_string().contains("iBFT firmware table"));
        assert_eq!(asked, vec![*b"iBFT"]);
    }
}
