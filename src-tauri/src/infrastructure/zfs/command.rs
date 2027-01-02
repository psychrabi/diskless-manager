use anyhow::{Context, Result};
use std::ffi::OsStr;

use crate::infrastructure::command::{run_command, run_command_check, run_command_output_no_sudo};

/// More `written` bytes than this means a volume holds data no snapshot has.
const MAX_UNTOUCHED_WRITTEN: u64 = 64 * 1024;

fn split_snapshot(name: &str) -> Result<(&str, &str)> {
    name.split_once('@')
        .with_context(|| format!("'{name}' is not a snapshot"))
}

pub(crate) fn retired_name(image: &str, release: &str) -> String {
    format!("{image}-retired-{release}")
}

/// Low-level ZFS command adapter.
///
/// This is the only V2 ZFS module that should know how the `zfs`
/// command-line interface is invoked.
#[derive(Debug, Clone, Copy, Default)]
pub struct ZfsCommand;

impl ZfsCommand {
    pub const fn new() -> Self {
        Self
    }

    /// Execute a privileged ZFS command.
    pub fn execute<I, S>(&self, args: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_command(args)
            .map_err(anyhow::Error::from)
            .context("ZFS command failed")
    }

    /// Execute a privileged ZFS command and return stdout.
    pub fn execute_output<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_command_output_no_sudo(args)
            .map_err(anyhow::Error::from)
            .context("ZFS query failed")
    }

    /// Check whether a ZFS command succeeds.
    pub fn check<I, S>(&self, args: I) -> bool
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        run_command_check(args) == 0
    }

    /// Add snapshot `release` of a clone of `image@base` to `image`.
    ///
    /// ZFS cannot receive a clone's changes back into its origin, so the clone
    /// is promoted, which moves the image's snapshots to it, and then takes the
    /// image's name. Snapshot names and the clones made from them are unchanged.
    /// `source` is `clone@release`; that clone no longer exists afterwards.
    /// Call [`Self::finish_interrupted_release`] first when retrying. With
    /// `retired_guid`, the replaced volume is destroyed only if it has this GUID.
    pub fn adopt_clone_release(
        &self,
        origin: &str,
        source: &str,
        destination: &str,
        retired_guid: Option<&str>,
    ) -> Result<()> {
        let (image, base) = split_snapshot(origin)?;
        let (clone, release) = split_snapshot(source)?;
        anyhow::ensure!(
            destination == format!("{image}@{release}"),
            "'{destination}' is not a snapshot of '{image}' named '{release}'"
        );
        let retired = retired_name(image, release);
        if self.dataset_exists(image)? {
            let promoted = format!("{clone}@{base}");
            if self.get_property("origin", image)?.as_deref() != Some(promoted.as_str()) {
                anyhow::ensure!(
                    self.get_property("origin", clone)?.as_deref() == Some(origin),
                    "'{clone}' is not a clone of '{origin}'"
                );
                self.ensure_unwritten(image)?;
                self.execute(["zfs", "promote", clone])?;
            }
            if let Err(error) = self
                .copy_local_properties(image, clone)
                .and_then(|()| self.execute(["zfs", "rename", image, &retired]))
            {
                self.execute(["zfs", "promote", image])
                    .with_context(|| format!("failed to restore '{image}' after: {error:#}"))?;
                return Err(error);
            }
        }
        if let Err(error) = self.execute(["zfs", "rename", clone, image]) {
            self.execute(["zfs", "rename", &retired, image])
                .and_then(|()| self.execute(["zfs", "promote", image]))
                .with_context(|| format!("failed to restore '{image}' after: {error:#}"))?;
            return Err(error);
        }
        self.discard_retired_or_warn(image, &retired, retired_guid);
        Ok(())
    }

    /// Complete [`Self::adopt_clone_release`] if it stopped part of the way,
    /// for example because the server lost power. Does nothing otherwise.
    pub fn finish_interrupted_release(
        &self,
        origin: &str,
        source: &str,
        destination: &str,
        retired_guid: Option<&str>,
    ) -> Result<()> {
        let (image, base) = split_snapshot(origin)?;
        let (clone, release) = split_snapshot(source)?;
        let retired = retired_name(image, release);
        if !self.dataset_exists(clone)? {
            if self.dataset_exists(image)? && self.dataset_exists(&retired)? {
                self.discard_retired_or_warn(image, &retired, retired_guid);
            }
            return Ok(());
        }
        let interrupted = if self.dataset_exists(image)? {
            self.get_property("origin", image)? == Some(format!("{clone}@{base}"))
        } else {
            let retired_exists = self.dataset_exists(&retired)?;
            if retired_exists {
                self.ensure_guid(&retired, retired_guid)?;
            }
            retired_exists
        };
        if interrupted {
            self.adopt_clone_release(origin, source, destination, retired_guid)?;
        }
        Ok(())
    }

    fn dataset_exists(&self, name: &str) -> Result<bool> {
        let output = self.execute_output(["zfs", "list", "-H", "-o", "name"])?;
        Ok(output.lines().any(|line| line == name))
    }

    /// Bytes `volume` holds beyond its newest snapshot or its origin.
    pub(crate) fn written(&self, volume: &str) -> Result<u64> {
        self.execute_output(["zfs", "get", "-Hp", "-o", "value", "written", volume])?
            .trim()
            .parse()
            .context("invalid ZFS written size")
    }

    /// Refuse to replace an image whose live data no snapshot holds. An untouched
    /// volume can still report a few KiB of metadata as written.
    fn ensure_unwritten(&self, image: &str) -> Result<()> {
        anyhow::ensure!(
            self.written(image)? <= MAX_UNTOUCHED_WRITTEN,
            "'{image}' has changes since its newest snapshot"
        );
        Ok(())
    }

    /// Give `to` the settings made on `from`. Its size comes with its data, and
    /// its reservation moves once `from` has released it.
    fn copy_local_properties(&self, from: &str, to: &str) -> Result<()> {
        let properties = self.execute_output([
            "zfs",
            "get",
            "-H",
            "-o",
            "property,value",
            "-s",
            "local,received",
            "all",
            from,
        ])?;
        for (property, value) in properties.lines().filter_map(|line| line.split_once('\t')) {
            if property != "volsize" && property != "refreservation" {
                self.set_property(property, value, to)?;
            }
        }
        Ok(())
    }

    /// Destroy the replaced volume. The release is already published, so a
    /// failure here is only logged.
    fn discard_retired_or_warn(&self, image: &str, retired: &str, guid: Option<&str>) {
        if let Err(error) = self.discard_retired(image, retired, guid) {
            tracing::warn!(
                image,
                retired,
                "could not finish replacing the volume: {error:#}"
            );
        }
    }

    fn ensure_guid(&self, volume: &str, expected: Option<&str>) -> Result<()> {
        if let Some(expected) = expected {
            anyhow::ensure!(
                self.get_property("guid", volume)?.as_deref() == Some(expected),
                "'{volume}' is not the volume that was replaced"
            );
        }
        Ok(())
    }

    /// Destroy the replaced volume and move its reservation to the image. The
    /// GUID is compared last, right before the volume is destroyed by name.
    pub(crate) fn discard_retired(
        &self,
        image: &str,
        retired: &str,
        guid: Option<&str>,
    ) -> Result<()> {
        let reservation = self.execute_output([
            "zfs",
            "get",
            "-Hp",
            "-o",
            "value",
            "-s",
            "local",
            "refreservation",
            retired,
        ])?;
        self.ensure_guid(retired, guid)?;
        self.execute(["zfs", "destroy", retired])?;
        match reservation.trim() {
            "" => Ok(()),
            bytes => self.set_property("refreservation", bytes, image),
        }
    }

    /// Query a ZFS property.
    pub fn get_property(&self, property: &str, dataset: &str) -> Result<Option<String>> {
        let output = self.execute_output(["zfs", "get", "-H", "-o", "value", property, dataset])?;

        let value = output.trim();

        if value.is_empty() || value == "-" {
            Ok(None)
        } else {
            Ok(Some(value.to_string()))
        }
    }

    /// Set a ZFS property.
    pub fn set_property(&self, property: &str, value: &str, dataset: &str) -> Result<()> {
        self.execute(["zfs", "set", &format!("{property}={value}"), dataset])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs against real ZFS, as root, on a throwaway pool:
    /// `DISKLESS_ZFS_TEST_POOL=<pool> cargo test adopting -- --ignored`
    #[test]
    #[ignore = "needs root and a throwaway ZFS pool"]
    fn adopting_a_clone_adds_its_changes_and_keeps_earlier_clones() {
        let pool = std::env::var("DISKLESS_ZFS_TEST_POOL").expect("name a throwaway pool");
        let zfs = ZfsCommand::new();
        let run = |args: &[&str]| zfs.execute(args.iter()).unwrap();
        let get = |property: &str, name: &str| zfs.get_property(property, name).unwrap();
        let image = format!("{pool}/image");
        let [base, release, client, working, staged] = [
            format!("{image}@installed"),
            format!("{image}@update"),
            format!("{pool}/client"),
            format!("{pool}/working"),
            format!("{pool}/working@update"),
        ];
        run(&["zfs", "create", "-V", "16M", &image]);
        run(&["zfs", "set", "org.diskless:os=windows", &image]);
        run(&["zfs", "snapshot", &base]);
        run(&["zfs", "clone", &base, &client]);
        run(&["zfs", "clone", &base, &working]);
        run(&["zfs", "snapshot", &staged]);
        let [base_guid, staged_guid] = [get("guid", &base), get("guid", &staged)];
        let reservation = get("refreservation", &image);

        zfs.adopt_clone_release(&base, &staged, &release, None)
            .unwrap();

        assert_eq!(get("guid", &base), base_guid);
        assert_eq!(get("guid", &release), staged_guid);
        assert_eq!(get("origin", &client), Some(base.clone()));
        assert_eq!(get("origin", &image), None);
        assert_eq!(get("org.diskless:os", &image).as_deref(), Some("windows"));
        assert_eq!(get("refreservation", &image), reservation);
        assert!(!zfs.dataset_exists(&working).unwrap());
        assert!(!zfs.dataset_exists(&retired_name(&image, "update")).unwrap());

        // Interrupted between the two renames.
        let [second, staged] = [format!("{image}@second"), format!("{pool}/working@second")];
        run(&["zfs", "clone", &release, &working]);
        run(&["zfs", "snapshot", &staged]);
        run(&["zfs", "promote", &working]);
        run(&["zfs", "rename", &image, &retired_name(&image, "second")]);

        zfs.finish_interrupted_release(&release, &staged, &second, None)
            .unwrap();
        zfs.finish_interrupted_release(&release, &staged, &second, None)
            .unwrap();

        assert_eq!(get("origin", &client), Some(base));
        assert!(get("guid", &second).is_some());
        assert!(!zfs.dataset_exists(&retired_name(&image, "second")).unwrap());

        // Another volume took the name: recovery and disposal leave it alone.
        let foreign = retired_name(&image, "second");
        run(&["zfs", "create", "-V", "16M", &foreign]);
        zfs.finish_interrupted_release(&release, &staged, &second, Some("1"))
            .unwrap();
        assert!(zfs.discard_retired(&image, &foreign, Some("1")).is_err());
        assert!(zfs.dataset_exists(&foreign).unwrap());
    }
}
