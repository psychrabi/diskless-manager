//! Minimal iSCSI Boot Firmware Table (iBFT) reader.
//!
//! The layout follows the iBFT 1.01 specification as published with ACPI 3.0b:
//! a 36-byte ACPI table header, 12 reserved bytes, then a control block at byte
//! 48. The control block is a 6-byte common block header, a 16-bit extensions
//! count, and a list of 16-bit offsets from the table start. NIC block type 3 is
//! 102 bytes long; its 6-byte MAC address sits at byte 90 after the IPv6
//! address, gateway, DNS, DHCP and VLAN fields.
//!
//! Firmware occasionally spells the signature `IBFT` (the ACPI name) instead
//! of `iBFT` (the original specification and iPXE spelling), so both are
//! accepted. Every read is explicitly bounds checked; malformed offsets are
//! ignored, while a damaged control block or conflicting boot selections are
//! reported as errors.

use std::fmt;

const ACPI_HEADER_LEN: usize = 36;
const IBFT_RESERVED_LEN: usize = 12;
const CONTROL_OFFSET: usize = ACPI_HEADER_LEN + IBFT_RESERVED_LEN;
const BLOCK_HEADER_LEN: usize = 6;
const CONTROL_FIXED_LEN: usize = BLOCK_HEADER_LEN + 2;
const NIC_BLOCK_LEN: usize = 102;
const NIC_MAC_OFFSET: usize = 90;

const BLOCK_TYPE_CONTROL: u8 = 1;
const BLOCK_TYPE_NIC: u8 = 3;
const BLOCK_FLAG_VALID: u8 = 0x01;
const BLOCK_FLAG_BOOT_SELECTED: u8 = 0x02;

/// Reasons an iBFT table cannot produce a unique boot NIC MAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IbftError {
    /// The buffer is shorter than the fixed header or declared table length.
    TruncatedTable,
    /// The ACPI signature is neither `iBFT` nor `IBFT`.
    InvalidSignature,
    /// The declared ACPI table length cannot hold a control block.
    InvalidTableLength,
    /// The control block is missing, has the wrong type, or extends past the table.
    InvalidControlBlock,
    /// Multiple distinct NIC blocks claim to be the firmware boot NIC.
    MultipleSelectedBootNics,
    /// More than one valid NIC is present and none is marked boot-selected.
    AmbiguousBootNics,
}

impl fmt::Display for IbftError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TruncatedTable => "the iSCSI boot firmware table is truncated",
            Self::InvalidSignature => "the iSCSI boot firmware table has no iBFT signature",
            Self::InvalidTableLength => {
                "the iSCSI boot firmware table declares an invalid length"
            }
            Self::InvalidControlBlock => "the iSCSI boot firmware table has a damaged control block",
            Self::MultipleSelectedBootNics => {
                "the iSCSI boot firmware table selects multiple network adapters"
            }
            Self::AmbiguousBootNics => {
                "the iSCSI boot firmware table names multiple network adapters without selecting one"
            }
        })
    }
}

impl std::error::Error for IbftError {}

#[derive(Debug, Clone, Copy)]
struct BlockHeader {
    kind: u8,
    length: u16,
    flags: u8,
}

fn block_at(table: &[u8], offset: usize) -> Option<(BlockHeader, usize)> {
    let header_end = offset.checked_add(BLOCK_HEADER_LEN)?;
    if header_end > table.len() {
        return None;
    }
    let length = u16::from_le_bytes([table[offset + 2], table[offset + 3]]);
    let block_end = offset.checked_add(usize::from(length))?;
    if block_end > table.len() {
        return None;
    }
    Some((
        BlockHeader {
            kind: table[offset],
            length,
            flags: table[offset + 5],
        },
        offset,
    ))
}

