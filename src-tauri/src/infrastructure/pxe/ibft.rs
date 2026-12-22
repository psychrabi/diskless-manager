//! Minimal iSCSI Boot Firmware Table (iBFT) reader.
//!
//! The layout follows the iBFT 1.01 specification as published with ACPI 3.0b:
//! a 36-byte ACPI table header, 12 reserved bytes, then a control block at byte
//! 48. The control block is a 6-byte common block header, a 16-bit extensions
//! count, and a list of 16-bit offsets from the table start. NIC block type 3 is
//! 102 bytes long; its 6-byte MAC address sits at byte 90 after the IPv6
//! address, gateway, DNS, DHCP and VLAN fields, and its host-name reference
//! follows at byte 98.
//!
//! Firmware occasionally spells the signature `IBFT` (the ACPI name) instead
//! of `iBFT` (the original specification and iPXE spelling), so both are
//! accepted. Every read is explicitly bounds checked; malformed offsets are
//! ignored, while a damaged control block or conflicting boot selections are
//! reported as errors.

use core::fmt;

const ACPI_HEADER_LEN: usize = 36;
const IBFT_RESERVED_LEN: usize = 12;
const CONTROL_OFFSET: usize = ACPI_HEADER_LEN + IBFT_RESERVED_LEN;
const BLOCK_HEADER_LEN: usize = 6;
const CONTROL_FIXED_LEN: usize = BLOCK_HEADER_LEN + 2;
const NIC_BLOCK_LEN: usize = 102;
const NIC_IP_OFFSET: usize = 6;
const NIC_PREFIX_OFFSET: usize = 22;
const NIC_GATEWAY_OFFSET: usize = 24;
const NIC_DNS_OFFSETS: [usize; 2] = [40, 56];
const NIC_MAC_OFFSET: usize = 90;
const NIC_HOSTNAME_OFFSET: usize = 98;
const TARGET_BLOCK_LEN: usize = 54;
const TARGET_NAME_OFFSET: usize = 34;

const BLOCK_TYPE_CONTROL: u8 = 1;
const BLOCK_TYPE_NIC: u8 = 3;
const BLOCK_TYPE_TARGET: u8 = 4;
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

/// The firmware's configuration of the boot NIC. Absent or non-IPv4 addresses
/// are `None`; the host name is empty when firmware supplied none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootNic<'a> {
    pub mac: [u8; 6],
    pub ip: Option<[u8; 4]>,
    pub prefix: u8,
    pub gateway: Option<[u8; 4]>,
    pub dns: [Option<[u8; 4]>; 2],
    pub hostname: &'a [u8],
}

/// Validate the table header; return the declared table and its control
/// block's list of 16-bit structure offsets.
fn structure_offsets(table: &[u8]) -> Result<(&[u8], &[u8]), IbftError> {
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
    let (control, start) = block_at(table, CONTROL_OFFSET).ok_or(IbftError::InvalidControlBlock)?;
    if control.kind != BLOCK_TYPE_CONTROL || usize::from(control.length) < CONTROL_FIXED_LEN {
        return Err(IbftError::InvalidControlBlock);
    }
    Ok((
        table,
        &table[start + CONTROL_FIXED_LEN..start + usize::from(control.length)],
    ))
}

/// Valid structures of one kind that are at least `minimum` bytes long.
fn blocks<'a>(
    table: &'a [u8],
    offsets: &'a [u8],
    kind: u8,
    minimum: usize,
) -> impl Iterator<Item = (BlockHeader, usize)> + 'a {
    (0..offsets.len() / 2)
        .map(|index| u16::from_le_bytes([offsets[index * 2], offsets[index * 2 + 1]]))
        .map(usize::from)
        .filter(|offset| *offset != 0)
        .filter_map(move |offset| block_at(table, offset))
        .filter(move |(header, _)| {
            header.kind == kind
                && usize::from(header.length) >= minimum
                && header.flags & BLOCK_FLAG_VALID != 0
        })
}

/// An IPv4-mapped address field, or `None` when it is unset or IPv6.
fn ipv4_at(table: &[u8], offset: usize) -> Option<[u8; 4]> {
    let field = table.get(offset..offset + 16)?;
    let address = [field[12], field[13], field[14], field[15]];
    (field[..10] == [0; 10] && field[10..12] == [0xff; 2] && address != [0; 4]).then_some(address)
}

/// A length and offset string reference; damaged references read as empty.
fn string_at(table: &[u8], position: usize) -> &[u8] {
    let word = |at: usize| usize::from(u16::from_le_bytes([table[at], table[at + 1]]));
    let (length, offset) = (word(position), word(position + 2));
    table.get(offset..offset + length).unwrap_or_default()
}

