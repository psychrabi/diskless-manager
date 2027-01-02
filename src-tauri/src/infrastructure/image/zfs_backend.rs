use anyhow::{bail, Context, Result};

use std::{collections::HashMap, path::Path};

use super::backend::{ImageBackend, ImageBackendInfo};

use crate::{
    config::get_zpool_name,
    core::image::{BootPartition, BootProbe, ImageFormat},
    infrastructure::{
        nvmeof::remove_exports_for_block_device,
        zfs::{
            ZfsCloneOperations, ZfsCommand, ZfsDatasetOperations, ZfsSnapshotOperations,
            ZfsVolumeOperations,
        },
    },
};

/// Block size of new image volumes, inherited by every client clone. It matches
/// the OpenZFS default: a 4 KiB client write rewrites one whole block, so the
/// earlier 128K multiplied small random writes by 32. Existing volumes keep theirs.
const IMAGE_BLOCK_SIZE: &str = "16K";

#[derive(Clone)]
pub struct ZfsImageBackend {
    config: crate::config::RuntimeConfig,
    command: ZfsCommand,
    datasets: ZfsDatasetOperations,
    volumes: ZfsVolumeOperations,
    snapshots: ZfsSnapshotOperations,
    clones: ZfsCloneOperations,
}

impl ZfsImageBackend {
    fn validate_mountpoints(dataset: &str, mountpoints: &str) -> Result<()> {
        if let Some(mountpoint) = mountpoints.lines().find(|line| !line.trim().is_empty()) {
            bail!(
                "Master volume '{dataset}' is mounted on the server at '{}'. \
                 Unmount its filesystems and exit any installation chroot before enabling Super mode.",
                mountpoint.trim()
            );
        }
        Ok(())
    }

    pub fn new() -> Self {
        Self::with_config(crate::config::RuntimeConfig::default())
    }

    pub fn with_config(config: crate::config::RuntimeConfig) -> Self {
        let command = ZfsCommand::new();

        Self {
            config,
            command,

            datasets: ZfsDatasetOperations::new(command),

            volumes: ZfsVolumeOperations::new(command),

            snapshots: ZfsSnapshotOperations::new(command),

            clones: ZfsCloneOperations::new(command),
        }
    }

    fn parse_size(value: &str) -> Result<u64> {
        let value = value.trim();

        if value.is_empty() || value == "-" {
            return Ok(0);
        }

        if let Ok(bytes) = value.parse::<u64>() {
            return Ok(bytes);
        }

        let mut number = String::new();

        let mut suffix = String::new();

        for character in value.chars() {
            if character.is_ascii_digit() || character == '.' {
                number.push(character);
            } else if !character.is_whitespace() {
                suffix.push(character);
            }
        }

        let number: f64 = number.parse()?;

        let multiplier = match suffix.to_ascii_lowercase().as_str() {
            "b" => 1_f64,
            "k" | "kb" => 1024_f64,

            "m" | "mb" => 1024_f64.powi(2),

            "g" | "gb" => 1024_f64.powi(3),

            "t" | "tb" => 1024_f64.powi(4),

            "p" | "pb" => 1024_f64.powi(5),

            _ => {
                bail!("unsupported ZFS size '{}'", value)
            }
        };

        Ok((number * multiplier) as u64)
    }

    fn collect_partitions(node: &serde_json::Value, partitions: &mut Vec<BootPartition>) {
        if node.get("type").and_then(serde_json::Value::as_str) == Some("part") {
            let text = |key: &str| {
                node.get(key)
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            };
            partitions.push(BootPartition {
                name: text("name").unwrap_or_default(),
                size: node
                    .get("size")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                filesystem: text("fstype"),
                part_type: text("parttypename"),
                part_flags: text("partflags"),
            });
        }

        if let Some(children) = node.get("children").and_then(serde_json::Value::as_array) {
            for child in children {
                Self::collect_partitions(child, partitions);
            }
        }
    }

    fn parse_lsblk_partitions(output: &str) -> Result<Vec<BootPartition>> {
        let document: serde_json::Value =
            serde_json::from_str(output).context("failed to parse lsblk output")?;
        let mut partitions = Vec::new();
        if let Some(devices) = document
            .get("blockdevices")
            .and_then(serde_json::Value::as_array)
        {
            for device in devices {
                Self::collect_partitions(device, &mut partitions);
            }
        }
        Ok(partitions)
    }