/// Parse an iBFT table and return its unique boot NIC MAC, if one is known.
///
/// A boot-selected NIC wins even when other valid NIC blocks are present. When
/// no block carries the boot-selected flag, exactly one distinct valid non-zero
/// MAC must be present. Duplicate entries for the same MAC count as one NIC.
pub fn boot_mac(table: &[u8]) -> Result<Option<[u8; 6]>, IbftError> {
    if table.len() < 4 {
        return Err(IbftError::TruncatedTable);
    }
    let signature = &table[..4];
    if signature != b"iBFT" && signature != b"IBFT" {
        return Err(IbftError::InvalidSignature);
    }
    if table.len() < CONTROL_OFFSET {
        return Err(IbftError::TruncatedTable);
    }
    let declared_len = u32::from_le_bytes([table[4], table[5], table[6], table[7]]) as usize;
    if declared_len < CONTROL_OFFSET + CONTROL_FIXED_LEN {
        return Err(IbftError::InvalidTableLength);
    }
    if declared_len > table.len() {
        return Err(IbftError::TruncatedTable);
    }
    let table = &table[..declared_len];

    let (control, control_start) =
        block_at(table, CONTROL_OFFSET).ok_or(IbftError::InvalidControlBlock)?;
    if control.kind != BLOCK_TYPE_CONTROL || usize::from(control.length) < CONTROL_FIXED_LEN {
        return Err(IbftError::InvalidControlBlock);
    }
    let control_end = control_start + usize::from(control.length);
    let mut selected: Option<[u8; 6]> = None;
    let mut valid: Vec<[u8; 6]> = Vec::new();
    let mut position = control_start + CONTROL_FIXED_LEN;
    while position + 2 <= control_end {
        let offset = usize::from(u16::from_le_bytes([table[position], table[position + 1]]));
        position += 2;
        if offset == 0 {
            continue;
        }
        let Some((header, start)) = block_at(table, offset) else {
            continue;
        };
        if header.kind != BLOCK_TYPE_NIC
            || usize::from(header.length) < NIC_BLOCK_LEN
            || header.flags & BLOCK_FLAG_VALID == 0
        {
            continue;
        }
        let mac_start = start + NIC_MAC_OFFSET;
        let mac: [u8; 6] = table[mac_start..mac_start + 6]
            .try_into()
            .map_err(|_| IbftError::TruncatedTable)?;
        if mac == [0; 6] {
            continue;
        }
        if header.flags & BLOCK_FLAG_BOOT_SELECTED != 0 {
            match selected {
                Some(existing) if existing != mac => {
                    return Err(IbftError::MultipleSelectedBootNics);
                }
                _ => selected = Some(mac),
            }
        }
        if !valid.contains(&mac) {
            valid.push(mac);
        }
    }

    if let Some(mac) = selected {
        return Ok(Some(mac));
    }
    match valid.as_slice() {
        [] => Ok(None),
        [mac] => Ok(Some(*mac)),
        _ => Err(IbftError::AmbiguousBootNics),
    }
}