/// Return the unique boot NIC and its firmware configuration, if one is known.
///
/// A boot-selected NIC wins even when other valid NIC blocks are present. When
/// no block carries the boot-selected flag, exactly one distinct valid non-zero
/// MAC must be present. Duplicate entries for the same MAC count as one NIC.
pub fn boot_nic(table: &[u8]) -> Result<Option<BootNic<'_>>, IbftError> {
    let (table, offsets) = structure_offsets(table)?;
    let mut selected: Option<BootNic<'_>> = None;
    let mut only: Option<BootNic<'_>> = None;
    let mut ambiguous = false;
    for (header, start) in blocks(table, offsets, BLOCK_TYPE_NIC, NIC_BLOCK_LEN) {
        let mut mac = [0; 6];
        mac.copy_from_slice(&table[start + NIC_MAC_OFFSET..start + NIC_MAC_OFFSET + 6]);
        if mac == [0; 6] {
            continue;
        }
        let nic = BootNic {
            mac,
            ip: ipv4_at(table, start + NIC_IP_OFFSET),
            prefix: table[start + NIC_PREFIX_OFFSET],
            gateway: ipv4_at(table, start + NIC_GATEWAY_OFFSET),
            dns: NIC_DNS_OFFSETS.map(|offset| ipv4_at(table, start + offset)),
            hostname: string_at(table, start + NIC_HOSTNAME_OFFSET),
        };
        if header.flags & BLOCK_FLAG_BOOT_SELECTED != 0 {
            match selected {
                Some(existing) if existing.mac != mac => {
                    return Err(IbftError::MultipleSelectedBootNics);
                }
                _ => selected = Some(nic),
            }
        }
        match only {
            Some(existing) => ambiguous |= existing.mac != mac,
            None => only = Some(nic),
        }
    }
    match (selected, ambiguous) {
        (Some(nic), _) => Ok(Some(nic)),
        (None, true) => Err(IbftError::AmbiguousBootNics),
        (None, false) => Ok(only),
    }
}

/// The unique boot NIC's MAC address, if one is known.
#[allow(dead_code)] // Used by the WinPE helper, not by every includer.
pub fn boot_mac(table: &[u8]) -> Result<Option<[u8; 6]>, IbftError> {
    Ok(boot_nic(table)?.map(|nic| nic.mac))
}

/// The iSCSI target name firmware booted from. `None` when no single target is
/// boot-selected or the name is not text.
#[allow(dead_code)] // Used by the Windows reporter, not by every includer.
pub fn boot_target(table: &[u8]) -> Result<Option<&str>, IbftError> {
    let (table, offsets) = structure_offsets(table)?;
    let mut names = blocks(table, offsets, BLOCK_TYPE_TARGET, TARGET_BLOCK_LEN)
        .filter(|(header, _)| header.flags & BLOCK_FLAG_BOOT_SELECTED != 0)
        .filter_map(|(_, start)| {
            core::str::from_utf8(string_at(table, start + TARGET_NAME_OFFSET)).ok()
        })
        .filter(|name| !name.is_empty());
    let name = names.next();
    Ok(name.filter(|name| names.all(|other| other == *name)))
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

    fn append(table: &mut Vec<u8>, bytes: &[u8]) -> u16 {
        let offset = table.len() as u16;
        table.extend_from_slice(bytes);
        let length = table.len() as u32;
        table[4..8].copy_from_slice(&length.to_le_bytes());
        offset
    }

    fn mapped(address: [u8; 4]) -> [u8; 16] {
        let mut field = [0; 16];
        field[10..12].fill(0xff);
        field[12..].copy_from_slice(&address);
        field
    }

    #[test]
    fn firmware_network_settings_and_target_are_read() {
        let mut fixture = table(b"iBFT");
        let nic = usize::from(append_nic(&mut fixture, 0, 3, mac(1)));
        set_offset(&mut fixture, 1, nic as u16);
        let name = append(&mut fixture, b"PC001\0");
        let ip = nic + NIC_IP_OFFSET;
        fixture[ip..ip + 16].copy_from_slice(&mapped([192, 0, 2, 10]));
        fixture[nic + NIC_PREFIX_OFFSET] = 24;
        // An unset gateway is written as the mapped zero address.
        let gateway = nic + NIC_GATEWAY_OFFSET;
        fixture[gateway..gateway + 16].copy_from_slice(&mapped([0; 4]));
        let dns = nic + NIC_DNS_OFFSETS[0];
        fixture[dns..dns + 16].copy_from_slice(&mapped([192, 0, 2, 53]));
        let host = nic + NIC_HOSTNAME_OFFSET;
        fixture[host..host + 2].copy_from_slice(&5u16.to_le_bytes());
        fixture[host + 2..host + 4].copy_from_slice(&name.to_le_bytes());

        let iqn = b"iqn.2026-01.test:client.pc001";
        let iqn_offset = append(&mut fixture, iqn);
        let mut target = [0; TARGET_BLOCK_LEN];
        target[0] = BLOCK_TYPE_TARGET;
        target[2] = TARGET_BLOCK_LEN as u8;
        target[5] = 3;
        target[TARGET_NAME_OFFSET] = iqn.len() as u8;
        target[TARGET_NAME_OFFSET + 2..TARGET_NAME_OFFSET + 4]
            .copy_from_slice(&iqn_offset.to_le_bytes());
        let target = append(&mut fixture, &target);
        set_offset(&mut fixture, 2, target);

        let parsed = boot_nic(&fixture).unwrap().unwrap();
        assert_eq!(parsed.ip, Some([192, 0, 2, 10]));
        assert_eq!(parsed.prefix, 24);
        assert_eq!(parsed.gateway, None);
        assert_eq!(parsed.dns, [Some([192, 0, 2, 53]), None]);
        assert_eq!(parsed.hostname, b"PC001");
        assert_eq!(
            boot_target(&fixture),
            Ok(Some("iqn.2026-01.test:client.pc001"))
        );

        // A string reference past the table is ignored, not read.
        fixture[host + 2..host + 4].copy_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(boot_nic(&fixture).unwrap().unwrap().hostname, b"");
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
