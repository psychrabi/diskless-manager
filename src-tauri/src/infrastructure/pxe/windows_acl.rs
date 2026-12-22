//! Windows permissions of files written to an offline NTFS volume.
//!
//! ntfs-3g gives every file it creates full access for Everyone, so anything
//! placed in an image must have its permissions set explicitly. ntfs-3g exposes
//! the raw self-relative security descriptor as an extended attribute.

use anyhow::{Context, Result};
use rustix::fs::{lgetxattr, lsetxattr, XattrFlags};
use rustix::io::Errno;
use std::path::Path;

const DESCRIPTOR: &str = "system.ntfs_acl";
/// Largest extended attribute Linux returns.
const MAX_DESCRIPTOR: usize = 64 * 1024;

const FULL_CONTROL: u32 = 0x001f_01ff;
const READ_AND_EXECUTE: u32 = 0x0012_00a9;
/// S-1-5-18, S-1-5-32-544 and S-1-5-32-545.
const SYSTEM: &[u32] = &[18];
const ADMINISTRATORS: &[u32] = &[32, 544];
const USERS: &[u32] = &[32, 545];

/// Give `target` the Windows permissions of `source`. Does nothing when the
/// files are not on an NTFS volume.
pub(super) fn copy_permissions(source: &Path, target: &Path) -> Result<()> {
    let mut descriptor = vec![0u8; MAX_DESCRIPTOR];
    let length = match lgetxattr(source, DESCRIPTOR, &mut descriptor[..]) {
        Ok(length) => length,
        Err(Errno::NODATA | Errno::OPNOTSUPP) => return Ok(()),
        Err(error) => return Err(error).context("failed to read Windows file permissions"),
    };
    set_descriptor(target, &descriptor[..length])
}

/// Allow only SYSTEM and administrators to change `path`; users may read and
/// run it. Directories pass the same permissions on to files Windows creates.
pub(super) fn protect(path: &Path) -> Result<()> {
    let directory = std::fs::symlink_metadata(path)?.is_dir();
    set_descriptor(path, &protected_descriptor(directory))
}

fn set_descriptor(path: &Path, descriptor: &[u8]) -> Result<()> {
    lsetxattr(path, DESCRIPTOR, descriptor, XattrFlags::empty())
        .with_context(|| format!("failed to set Windows permissions on {}", path.display()))
}

fn sid(authorities: &[u32]) -> Vec<u8> {
    // Revision 1 under the NT authority (5).
    let mut bytes = vec![1, authorities.len() as u8, 0, 0, 0, 0, 0, 5];
    for authority in authorities {
        bytes.extend(authority.to_le_bytes());
    }
    bytes
}

/// A self-relative security descriptor: header, access list, owner, group.
fn protected_descriptor(directory: bool) -> Vec<u8> {
    const HEADER: usize = 20;
    // Object and container inheritance.
    let inheritance = if directory { 3 } else { 0 };
    let mut entries = Vec::new();
    for (trustee, access) in [
        (SYSTEM, FULL_CONTROL),
        (ADMINISTRATORS, FULL_CONTROL),
        (USERS, READ_AND_EXECUTE),
    ] {
        let trustee = sid(trustee);
        entries.extend([0, inheritance]);
        entries.extend((8 + trustee.len() as u16).to_le_bytes());
        entries.extend(access.to_le_bytes());
        entries.extend(trustee);
    }
    let list_length = 8 + entries.len();
    let (owner, group) = (sid(ADMINISTRATORS), sid(SYSTEM));
    let owner_offset = HEADER + list_length;

    // Self-relative, with an access list that ignores inherited entries.
    let mut descriptor = vec![1, 0, 0x04, 0x90];
    for offset in [owner_offset, owner_offset + owner.len(), 0, HEADER] {
        descriptor.extend((offset as u32).to_le_bytes());
    }
    descriptor.extend([2, 0]);
    descriptor.extend((list_length as u16).to_le_bytes());
    descriptor.extend([3, 0, 0, 0]);
    descriptor.extend(entries);
    descriptor.extend(owner);
    descriptor.extend(group);
    descriptor
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Byte-for-byte what Windows stores for these three entries.
    #[test]
    fn only_system_and_administrators_may_write() {
        let expected: Vec<u8> = [
            "01000490 60000000 70000000 00000000 14000000",
            "02004c00 03000000",
            "00001400 ff011f00 01010000 00000005 12000000",
            "00001800 ff011f00 01020000 00000005 20000000 20020000",
            "00001800 a9001200 01020000 00000005 20000000 21020000",
            "01020000 00000005 20000000 20020000",
            "01010000 00000005 12000000",
        ]
        .concat()
        .replace(' ', "")
        .as_bytes()
        .chunks(2)
        .map(|hex| u8::from_str_radix(std::str::from_utf8(hex).unwrap(), 16).unwrap())
        .collect();
        assert_eq!(protected_descriptor(false), expected);

        let directory = protected_descriptor(true);
        let changed: Vec<_> = (0..expected.len())
            .filter(|&index| directory[index] != expected[index])
            .collect();
        assert_eq!(changed, [29, 49, 73], "only the inheritance flags differ");
    }

    #[test]
    fn files_outside_ntfs_have_nothing_to_copy() {
        let directory = tempfile::tempdir().unwrap();
        let (source, target) = (directory.path().join("a"), directory.path().join("b"));
        std::fs::write(&source, "a").unwrap();
        std::fs::write(&target, "b").unwrap();
        copy_permissions(&source, &target).unwrap();
        assert!(copy_permissions(&directory.path().join("missing"), &target).is_err());
    }
}
