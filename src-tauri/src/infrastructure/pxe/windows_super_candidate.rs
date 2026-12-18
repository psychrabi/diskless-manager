//! Read-only check that a detached Super-session candidate holds a cleanly
//! shut-down Windows installation before it is saved.
//!
//! The candidate's NTFS volumes are mounted read-only with `ntfs-3g`; nothing
//! on them is written. A volume whose unmount fails is left mounted and its
//! path is reported for manual recovery rather than cleaned up recursively.

use crate::infrastructure::image::ImageBackend;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Inspect a detached candidate without writing to its Windows volume.
pub(crate) fn verify_super_candidate(backend: &dyn ImageBackend, clone: &str) -> Result<()> {
    backend.settle_device_changes()?;
    anyhow::ensure!(
        inspect_windows_clone(backend, clone, verify_super_volume)?,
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

fn inspect_windows_clone(
    backend: &dyn ImageBackend,
    clone: &str,
    inspect: impl Fn(&Path) -> Result<bool>,
) -> Result<bool> {
    let probe = backend
        .probe_boot(clone)
        .with_context(|| format!("failed to inspect partitions of '{clone}'"))?;
    let mut partitions = probe
        .partitions
        .iter()
        .filter(|partition| {
            partition
                .filesystem
                .as_deref()
                .is_some_and(|filesystem| filesystem.eq_ignore_ascii_case("ntfs"))
        })
        .collect::<Vec<_>>();
    // Windows normally owns the largest NTFS volume; WinRE is tried as a
    // fallback only when the first candidate is not a Windows installation.
    partitions.sort_by_key(|partition| std::cmp::Reverse(partition.size));

    let mut mount_error: Option<anyhow::Error> = None;
    for partition in partitions {
        let mount = tempfile::TempDir::new().context("failed to create inspection mount point")?;
        let device = if partition.name.starts_with('/') {
            PathBuf::from(&partition.name)
        } else {
            Path::new("/dev").join(&partition.name)
        };
        if let Err(error) = mount_read_only(&device, mount.path()) {
            log::debug!(
                "could not mount Windows inspection partition '{}' read-only: {error:#}",
                device.display()
            );
            mount_error.get_or_insert(error);
            continue;
        }
        let inspection = if mount.path().join("Windows/System32").is_dir() {
            inspect(mount.path())
        } else {
            Ok(false)
        };
        let unmount = unmount_read_only(mount.path());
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
        Some(error) => Err(error
            .context("no NTFS volume of the selected Windows snapshot could be mounted read-only")),
        None => Ok(false),
    }
}

fn mount_read_only(device: &Path, mountpoint: &Path) -> Result<()> {
    let output = Command::new("ntfs-3g")
        .args(["-o", "ro,norecover,noatime,nodev,nosuid,noexec"])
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

fn unmount_read_only(mountpoint: &Path) -> Result<()> {
    let output = Command::new("umount")
        .arg(mountpoint)
        .output()
        .context("failed to execute umount")?;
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