    fn import_to_volume(
        &self,
        source: &Path,
        format: ImageFormat,
        destination: &str,
        size_bytes: u64,
        image_id: Option<&str>,
    ) -> Result<()> {
        use crate::infrastructure::image::conversion::{ImageConversionBackend, QemuImgBackend};

        let size_gb = size_bytes.div_ceil(1024 * 1024 * 1024).max(1);
        if let Some(image_id) = image_id {
            // Set ownership as part of ZVOL creation so a crash cannot leave
            // a partially written volume without a recoverable identity.
            self.command.execute([
                "zfs",
                "create",
                "-s",
                "-V",
                &format!("{size_gb}G"),
                "-o",
                &format!("volblocksize={IMAGE_BLOCK_SIZE}"),
                "-o",
                &format!("org.diskless:import-id={image_id}"),
                destination,
            ])?;
        } else {
            self.create_volume(destination, size_gb)?;
        }
        let device = format!("/dev/zvol/{destination}");
        let result = self.settle_device_changes(&[destination]).and_then(|()| {
            if format != ImageFormat::Raw {
                return QemuImgBackend::new().convert_to_raw(source, format, Path::new(&device));
            }
            let source = source.to_str().context("source path is not valid UTF-8")?;
            let output = std::process::Command::new("dd")
                .args([
                    &format!("if={source}"),
                    &format!("of={device}"),
                    "bs=16M",
                    "conv=fdatasync",
                    "status=progress",
                ])
                .output()
                .context("failed to execute dd")?;
            anyhow::ensure!(
                output.status.success(),
                "failed to import raw image: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            Ok(())
        });
        match result {
            Ok(()) => Ok(()),
            Err(error) => self.cleanup_failed_import(destination, error),
        }
    }

    fn cleanup_failed_import(&self, destination: &str, error: anyhow::Error) -> Result<()> {
        match self.destroy(destination) {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(error.context(format!(
                "cleanup of partial image '{destination}' failed: {cleanup_error:#}"
            ))),
        }
    }
}

impl Default for ZfsImageBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageBackend for ZfsImageBackend {
    fn validate_unmounted(&self, name: &str) -> Result<()> {
        let device = format!("/dev/zvol/{name}");
        // A client writeback disk can be a raw file inside a mounted dataset
        // instead of a ZVOL. Without a device node there is nothing the server
        // can mount, and `lsblk` would fail on the missing path and turn a
        // successful assignment into a bogus "must be unmounted" error.
        if !Path::new(&device).exists() {
            return Ok(());
        }
        // Include descendants: a mounted partition or device-mapper alias also holds the ZVOL.
        let mountpoints = crate::infrastructure::command::run_command_output_no_sudo([
            "lsblk",
            "--noheadings",
            "--raw",
            "--output",
            "MOUNTPOINTS",
            "--",
            &device,
        ])
        .map_err(anyhow::Error::from)
        .context("failed to inspect master volume mounts")?;
        Self::validate_mountpoints(name, &mountpoints)
    }

    fn settle_device_changes(&self, volumes: &[&str]) -> Result<()> {
        // Normally the whole event queue empties at once. When unrelated
        // events keep it busy, only the named volumes decide the result.
        if let Err(error) = crate::infrastructure::command::run_command_output_no_sudo([
            "udevadm",
            "settle",
            "--timeout=1",
        ]) {
            tracing::debug!(%error, ?volumes, "device event queue is busy");
        }
        super::device_links::wait_for_volumes(volumes, |volume| {
            Ok(self
                .volumes
                .info(volume)?
                .is_some_and(|info| info.volsize.is_some()))
        })
        .context("failed to settle ZVOL device changes")
    }

    fn clone_origin(&self, name: &str) -> Result<Option<String>> {
        self.command.get_property("origin", name)
    }
    fn clone_origins(&self) -> Result<HashMap<String, String>> {
        let output =
            self.command
                .execute_output(["zfs", "list", "-H", "-t", "all", "-o", "name,origin"])?;
        parse_clone_origins(&output)
    }

    fn exists(&self, name: &str) -> Result<bool> {
        Ok(self.check_presence(&[name.to_owned()])?[0])
    }

    fn check_presence(&self, names: &[String]) -> Result<Vec<bool>> {
        let output = self
            .command
            .execute_output(["zfs", "list", "-H", "-t", "all", "-o", "name"])?;
        let existing: std::collections::HashSet<&str> = output.lines().collect();
        Ok(names
            .iter()
            .map(|name| existing.contains(name.as_str()))
            .collect())
    }

