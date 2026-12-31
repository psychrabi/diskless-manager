//! Private `ntfs-3g` mounts of a detached clone's Windows volume, and the
//! read-only check that a Super-session candidate holds a cleanly shut-down
//! installation before it is saved.
//!
//! Only [`VolumeAccess::ReadWrite`] callers can write to a volume, and they must
//! set the Windows permissions of files they create. A volume whose unmount
//! fails is left mounted and its path is reported for manual recovery rather
//! than cleaned up recursively.

use crate::core::image::BootProbe;
use crate::infrastructure::image::ImageBackend;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Inspect a detached candidate without writing to its Windows volume.
pub(crate) fn verify_super_candidate(backend: &dyn ImageBackend, clone: &str) -> Result<()> {
    backend.settle_device_changes(&[clone])?;
    anyhow::ensure!(
        with_windows_volume(backend, clone, VolumeAccess::ReadOnly, verify_super_volume)?,
        "no Windows installation was found on the candidate"
    );
    Ok(())
}

fn verify_super_volume(root: &Path) -> Result<bool> {
    use super::windows_volume_safety::{checked_system_hive, hive_dirty};
    let hive = checked_system_hive(&root.canonicalize()?)?;
    anyhow::ensure!(
        !hive_dirty(&hive)?,
        "Windows SYSTEM hive is dirty; shut down Windows fully before saving"
    );
    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VolumeAccess {
    ReadOnly,
    ReadWrite,
}

impl VolumeAccess {
    /// `norecover` refuses a volume Windows did not close cleanly instead of
    /// discarding its journal.
    fn mount_options(self) -> &'static str {
        match self {
            Self::ReadOnly => "ro,norecover,noatime,nodev,nosuid,noexec",
            Self::ReadWrite => "rw,norecover,noatime,nodev,nosuid,noexec",
        }
    }
}

/// Mount the clone's Windows volume privately and run `inspect` on it. Returns
/// false when no volume holds Windows or `inspect` declined the one that does.
pub(crate) fn with_windows_volume(
    backend: &dyn ImageBackend,
    clone: &str,
    access: VolumeAccess,
    inspect: impl Fn(&Path) -> Result<bool>,
) -> Result<bool> {
    // Windows normally owns the largest NTFS volume; WinRE is tried as a
    // fallback only when the first candidate is not a Windows installation.
    with_volume(
        &probe_volumes(backend, clone)?,
        &["ntfs"],
        |device, _, mountpoint| mount_volume(device, mountpoint, access),
        |root| Ok(root.join("Windows/System32").is_dir() && inspect(root)?),
    )
}

pub(crate) fn probe_volumes(backend: &dyn ImageBackend, clone: &str) -> Result<BootProbe> {
    backend
        .probe_boot(clone)
        .with_context(|| format!("failed to inspect partitions of '{clone}'"))
}

/// Mount the probed volumes with one of `filesystems` privately, largest
/// first, until `inspect` accepts one. Returns false when it declined them all.
/// `mount_device` gets the device, its filesystem and the mount point.
pub(crate) fn with_volume(
    probe: &BootProbe,
    filesystems: &[&str],
    mount_device: impl Fn(&Path, &str, &Path) -> Result<()>,
    inspect: impl Fn(&Path) -> Result<bool>,
) -> Result<bool> {
    let mut partitions = probe
        .partitions
        .iter()
        .filter_map(|partition| {
            let found = partition.filesystem.as_deref()?;
            let known = filesystems
                .iter()
                .find(|known| known.eq_ignore_ascii_case(found))?;
            Some((*known, partition))
        })
        .collect::<Vec<_>>();
    partitions.sort_by_key(|(_, partition)| std::cmp::Reverse(partition.size));

    let mut mount_error: Option<anyhow::Error> = None;
    for (filesystem, partition) in partitions {
        let mount = tempfile::TempDir::new().context("failed to create inspection mount point")?;
        let device = if partition.name.starts_with('/') {
            PathBuf::from(&partition.name)
        } else {
            Path::new("/dev").join(&partition.name)
        };
        if let Err(error) = mount_device(&device, filesystem, mount.path()) {
            log::debug!(
                "could not mount inspection partition '{}': {error:#}",
                device.display()
            );
            mount_error.get_or_insert(error);
            continue;
        }
        let inspection = inspect(mount.path());
        let unmount = unmount_volume(mount.path());
        let unmount = if let Err(error) = unmount {
            // Do not let TempDir recursively clean a still-mounted volume.
            // Retain the path alongside the clone for manual recovery.
            let retained_mount = mount.keep();
            Err(error.context(format!(
                "inspection mount retained at '{}' for recovery",
                retained_mount.display()
            )))
        } else {
            Ok(())
        };
        match (inspection, unmount) {
            (Ok(true), Ok(())) => return Ok(true),
            (Ok(false), Ok(())) => continue,
            (Err(error), Ok(())) => return Err(error),
            (Ok(_), Err(error)) => return Err(error),
            (Err(error), Err(unmount_error)) => {
                return Err(error.context(format!(
                    "additionally failed to unmount the inspection volume: {unmount_error:#}"
                )))
            }
        }
    }
    match mount_error {
        Some(error) => Err(error.context("a volume of the selected snapshot could not be mounted")),
        None => Ok(false),
    }
}

fn mount_volume(device: &Path, mountpoint: &Path, access: VolumeAccess) -> Result<()> {
    let output = Command::new("ntfs-3g")
        .args(["-o", access.mount_options()])
        .arg(device)
        .arg(mountpoint)
        .output()
        .context("failed to execute ntfs-3g")?;
    if !output.status.success() {
        bail!(
            "ntfs-3g could not mount '{}': {}",
            device.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Unmount, waiting briefly for device probes that still hold a fresh mount.
fn unmount_volume(mountpoint: &Path) -> Result<()> {
    const ATTEMPTS: u32 = 5;
    let unmount = || {
        Command::new("umount")
            .arg(mountpoint)
            .output()
            .context("failed to execute umount")
    };
    let mut output = unmount()?;
    for _ in 1..ATTEMPTS {
        if output.status.success() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        output = unmount()?;
    }
    if output.status.success() {
        return Ok(());
    }
    bail!(
        "could not unmount '{}': {}",
        mountpoint.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn super_volume_requires_a_clean_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("Windows/System32/config");
        fs::create_dir_all(&config).unwrap();
        let write_hive = |sequence: u32| {
            let mut header = [0; 512];
            header[..4].copy_from_slice(b"regf");
            let words = [(4, 2u32), (8, sequence), (0x14, 1), (0x18, 5), (0x20, 1)];
            for (offset, word) in words {
                header[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
            }
            let checksum = words
                .iter()
                .fold(u32::from_le_bytes(*b"regf"), |sum, (_, word)| sum ^ word);
            header[0x1fc..].copy_from_slice(&checksum.to_le_bytes());
            fs::write(config.join("SYSTEM"), header).unwrap();
        };

        write_hive(2);
        assert!(verify_super_volume(root.path()).unwrap());
        write_hive(3);
        assert!(verify_super_volume(root.path())
            .unwrap_err()
            .to_string()
            .contains("hive is dirty"));
        write_hive(2);
        fs::write(root.path().join("hiberfil.sys"), b"hibr").unwrap();
        assert!(verify_super_volume(root.path())
            .unwrap_err()
            .to_string()
            .contains("Windows is hibernated"));
    }
}