/// Format a MAC address as lowercase colon-separated hex.
pub fn format_mac(mac: &[u8; 6]) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    const CONTROL_OFFSETS: usize = 5;
    const CONTROL_LEN: usize = CONTROL_FIXED_LEN + CONTROL_OFFSETS * 2;

    fn mac(last: u8) -> [u8; 6] {
        [0x02, 0x00, 0x00, 0x00, 0x00, last]
    }

    fn table(signature: &[u8; 4]) -> Vec<u8> {
        let mut table = vec![0u8; CONTROL_OFFSET + CONTROL_LEN];
        table[..4].copy_from_slice(signature);
        let length = table.len() as u32;
        table[4..8].copy_from_slice(&length.to_le_bytes());
        table[CONTROL_OFFSET] = BLOCK_TYPE_CONTROL;
        table[CONTROL_OFFSET + 1] = 1;
        table[CONTROL_OFFSET + 2..CONTROL_OFFSET + 4]
            .copy_from_slice(&(CONTROL_LEN as u16).to_le_bytes());
        table
    }

    fn set_offset(table: &mut [u8], index: usize, offset: u16) {
        let position = CONTROL_OFFSET + CONTROL_FIXED_LEN + index * 2;
        table[position..position + 2].copy_from_slice(&offset.to_le_bytes());
    }

    fn append_nic(table: &mut Vec<u8>, index: u8, flags: u8, address: [u8; 6]) -> u16 {
        let offset = table.len();
        assert!(offset <= u16::MAX as usize);
        let mut block = vec![0u8; NIC_BLOCK_LEN];
        block[0] = BLOCK_TYPE_NIC;
        block[1] = 1;
        block[2..4].copy_from_slice(&(NIC_BLOCK_LEN as u16).to_le_bytes());
        block[4] = index;
        block[5] = flags;
        for (position, byte) in block[6..NIC_MAC_OFFSET].iter_mut().enumerate() {
            *byte = (position as u8).wrapping_add(0x40);
        }
        block[NIC_MAC_OFFSET..NIC_MAC_OFFSET + 6].copy_from_slice(&address);
        table.extend_from_slice(&block);
        let length = table.len() as u32;
        table[4..8].copy_from_slice(&length.to_le_bytes());
        offset as u16
    }

    #[test]
    fn boot_selected_nic_wins_over_other_valid_nics() {
        let mut fixture = table(b"iBFT");
        let nic0 = append_nic(&mut fixture, 0, BLOCK_FLAG_VALID, mac(1));
        let nic1 = append_nic(
            &mut fixture,
            1,
            BLOCK_FLAG_VALID | BLOCK_FLAG_BOOT_SELECTED,
            mac(2),
        );
        set_offset(&mut fixture, 1, nic0);
        set_offset(&mut fixture, 3, nic1);
        assert_eq!(boot_mac(&fixture), Ok(Some(mac(2))));
        assert_eq!(format_mac(&mac(0xab)), "02:00:00:00:00:ab");
    }

    #[test]
    fn one_valid_nic_is_selected_without_the_boot_flag() {
        let mut fixture = table(b"iBFT");
        let invalid = append_nic(&mut fixture, 0, 0, mac(1));
        let valid = append_nic(&mut fixture, 1, BLOCK_FLAG_VALID, mac(2));
        set_offset(&mut fixture, 1, invalid);
        set_offset(&mut fixture, 3, valid);
        assert_eq!(boot_mac(&fixture), Ok(Some(mac(2))));
    }

    #[test]
    fn duplicate_macs_for_one_nic_are_not_ambiguous() {
        let mut fixture = table(b"iBFT");
        let nic0 = append_nic(&mut fixture, 0, BLOCK_FLAG_VALID, mac(7));
        let nic1 = append_nic(&mut fixture, 1, BLOCK_FLAG_VALID, mac(7));
        set_offset(&mut fixture, 1, nic0);
        set_offset(&mut fixture, 3, nic1);
        assert_eq!(boot_mac(&fixture), Ok(Some(mac(7))));
    }

    #[test]
    fn distinct_unselected_nics_are_ambiguous() {
        let mut fixture = table(b"iBFT");
        let nic0 = append_nic(&mut fixture, 0, BLOCK_FLAG_VALID, mac(1));
        let nic1 = append_nic(&mut fixture, 1, BLOCK_FLAG_VALID, mac(2));
        set_offset(&mut fixture, 1, nic0);
        set_offset(&mut fixture, 3, nic1);
        assert_eq!(boot_mac(&fixture), Err(IbftError::AmbiguousBootNics));
    }

    #[test]
    fn distinct_selected_nics_are_rejected() {
        let mut fixture = table(b"iBFT");
        let selected = BLOCK_FLAG_VALID | BLOCK_FLAG_BOOT_SELECTED;
        let nic0 = append_nic(&mut fixture, 0, selected, mac(1));
        let nic1 = append_nic(&mut fixture, 1, selected, mac(2));
        set_offset(&mut fixture, 1, nic0);
        set_offset(&mut fixture, 3, nic1);
        assert_eq!(boot_mac(&fixture), Err(IbftError::MultipleSelectedBootNics));
    }

    #[test]
    fn zero_macs_and_invalid_blocks_are_ignored() {
        let mut fixture = table(b"iBFT");
        let zero = append_nic(&mut fixture, 0, BLOCK_FLAG_VALID, [0; 6]);
        let invalid = append_nic(&mut fixture, 1, 0, mac(4));
        set_offset(&mut fixture, 1, zero);
        set_offset(&mut fixture, 3, invalid);
        assert_eq!(boot_mac(&fixture), Ok(None));
    }

    #[test]
    fn damaged_nic_offsets_are_ignored() {
        let mut fixture = table(b"iBFT");
        let nic = append_nic(&mut fixture, 0, BLOCK_FLAG_VALID, mac(9));
        set_offset(&mut fixture, 0, 0xfffe);
        set_offset(&mut fixture, 1, 0);
        set_offset(&mut fixture, 3, nic);
        // A valid NIC after damaged/absent offsets still resolves.
        assert_eq!(boot_mac(&fixture), Ok(Some(mac(9))));

        let mut truncated = table(b"iBFT");
        let nic_offset = append_nic(&mut truncated, 0, BLOCK_FLAG_VALID, mac(1));
        set_offset(&mut truncated, 1, nic_offset);
        truncated.truncate(truncated.len() - 1);
        // The header still declares the longer length, so truncation is an error.
        assert_eq!(boot_mac(&truncated), Err(IbftError::TruncatedTable));
    }

    #[test]
    fn legacy_ibft_signature_is_accepted() {
        let mut fixture = table(b"IBFT");
        let nic = append_nic(&mut fixture, 0, BLOCK_FLAG_VALID, mac(5));
        set_offset(&mut fixture, 1, nic);
        assert_eq!(boot_mac(&fixture), Ok(Some(mac(5))));
    }

    #[test]
    fn malformed_headers_are_distinct_errors() {
        assert_eq!(boot_mac(&[]), Err(IbftError::TruncatedTable));
        assert_eq!(boot_mac(b"iBFT"), Err(IbftError::TruncatedTable));
        let mut wrong_signature = table(b"XBFT");
        assert_eq!(boot_mac(&wrong_signature), Err(IbftError::InvalidSignature));
        wrong_signature[..4].copy_from_slice(b"iBFT");
        wrong_signature[4..8].copy_from_slice(&47u32.to_le_bytes());
        assert_eq!(
            boot_mac(&wrong_signature),
            Err(IbftError::InvalidTableLength)
        );
        let mut damaged_control = table(b"iBFT");
        damaged_control[CONTROL_OFFSET] = 2;
        assert_eq!(
            boot_mac(&damaged_control),
            Err(IbftError::InvalidControlBlock)
        );
        let mut short_control = table(b"iBFT");
        short_control[CONTROL_OFFSET + 2..CONTROL_OFFSET + 4].copy_from_slice(&6u16.to_le_bytes());
        assert_eq!(
            boot_mac(&short_control),
            Err(IbftError::InvalidControlBlock)
        );
    }
}