    fn volume_guid(&self, name: &str) -> Result<String> {
        self.command
            .get_property("guid", name)?
            .context("volume GUID is unavailable")
    }

    fn flush(&self, name: &str) -> Result<()> {
        let pool = name.split('/').next().unwrap_or(name);
        self.command.execute(["zpool", "sync", pool])
    }

    fn written(&self, name: &str) -> Result<u64> {
        self.command.written(name)
    }

    fn has_snapshots(&self, name: &str) -> Result<bool> {
        let snapshots = self.command.execute_output([
            "zfs", "list", "-H", "-d", "1", "-t", "snapshot", "-o", "name", name,
        ])?;
        Ok(!snapshots.trim().is_empty())
    }

    fn create_volume(&self, name: &str, size_gb: u64) -> Result<()> {
        self.volumes
            .create(name, &format!("{}G", size_gb), IMAGE_BLOCK_SIZE)
            .context("failed to create image ZVOL")
    }

    fn destroy(&self, name: &str) -> Result<()> {
        let block_device = format!("/dev/zvol/{name}");
        let block_device = Path::new(&block_device);

        if block_device.exists() {
            let removed = remove_exports_for_block_device(block_device)
                .map_err(anyhow::Error::msg)
                .with_context(|| {
                    format!(
                        "failed to detach NVMe-oF export before destroying ZFS volume '{}'",
                        name
                    )
                })?;

            if !removed.is_empty() {
                tracing::info!(
                    dataset = %name,
                    block_device = %block_device.display(),
                    nqns = ?removed,
                    "detached NVMe-oF exports before ZFS destruction"
                );
            }
        }

        self.volumes
            .destroy(name)
            .or_else(|_| self.datasets.destroy(name))
            .context("failed to destroy ZFS image")
    }

    fn adopt_clone_release(
        &self,
        origin: &str,
        source: &str,
        destination: &str,
        retired_guid: Option<&str>,
    ) -> Result<()> {
        self.command
            .adopt_clone_release(origin, source, destination, retired_guid)
    }

    fn finish_interrupted_release(
        &self,
        origin: &str,
        source: &str,
        destination: &str,
        retired_guid: Option<&str>,
    ) -> Result<()> {
        self.command
            .finish_interrupted_release(origin, source, destination, retired_guid)
    }

    fn rename(&self, old_name: &str, new_name: &str) -> Result<()> {
        self.command
            .execute(["zfs", "rename", old_name, new_name])
            .context("failed to rename ZFS image")
    }

    fn clone_image(&self, source: &str, destination: &str) -> Result<()> {
        if !source.contains('@') {
            bail!("ZFS image clone source must be a snapshot: '{}'", source);
        }

        if destination.contains('@') {
            bail!(
                "ZFS clone destination cannot be a snapshot: '{}'",
                destination
            );
        }

        if self.exists(destination)? {
            bail!("ZFS clone destination already exists: '{}'", destination);
        }

        self.clones.clone(source, destination).with_context(|| {
            format!(
                "failed to clone ZFS snapshot '{}' to '{}'",
                source, destination
            )
        })
    }

    fn is_latest_snapshot(&self, snapshot: &str) -> Result<bool> {
        let (dataset, _) = snapshot
            .split_once('@')
            .context("snapshot name has no dataset")?;
        let snapshots = self.command.execute_output([
            "zfs",
            "list",
            "-H",
            "-t",
            "snapshot",
            "-o",
            "name",
            "-s",
            "createtxg",
            dataset,
        ])?;
        Ok(snapshots.lines().last().map(str::trim) == Some(snapshot))
    }

    fn retired_volume(&self, image: &str, release: &str) -> Result<String> {
        Ok(crate::infrastructure::zfs::retired_name(image, release))
    }

    fn discard_retired_volume(&self, image: &str, retired: &str, guid: &str) -> Result<()> {
        self.command.discard_retired(image, retired, Some(guid))
    }

    fn verify_first_boot(&self, volume: &str) -> Result<()> {
        crate::infrastructure::pxe::windows_first_boot::verify_first_boot_disk(self, volume)
    }

    fn is_same_snapshot(&self, first: &str, second: &str) -> Result<bool> {
        let guid = self.command.get_property("guid", first)?;
        Ok(guid.is_some() && guid == self.command.get_property("guid", second)?)
    }

    fn create_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        self.snapshots.create(dataset, snapshot)
    }

