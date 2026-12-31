//! Add Diskless Client to a job-owned, offline Linux volume.
//!
//! Writes the same files as `diskless-client install` does on a running
//! computer. Callers own the volume: it must be an unassigned clone with no
//! iSCSI session or mount.

use super::windows_client_tools::{directory, replace};
use super::windows_super_candidate::{probe_volumes, with_volume};
use crate::core::image::BootProbe;
use crate::infrastructure::image::ImageBackend;
use anyhow::{bail, ensure, Context, Result};
use rustix::fs::XattrFlags;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const PROGRAM: &str = "diskless-client";
const UNIT: &str = "diskless-client.service";
const UNIT_TEXT: &str = include_str!("../../../../tools/diskless-client/diskless-client.service");
const CONFIG: &str = "diskless-client.json";
const FILESYSTEMS: [&str; 3] = ["ext4", "xfs", "btrfs"];
/// Where a volume can hold the root directory: Ubuntu and Fedora put it in a
/// Btrfs subvolume, which appears as a directory of the whole volume.
const ROOTS: [&str; 3] = [".", "@", "root"];

/// Where the server publishes the program, next to the Windows tools.
pub fn program_path(boot_root: &Path) -> PathBuf {
    boot_root.join("tools/diskless-client").join(PROGRAM)
}

/// The published program, checked before any image is cloned.
pub fn locate(boot_root: &Path) -> Result<PathBuf> {
    let path = program_path(boot_root);
    ensure!(
        fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()),
        "Diskless Client is not published on this server; copy it to {}",
        path.display()
    );
    Ok(path)
}

/// Mount the clone's root volume, add Diskless Client, and unmount it again.
pub fn install(
    backend: &dyn ImageBackend,
    clone: &str,
    program: &Path,
    server_url: &str,
) -> Result<()> {
    backend.settle_device_changes(&[clone])?;
    install_on(&probe_volumes(backend, clone)?, program, server_url)?;
    backend.settle_device_changes(&[clone])?;
    backend.validate_unmounted(clone)
}

fn install_on(volumes: &BootProbe, program: &Path, server_url: &str) -> Result<()> {
    let found = with_volume(volumes, &FILESYSTEMS, mount, |volume| {
        match system_root(volume)? {
            Some(root) => install_into(&root, program, server_url).map(|()| true),
            None => Ok(false),
        }
    })?;
    ensure!(
        found,
        "no Linux installation with systemd was found in the image; encrypted and LVM disks are not supported"
    );
    Ok(())
}

fn mount(device: &Path, filesystem: &str, mountpoint: &Path) -> Result<()> {
    // A clone has the same identifier as its source, which XFS refuses to
    // mount twice.
    let options = match filesystem {
        "xfs" => "rw,noatime,nodev,nosuid,noexec,nouuid",
        _ => "rw,noatime,nodev,nosuid,noexec",
    };
    let output = Command::new("mount")
        .args(["-t", filesystem, "-o", options])
        .arg(device)
        .arg(mountpoint)
        .output()
        .context("failed to execute mount")?;
    if !output.status.success() {
        bail!(
            "could not mount '{}': {}",
            device.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn system_root(volume: &Path) -> Result<Option<PathBuf>> {
    let volume = volume.canonicalize()?;
    for candidate in ROOTS {
        let root = volume.join(candidate);
        let is_root = ["etc/systemd/system", "usr/lib/systemd/system"]
            .iter()
            .all(|directory| root.join(directory).is_dir());
        if is_root {
            let root = root.canonicalize()?;
            ensure!(
                root.starts_with(&volume),
                "the image's root directory points outside the volume"
            );
            return Ok(Some(root));
        }
    }
    Ok(None)
}

fn install_into(root: &Path, program: &Path, server_url: &str) -> Result<()> {
    let staging = tempfile::tempdir().context("failed to create a staging directory")?;
    let staged = |name: &str, text: String| -> Result<PathBuf> {
        let path = staging.path().join(name);
        fs::write(&path, text)?;
        Ok(path)
    };
    let unit = staged(UNIT, UNIT_TEXT.into())?;
    let config = staged(
        CONFIG,
        serde_json::json!({ "server_url": server_url }).to_string(),
    )?;
    // The service is enabled last, when everything it needs is in place. Each
    // file takes the SELinux label of a file of its kind.
    for (source, folder, mode, like) in [
        (program, "usr/local/bin", 0o755, "usr/bin/ls"),
        (&config, "etc", 0o644, "etc/profile"),
        (
            &unit,
            "etc/systemd/system",
            0o644,
            "usr/lib/systemd/system/multi-user.target",
        ),
    ] {
        let target = replace(source, &directory(root, folder)?)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(mode))?;
        copy_label(&root.join(like), &target)?;
    }
    let link = directory(root, "etc/systemd/system/multi-user.target.wants")?.join(UNIT);
    match fs::remove_file(&link) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).context("failed to replace the service link")
        }
        _ => {}
    }
    std::os::unix::fs::symlink(format!("/etc/systemd/system/{UNIT}"), &link)
        .context("failed to enable the service in the image")?;
    copy_label(
        &root.join("usr/lib/systemd/system/multi-user.target"),
        &link,
    )
}

