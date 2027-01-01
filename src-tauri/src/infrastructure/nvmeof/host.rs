//! Which host may connect to an export.

use super::{path_str, privileged, read_attr, stable_uuid, write_attr};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// The ID a client connects with. The target accepts an export's own ID only,
/// so it is a credential: it must not reach logs, command lines or the API.
#[derive(Clone, PartialEq, Eq)]
pub struct HostId(String);

impl HostId {
    pub fn parse(value: &str) -> Result<Self, uuid::Error> {
        uuid::Uuid::parse_str(value).map(|id| Self(id.to_string()))
    }

    /// The secret itself, for the client's boot script.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The name that the boot loader and the Windows driver make from the ID.
    fn nqn(&self) -> String {
        format!("nqn.2014-08.org.nvmexpress:uuid:{}", self.0)
    }
}

impl std::fmt::Debug for HostId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostId([redacted])")
    }
}

/// The host an export must accept.
///
/// Versions without stored IDs derived one from the export's name and accepted
/// any host. A system started by them keeps that ID until it reboots, and must
/// be able to reconnect.
fn select(running: bool, linked: &[String], own: String, derived: String) -> String {
    if running && !linked.contains(&own) {
        derived
    } else {
        own
    }
}

/// Accept only the client's host. The new host is added before others are
/// removed, and no step here ends an open connection.
pub(super) fn restrict(root: &Path, nqn: &str, host: &HostId, running: bool) -> Result<(), String> {
    let subsystem = root.join("subsystems").join(nqn);
    // First, because the kernel refuses a host list while any host may connect.
    refuse_unlisted(&subsystem)?;
    let accepted = select(
        running,
        &linked(&subsystem)?,
        host.nqn(),
        HostId(stable_uuid("host", nqn)).nqn(),
    );
    let object = root.join("hosts").join(&accepted);
    if !object.exists() {
        host_command(&["mkdir"], &[&object])?;
    }
    let link = subsystem.join("allowed_hosts").join(&accepted);
    if link.symlink_metadata().is_err() {
        host_command(&["ln", "-s"], &[&object, &link])?;
    }
    unlink_except(root, &subsystem, Some(&accepted))
}

pub(super) fn refuse_unlisted(subsystem: &Path) -> Result<(), String> {
    let attribute = subsystem.join("attr_allow_any_host");
    if read_attr(&attribute).as_deref() == Some("0") {
        return Ok(());
    }
    write_attr(&attribute, "0")
}

/// Remove the accepted hosts of an export, except `keep`, and every host
/// object that no other export uses.
pub(super) fn unlink_except(
    root: &Path,
    subsystem: &Path,
    keep: Option<&str>,
) -> Result<(), String> {
    for host in linked(subsystem)? {
        if Some(host.as_str()) == keep {
            continue;
        }
        host_command(
            &["rm", "-f"],
            &[&subsystem.join("allowed_hosts").join(&host)],
        )?;
        let mut used = false;
        for other in entries(&root.join("subsystems"))? {
            used |= linked(&root.join("subsystems").join(other))?.contains(&host);
        }
        let object = root.join("hosts").join(&host);
        if !used && object.exists() {
            host_command(&["rmdir"], &[&object])?;
        }
    }
    Ok(())
}

fn linked(subsystem: &Path) -> Result<Vec<String>, String> {
    entries(&subsystem.join("allowed_hosts"))
}

pub(super) fn entries(directory: &Path) -> Result<Vec<String>, String> {
    let failed = |error| format!("failed to inspect {}: {error}", directory.display());
    fs::read_dir(directory)
        .map_err(failed)?
        .map(|entry| {
            entry
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .map_err(failed)
        })
        .collect()
}

/// Run a command on paths that contain a host ID. sudo logs its command line,
/// so the paths go through standard input, and errors do not repeat them.
fn host_command(command: &[&str], paths: &[&PathBuf]) -> Result<(), String> {
    let mut input = Vec::new();
    for path in paths {
        let path = path_str(path).map_err(|_| "a host path is not valid UTF-8".to_string())?;
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    let mut args = vec!["xargs", "-0", "-r"];
    args.extend(command);
    args.push("--");
    privileged(&args, &input).map_err(|_| {
        format!(
            "could not change the NVMe host list: {} failed",
            command.join(" ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NQN: &str = "nqn.2026-09.local.diskless:client.pc001";

    /// Files as the kernel creates them for one export of an older version.
    fn target() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("hosts")).unwrap();
        let subsystem = root.path().join("subsystems").join(NQN);
        fs::create_dir_all(subsystem.join("allowed_hosts")).unwrap();
        fs::write(subsystem.join("attr_allow_any_host"), "1\n").unwrap();
        (root, subsystem)
    }

    fn id() -> HostId {
        HostId::parse("6c1f2a52-5a3f-4f43-9d0e-0a5d8f1b2c3d").unwrap()
    }

    #[test]
    fn a_host_id_is_a_uuid_and_is_never_printed() {
        assert!(HostId::parse("../../etc").is_err());
        assert!(!format!("{:?}", id()).contains(id().expose()));
    }

    #[test]
    fn an_open_export_is_tightened_to_its_own_client() {
        let (root, subsystem) = target();
        restrict(root.path(), NQN, &id(), false).unwrap();
        assert_eq!(
            read_attr(&subsystem.join("attr_allow_any_host")).as_deref(),
            Some("0")
        );
        assert_eq!(linked(&subsystem).unwrap(), [id().nqn()]);

        unlink_except(root.path(), &subsystem, None).unwrap();
        assert!(linked(&subsystem).unwrap().is_empty());
        assert!(entries(&root.path().join("hosts")).unwrap().is_empty());
    }

    #[test]
    fn a_client_started_by_an_older_version_keeps_its_id_until_it_boots_again() {
        let (root, subsystem) = target();
        let derived = HostId(stable_uuid("host", NQN)).nqn();
        for _ in 0..2 {
            restrict(root.path(), NQN, &id(), true).unwrap();
            assert_eq!(linked(&subsystem).unwrap(), std::slice::from_ref(&derived));
        }
        restrict(root.path(), NQN, &id(), false).unwrap();
        assert_eq!(linked(&subsystem).unwrap(), [id().nqn()]);
        assert_eq!(entries(&root.path().join("hosts")).unwrap(), [id().nqn()]);
        // Now running with its own ID, a repeated prepare changes nothing.
        restrict(root.path(), NQN, &id(), true).unwrap();
        assert_eq!(linked(&subsystem).unwrap(), [id().nqn()]);
    }

    #[test]
    fn a_host_used_by_another_export_is_kept() {
        let (root, subsystem) = target();
        restrict(root.path(), NQN, &id(), false).unwrap();
        let other = root
            .path()
            .join("subsystems/nqn.example:other/allowed_hosts");
        fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(
            root.path().join("hosts").join(id().nqn()),
            other.join(id().nqn()),
        )
        .unwrap();
        unlink_except(root.path(), &subsystem, None).unwrap();
        assert!(linked(&subsystem).unwrap().is_empty());
        assert_eq!(entries(&root.path().join("hosts")).unwrap(), [id().nqn()]);
    }
}