    fn create_new_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        self.snapshots.create_new(dataset, snapshot)
    }

    fn destroy_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        self.snapshots.destroy(dataset, snapshot)
    }

    fn rollback_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        self.snapshots.rollback(dataset, snapshot)
    }

    fn rollback_latest_snapshot(&self, dataset: &str, snapshot: &str) -> Result<()> {
        self.command
            .execute(["zfs", "rollback", &format!("{dataset}@{snapshot}")])
            .context("failed to roll back without pruning newer snapshots")
    }

    fn resize(&self, name: &str, size_gb: u64) -> Result<()> {
        self.volumes.resize(name, &format!("{}G", size_gb))
    }

    fn import_raw(&self, source: &Path, destination: &str, size_bytes: u64) -> Result<()> {
        self.import_to_volume(source, ImageFormat::Raw, destination, size_bytes, None)
    }

    fn import_converted(&self, source: &Path, destination: &str, size_bytes: u64) -> Result<()> {
        {
            use crate::infrastructure::image::conversion::{
                ImageConversionBackend, QemuImgBackend,
            };
            let format = QemuImgBackend::new().info(source)?.format;
            self.import_to_volume(source, format, destination, size_bytes, None)
        }
    }

    fn import_recoverable(
        &self,
        source: &Path,
        format: ImageFormat,
        destination: &str,
        size_bytes: u64,
        image_id: &str,
    ) -> Result<()> {
        self.import_to_volume(source, format, destination, size_bytes, Some(image_id))
    }

    fn owns_pending_import(&self, destination: &str, image_id: &str) -> Result<bool> {
        let value = self.command.execute_output([
            "zfs",
            "get",
            "-H",
            "-s",
            "local",
            "-o",
            "value",
            "org.diskless:import-id",
            destination,
        ])?;
        Ok(value.trim() == image_id)
    }

    fn verify(&self, name: &str) -> Result<bool> {
        Ok(self.volumes.info(name)?.is_some())
    }

    fn info(&self, name: &str) -> Result<ImageBackendInfo> {
        let volume = self
            .volumes
            .info(name)?
            .ok_or_else(|| anyhow::anyhow!("ZFS volume not found: {}", name))?;

        let virtual_size = volume
            .volsize
            .as_deref()
            .map(Self::parse_size)
            .transpose()?
            .unwrap_or(0);

        let actual_size = volume
            .used
            .as_deref()
            .map(Self::parse_size)
            .transpose()?
            .unwrap_or(0);

        let snapshots = self
            .snapshots
            .list(name)?
            .into_iter()
            .filter(|snapshot| snapshot.dataset == name)
            .map(|snapshot| snapshot.snapshot)
            .collect();

        Ok(ImageBackendInfo {
            virtual_size,
            actual_size,
            format: ImageFormat::Raw,
            backing_file: None,
            snapshots,
        })
    }

    fn probe_boot(&self, name: &str) -> Result<BootProbe> {
        let device = format!("/dev/zvol/{name}");
        let mut probe = BootProbe::default();

        // `blkid -p` reads the device without mounting it. An unrecognised
        // filesystem or partition table is a normal health result, so only
        // the partition listing is treated as a hard probe failure.
        if let Ok(output) = crate::infrastructure::command::run_command_output_no_sudo([
            "blkid",
            "-p",
            "-o",
            "export",
            "--",
            device.as_str(),
        ]) {
            for line in output.lines() {
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                let value = value.trim().trim_matches('"');
                if value.is_empty() {
                    continue;
                }
                match key {
                    "PTTYPE" => probe.partition_table = Some(value.to_string()),
                    "TYPE" => probe.filesystem = Some(value.to_string()),
                    _ => {}
                }
            }
        }

        let output = crate::infrastructure::command::run_command_output_no_sudo([
            "lsblk",
            "--json",
            "--bytes",
            "--output",
            "NAME,SIZE,TYPE,FSTYPE,PARTTYPENAME,PARTFLAGS",
            "--",
            device.as_str(),
        ])
        .map_err(anyhow::Error::from)
        .context("failed to inspect image partitions")?;
        probe.partitions = Self::parse_lsblk_partitions(&output)?;

        Ok(probe)
    }

    fn set_os_type(&self, name: &str, os_type: &str) -> Result<()> {
        self.command.set_property("org.diskless:os", os_type, name)
    }

    fn image_parent(&self) -> Result<String> {
        let zpool = get_zpool_name(&self.config);

        let root = format!("{}/image-disk", zpool);

        if !self.datasets.exists(&root)? {
            self.datasets
                .create_dataset(&root, &[("org.diskless:type", "image")])?;
        } else {
            let image_type = self.datasets.get_property("org.diskless:type", &root)?;

            if image_type.as_deref() != Some("image") {
                self.datasets
                    .set_property("org.diskless:type", "image", &root)?;
            }
        }

        Ok(root)
    }
}