/// Give `target` the SELinux label of `like`. Images without labels, such as
/// Ubuntu's, need none.
fn copy_label(like: &Path, target: &Path) -> Result<()> {
    const LABEL: &str = "security.selinux";
    let mut label = [0u8; 512];
    let Ok(length) = rustix::fs::lgetxattr(like, LABEL, &mut label) else {
        return Ok(());
    };
    rustix::fs::lsetxattr(target, LABEL, &label[..length], XattrFlags::empty())
        .with_context(|| format!("failed to label '{}'", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = "http://192.0.2.1:4237";

    fn system(root: &Path) {
        for directory in ["etc/systemd/system", "usr/lib/systemd/system"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
    }

    fn program(directory: &Path) -> PathBuf {
        let path = directory.join(PROGRAM);
        fs::write(&path, "program").unwrap();
        path
    }

    #[test]
    fn the_service_is_installed_enabled_and_can_be_updated() {
        let (tools, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        system(root.path());
        let root = system_root(root.path()).unwrap().unwrap();
        let program = program(tools.path());
        install_into(&root, &program, "http://192.0.2.9:4237").unwrap();
        fs::write(&program, "newer").unwrap();
        install_into(&root, &program, SERVER).unwrap();

        let installed = root.join("usr/local/bin/diskless-client");
        assert_eq!(fs::read_to_string(&installed).unwrap(), "newer");
        let mode = fs::metadata(&installed).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        let config: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("etc/diskless-client.json")).unwrap())
                .unwrap();
        assert_eq!(config["server_url"], SERVER);
        let unit = fs::read_to_string(root.join("etc/systemd/system").join(UNIT)).unwrap();
        assert!(unit.contains("ExecStart=/usr/local/bin/diskless-client run"));
        assert_eq!(
            fs::read_link(
                root.join("etc/systemd/system/multi-user.target.wants")
                    .join(UNIT)
            )
            .unwrap(),
            Path::new("/etc/systemd/system/diskless-client.service")
        );
    }

    #[test]
    fn the_root_directory_is_found_in_a_subvolume() {
        let volume = tempfile::tempdir().unwrap();
        // Root's home directory on an ordinary volume is not a system.
        fs::create_dir(volume.path().join("root")).unwrap();
        assert_eq!(system_root(volume.path()).unwrap(), None);
        system(&volume.path().join("@"));
        let expected = volume.path().canonicalize().unwrap().join("@");
        assert_eq!(system_root(volume.path()).unwrap(), Some(expected));
    }

    #[test]
    fn links_out_of_the_volume_are_refused() {
        let (tools, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let volume = tempfile::tempdir().unwrap();
        system(volume.path());
        let root = system_root(volume.path()).unwrap().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("usr/local")).unwrap();
        assert!(install_into(&root, &program(tools.path()), SERVER).is_err());
        assert_eq!(
            fs::read_dir(outside.path().join("bin")).map_or(0, Iterator::count),
            0
        );

        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), elsewhere.path().join("@")).unwrap();
        system(outside.path());
        assert!(system_root(elsewhere.path()).is_err());
    }

    /// Opt-in: real mounts of small file systems the test creates in files.
    #[test]
    #[ignore = "needs root, loop devices and mkfs for ext4, XFS and Btrfs"]
    fn every_supported_file_system_is_serviced_and_unmounted() {
        let directory = tempfile::tempdir().unwrap();
        let program = program(directory.path());
        let run = |command: &str, arguments: &[&str]| {
            let output = Command::new(command).args(arguments).output().unwrap();
            assert!(output.status.success(), "{command}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        for (filesystem, subvolume) in [("ext4", ""), ("xfs", ""), ("btrfs", "@")] {
            let mountpoint = tempfile::tempdir().unwrap();
            let mounted = mountpoint.path();
            // The data volume is larger, so it is tried and declined first.
            let volumes = [("root", 400u64), ("data", 500)].map(|(name, megabytes)| {
                let file = directory.path().join(format!("{filesystem}-{name}"));
                let size = megabytes << 20;
                fs::File::create(&file).unwrap().set_len(size).unwrap();
                let file = file.to_str().unwrap();
                run(&format!("mkfs.{filesystem}"), &[file]);
                crate::core::image::BootPartition {
                    name: run("losetup", &["--find", "--show", file]),
                    size,
                    filesystem: Some(filesystem.into()),
                    ..Default::default()
                }
            });
            let device = Path::new(&volumes[0].name).to_owned();
            mount(&device, filesystem, mounted).unwrap();
            system(&mounted.join(subvolume));
            run("umount", &[mounted.to_str().unwrap()]);

            let probe = |partitions: &[_]| BootProbe {
                partitions: partitions.to_vec(),
                ..Default::default()
            };
            install_on(&probe(&volumes), &program, SERVER).unwrap();
            let mounts = fs::read_to_string("/proc/mounts").unwrap();
            assert!(!volumes.iter().any(|volume| mounts.contains(&volume.name)));

            mount(&device, filesystem, mounted).unwrap();
            let link = mounted
                .join(subvolume)
                .join("etc/systemd/system/multi-user.target.wants")
                .join(UNIT);
            assert!(fs::symlink_metadata(link).is_ok(), "{filesystem}");
            run("umount", &[mounted.to_str().unwrap()]);
            assert!(install_on(&probe(&volumes[1..]), &program, SERVER).is_err());
            for volume in volumes {
                run("losetup", &["--detach", &volume.name]);
            }
        }
    }

    #[test]
    fn an_unpublished_program_is_reported() {
        let root = tempfile::tempdir().unwrap();
        let error = locate(root.path()).unwrap_err().to_string();
        assert!(error.contains("not published"), "{error}");
    }
}
