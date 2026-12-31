//! Waiting for the device links of particular ZFS volumes.
//!
//! `udevadm settle` waits for every device event on the server, so unrelated
//! slow events can keep it from finishing for many minutes. Only the links of
//! the volumes about to be used matter: each must lead to its own volume, never
//! to the one that had the name before a rename.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// The helper of the ZFS udev rule that creates `/dev/zvol` links.
const ZVOL_ID: &str = "/lib/udev/zvol_id";

/// What the server currently knows about volumes and their devices.
trait DeviceState {
    /// The device behind the volume's link; `None` when nothing is there.
    fn linked_device(&self, volume: &str) -> Option<PathBuf>;
    /// The volume the kernel says `device` belongs to.
    fn volume_of(&self, device: &Path) -> Result<Option<String>>;
    /// Whether udev has processed the device and all its partitions.
    fn is_initialized(&self, device: &Path) -> Result<bool>;
    /// Whether `volume` exists as a block volume.
    fn is_volume(&self, volume: &str) -> Result<bool>;
}

/// Wait until each volume's link leads to that volume and its partitions are
/// known. A name without a block volume must have no working link instead.
///
/// `is_volume` is only asked about names whose link is not correct yet.
/// Returns an error if a link is still missing or wrong after ten seconds.
pub(super) fn wait_for_volumes(
    volumes: &[&str],
    is_volume: impl Fn(&str) -> Result<bool>,
) -> Result<()> {
    wait(&System { is_volume }, volumes, TIMEOUT, POLL_INTERVAL)
}

fn wait(
    state: &impl DeviceState,
    volumes: &[&str],
    timeout: Duration,
    interval: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    for volume in volumes {
        while let Some(problem) = problem(state, volume)? {
            if Instant::now() >= deadline {
                bail!("device of volume '{volume}' is not ready: {problem}");
            }
            std::thread::sleep(interval);
        }
    }
    Ok(())
}

fn problem(state: &impl DeviceState, volume: &str) -> Result<Option<&'static str>> {
    let Some(device) = state.linked_device(volume) else {
        return Ok(state
            .is_volume(volume)?
            .then_some("its device link is missing"));
    };
    if state.volume_of(&device)?.as_deref() != Some(volume) {
        return Ok(Some("its device link leads to another volume"));
    }
    Ok((!state.is_initialized(&device)?).then_some("its partitions are still being detected"))
}

struct System<F> {
    is_volume: F,
}

impl<F: Fn(&str) -> Result<bool>> DeviceState for System<F> {
    fn linked_device(&self, volume: &str) -> Option<PathBuf> {
        Path::new("/dev/zvol").join(volume).canonicalize().ok()
    }

    fn volume_of(&self, device: &Path) -> Result<Option<String>> {
        let output = std::process::Command::new(ZVOL_ID)
            .arg(device)
            .output()
            .with_context(|| format!("failed to execute {ZVOL_ID}"))?;
        // It fails for a device that was removed in the meantime.
        Ok(output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
    }

    fn is_initialized(&self, device: &Path) -> Result<bool> {
        let name = device.file_name().context("device path has no name")?;
        let disk = Path::new("/sys/class/block").join(name);
        for device in disk_and_partitions(&disk)? {
            let output = std::process::Command::new("udevadm")
                .args(["info", "--query=property"])
                .arg(format!("--path={}", device.display()))
                .output()
                .context("failed to execute udevadm info")?;
            if !output.status.success()
                || !String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.starts_with("USEC_INITIALIZED="))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn is_volume(&self, volume: &str) -> Result<bool> {
        (self.is_volume)(volume)
    }
}

fn disk_and_partitions(disk: &Path) -> Result<Vec<PathBuf>> {
    let mut devices = vec![disk.to_owned()];
    let entries = std::fs::read_dir(disk)
        .with_context(|| format!("failed to list partitions of '{}'", disk.display()))?;
    for entry in entries {
        let path = entry?.path();
        if path.join("partition").exists() {
            devices.push(path);
        }
    }
    Ok(devices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// One volume name whose link becomes correct after `stale_polls` checks.
    struct Fake {
        volume_exists: bool,
        linked_to: Option<&'static str>,
        stale_polls: Cell<usize>,
        initialized: bool,
    }

    impl Default for Fake {
        fn default() -> Self {
            Self {
                volume_exists: true,
                linked_to: Some("pool/pc"),
                stale_polls: Cell::new(0),
                initialized: true,
            }
        }
    }

    impl DeviceState for Fake {
        fn linked_device(&self, _volume: &str) -> Option<PathBuf> {
            self.linked_to.map(|_| "/dev/zd0".into())
        }
        fn volume_of(&self, _device: &Path) -> Result<Option<String>> {
            if self.stale_polls.get() > 0 {
                self.stale_polls.set(self.stale_polls.get() - 1);
                return Ok(Some("pool/pc-previous".into()));
            }
            Ok(self.linked_to.map(str::to_owned))
        }
        fn is_initialized(&self, _device: &Path) -> Result<bool> {
            Ok(self.initialized)
        }
        fn is_volume(&self, _volume: &str) -> Result<bool> {
            Ok(self.volume_exists)
        }
    }

    fn wait_briefly(state: &Fake) -> Result<()> {
        wait(
            state,
            &["pool/pc"],
            Duration::from_millis(20),
            Duration::from_millis(1),
        )
    }

    #[test]
    fn a_correct_link_is_accepted() {
        wait_briefly(&Fake::default()).unwrap();
    }

    #[test]
    fn a_link_left_by_a_rename_is_waited_for() {
        let state = Fake {
            stale_polls: Cell::new(3),
            ..Fake::default()
        };
        wait_briefly(&state).unwrap();
        assert_eq!(state.stale_polls.get(), 0);
    }

    #[test]
    fn a_link_to_another_volume_is_refused() {
        for volume_exists in [true, false] {
            let error = wait_briefly(&Fake {
                volume_exists,
                linked_to: Some("pool/pc-previous"),
                ..Fake::default()
            })
            .unwrap_err();
            assert!(error.to_string().contains("another volume"), "{error}");
        }
    }

    #[test]
    fn a_missing_link_is_refused_only_for_an_existing_volume() {
        let missing = |volume_exists| Fake {
            volume_exists,
            linked_to: None,
            ..Fake::default()
        };
        assert!(wait_briefly(&missing(true)).is_err());
        wait_briefly(&missing(false)).unwrap();
    }

    #[test]
    fn undetected_partitions_are_refused() {
        let error = wait_briefly(&Fake {
            initialized: false,
            ..Fake::default()
        })
        .unwrap_err();
        assert!(error.to_string().contains("partitions"), "{error}");
    }

    #[test]
    fn partitions_are_listed_with_their_disk() {
        let directory = tempfile::tempdir().unwrap();
        let disk = directory.path().join("zd0");
        for name in ["zd0p1", "queue"] {
            std::fs::create_dir_all(disk.join(name)).unwrap();
        }
        std::fs::write(disk.join("zd0p1/partition"), "1\n").unwrap();
        assert_eq!(
            disk_and_partitions(&disk).unwrap(),
            [disk.clone(), disk.join("zd0p1")]
        );
    }
}