fn parse_clone_origins(output: &str) -> Result<HashMap<String, String>> {
    let mut origins = HashMap::new();
    for line in output.lines() {
        let (name, origin) = line
            .split_once('\t')
            .context("invalid ZFS origin inventory row")?;
        if origin != "-" {
            origins.insert(name.to_owned(), origin.to_owned());
        }
    }
    Ok(origins)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_reports_only_volumes_with_snapshot_origins() {
        let output = "pool/base\t-\npool/base@stable\t-\npool/derived\tpool/base@stable\n";
        assert_eq!(
            parse_clone_origins(output).unwrap(),
            HashMap::from([("pool/derived".into(), "pool/base@stable".into())])
        );
        assert!(parse_clone_origins("missing-column").is_err());
    }

    #[test]
    fn mounted_partition_blocks_export_with_actionable_error() {
        let error = ZfsImageBackend::validate_mountpoints(
            "diskless/image-disk/cachyos",
            "\n/mnt/cachyos-target/boot/efi\n/mnt/cachyos-target\n",
        )
        .unwrap_err();

        let message = error.to_string();
        assert!(message.contains("diskless/image-disk/cachyos"));
        assert!(message.contains("/mnt/cachyos-target/boot/efi"));
        assert!(message.contains("Unmount"));
    }

    #[test]
    fn unmounted_volume_and_partitions_allow_export() {
        assert!(ZfsImageBackend::validate_mountpoints("diskless/master", "\n\n\n").is_ok());
    }

    #[test]
    fn file_backed_writeback_disk_has_no_device_to_be_mounted() {
        // /dev/zvol paths are symlinks; a file-backed writeback disk is not
        // present there, so assignment must not fail on the missing device.
        assert!(ZfsImageBackend::new()
            .validate_unmounted("diskless/writeback-disk/absent-file-disk")
            .is_ok());
    }

    #[test]
    fn backend_has_default_constructor() {
        let _backend = ZfsImageBackend::new();
    }

    #[test]
    fn parse_size_bytes() {
        assert_eq!(
            ZfsImageBackend::parse_size("1073741824").unwrap(),
            1_073_741_824
        );
        assert_eq!(ZfsImageBackend::parse_size("0B").unwrap(), 0);
        assert_eq!(ZfsImageBackend::parse_size("512B").unwrap(), 512);
    }

    #[test]
    fn parse_size_gigabytes() {
        assert_eq!(ZfsImageBackend::parse_size("1G").unwrap(), 1_073_741_824);
    }

    #[test]
    fn parse_size_megabytes() {
        assert_eq!(
            ZfsImageBackend::parse_size("512M").unwrap(),
            512 * 1024 * 1024
        );
    }

    #[test]
    fn parse_empty_size_as_zero() {
        assert_eq!(ZfsImageBackend::parse_size("-").unwrap(), 0);
    }

    #[test]
    fn parse_lsblk_partitions_keeps_boot_metadata() {
        let output = r#"{
            "blockdevices": [{
                "name": "zd0",
                "size": 53687091200,
                "type": "disk",
                "fstype": null,
                "parttypename": null,
                "partflags": null,
                "children": [{
                    "name": "zd0p1",
                    "size": 104857600,
                    "type": "part",
                    "fstype": "vfat",
                    "parttypename": "EFI System",
                    "partflags": "0x80"
                }, {
                    "name": "zd0p2",
                    "size": 53582233600,
                    "type": "part",
                    "fstype": "ntfs",
                    "parttypename": "Microsoft basic data",
                    "partflags": null
                }]
            }]
        }"#;

        let partitions = ZfsImageBackend::parse_lsblk_partitions(output).unwrap();

        assert_eq!(partitions.len(), 2);
        assert_eq!(partitions[0].name, "zd0p1");
        assert_eq!(partitions[0].filesystem.as_deref(), Some("vfat"));
        assert_eq!(partitions[0].part_type.as_deref(), Some("EFI System"));
        assert_eq!(partitions[1].filesystem.as_deref(), Some("ntfs"));
        assert_eq!(partitions[1].size, 53_582_233_600);
    }
}
