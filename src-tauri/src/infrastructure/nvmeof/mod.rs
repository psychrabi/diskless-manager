mod host;
mod port_filter;

pub use host::HostId;
pub use port_filter::restrict_port;

use serde::Serialize;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(not(test))]
pub const NVMET_ROOT: &str = "/sys/kernel/config/nvmet";
/// Tests must not see or change the exports of the machine they run on.
#[cfg(test)]
pub const NVMET_ROOT: &str = "/nonexistent/nvmet";
pub const NVMET_PORT_ID: &str = "1";
pub const NVMET_TCP_PORT: u16 = 4420;
const NVMET_IDLE_POLL: &str = "/sys/module/nvmet_tcp/parameters/idle_poll_period_usecs";
const IDLE_POLL_MICROSECONDS: &str = "500";
pub const NQN_PREFIX: &str = "nqn.2026-09.local.diskless:client.";

#[derive(Debug, Clone, Serialize)]
pub struct NvmeOfExportStatus {
    pub nqn: String,
    pub block_device: Option<String>,
    pub namespace_uuid: Option<String>,
    pub subsystem_present: bool,
    pub namespace_enabled: bool,
    pub port_attached: bool,
    pub tcp_port: u16,
    pub allow_any_host: bool,
    pub experimental: bool,
}

#[must_use]
pub fn nqn_for_client(client_name: &str) -> String {
    let suffix: String = client_name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();

    format!("{NQN_PREFIX}{suffix}")
}

/// A UUID that is always the same for one NQN and purpose.
#[must_use]
pub fn stable_uuid(purpose: &str, nqn: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{purpose}:{nqn}"));
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// Addresses with an open connection to the NVMe/TCP target.
///
/// The kernel drops a connection whose keep-alive stops, so a machine that
/// lost power leaves this set after its keep-alive timeout.
pub fn connected_peers() -> std::io::Result<std::collections::HashSet<String>> {
    let output = Command::new("ss")
        .args(["-Htn", "state", "established"])
        .arg(format!("( sport = :{NVMET_TCP_PORT} )"))
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "ss failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(crate::infrastructure::iscsi::peer_addresses(
        &String::from_utf8_lossy(&output.stdout),
    ))
}

/// Export `block_device` to one host only.
///
/// The caller must have restricted the TCP port first. `running` says that the
/// client's system is connected now, so an export made by an older version
/// must keep accepting the ID that system already uses.
pub fn ensure_export(
    nqn: &str,
    block_device: &Path,
    host: &HostId,
    running: bool,
) -> Result<NvmeOfExportStatus, String> {
    validate_nqn(nqn)?;
    validate_block_device(block_device)?;
    ensure_kernel_support()?;
    ensure_nvmet_root()?;
    ensure_tcp_port()?;

    let subsystem = subsystem_path(nqn);
    let existed = subsystem.exists();
    if !existed {
        sudo_command(["mkdir", path_str(&subsystem)?])?;
    }

    restrict_host(nqn, host, running && existed)?;

    let namespace = subsystem.join("namespaces/1");
    if !namespace.exists() {
        sudo_command(["mkdir", "-p", path_str(&namespace)?])?;
    }

    let requested = block_device.to_string_lossy().into_owned();
    let enabled = read_attr(&namespace.join("enable")).as_deref() == Some("1");

    if enabled {
        let current = read_attr(&namespace.join("device_path"));
        if current.as_deref() != Some(requested.as_str()) {
            return Err(format!(
                "namespace {nqn} already points at {}, requested {requested}",
                current.unwrap_or_else(|| "an unknown block device".into())
            ));
        }
    } else {
        write_attr(&namespace.join("device_path"), &requested)?;
        // The kernel picks a random UUID for every new export. Windows
        // identifies the disk by it, so it must not change between boots.
        write_attr(
            &namespace.join("device_uuid"),
            &stable_uuid("namespace", nqn),
        )?;
        write_attr(&namespace.join("enable"), "1")?;
    }

    let link = port_link(nqn);
    if link.symlink_metadata().is_err() {
        sudo_command(["ln", "-s", path_str(&subsystem)?, path_str(&link)?])?;
    }

    inspect_export(nqn)
}

/// Make an existing export accept only its own client. Never disconnects:
/// the kernel checks the host when it connects.
pub fn restrict_host(nqn: &str, host: &HostId, running: bool) -> Result<(), String> {
    validate_nqn(nqn)?;
    host::restrict(Path::new(NVMET_ROOT), nqn, host, running)
}

/// Stop an export without a client from accepting new connections.
pub fn close_export(nqn: &str) -> Result<(), String> {
    validate_nqn(nqn)?;
    host::refuse_unlisted(&subsystem_path(nqn))
}

/// Whether the manager has an export with this name.
#[must_use]
pub fn export_exists(nqn: &str) -> bool {
    subsystem_path(nqn).exists()
}

/// Names of all exports the manager made.
pub fn managed_exports() -> Result<Vec<String>, String> {
    let subsystems = Path::new(NVMET_ROOT).join("subsystems");
    if !subsystems.exists() {
        return Ok(Vec::new());
    }
    Ok(host::entries(&subsystems)?
        .into_iter()
        .filter(|nqn| nqn.starts_with(NQN_PREFIX))
        .collect())
}

pub fn inspect_export(nqn: &str) -> Result<NvmeOfExportStatus, String> {
    validate_nqn(nqn)?;

    let subsystem = subsystem_path(nqn);
    let namespace = subsystem.join("namespaces/1");

    Ok(NvmeOfExportStatus {
        nqn: nqn.to_owned(),
        block_device: read_attr(&namespace.join("device_path")),
        namespace_uuid: read_attr(&namespace.join("device_uuid")),
        subsystem_present: subsystem.exists(),
        namespace_enabled: read_attr(&namespace.join("enable")).as_deref() == Some("1"),
        port_attached: port_link(nqn).symlink_metadata().is_ok(),
        tcp_port: NVMET_TCP_PORT,
        allow_any_host: read_attr(&subsystem.join("attr_allow_any_host")).as_deref() == Some("1"),
        experimental: true,
    })
}

pub fn remove_export(nqn: &str) -> Result<(), String> {
    validate_nqn(nqn)?;

    let link = port_link(nqn);
    if link.symlink_metadata().is_ok() {
        sudo_command(["rm", "-f", path_str(&link)?])?;
    }

    let subsystem = subsystem_path(nqn);
    let namespace = subsystem.join("namespaces/1");
    if namespace.exists() {
        if namespace.join("enable").exists() {
            write_attr(&namespace.join("enable"), "0")?;
        }
        sudo_command(["rmdir", path_str(&namespace)?])?;
    }

    if subsystem.exists() {
        host::unlink_except(Path::new(NVMET_ROOT), &subsystem, None)?;
        sudo_command(["rmdir", path_str(&subsystem)?])?;
    }

    Ok(())
}

/// Remove every diskless-manager NVMe-oF export backed by `block_device`.
///
/// Storage reset/delete paths call this before destroying a ZVOL so an
/// enabled nvmet namespace cannot keep the block device busy. Only managed
/// NQNs are considered, and the namespace device path must match exactly.
pub fn remove_exports_for_block_device(block_device: &Path) -> Result<Vec<String>, String> {
    let requested = block_device.to_string_lossy().into_owned();
    if !requested.starts_with("/dev/zvol/") {
        return Ok(Vec::new());
    }

    let subsystems = Path::new(NVMET_ROOT).join("subsystems");
    if !subsystems.exists() {
        return Ok(Vec::new());
    }

    let entries = fs::read_dir(&subsystems).map_err(|error| {
        format!(
            "failed to inspect NVMe target subsystems in {}: {error}",
            subsystems.display()
        )
    })?;

    let mut matching_nqns = Vec::new();

    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "failed to inspect an NVMe target subsystem in {}: {error}",
                subsystems.display()
            )
        })?;

        let Some(nqn) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };

        if !nqn.starts_with(NQN_PREFIX) {
            continue;
        }

        let status = inspect_export(&nqn)?;
        if status.block_device.as_deref() == Some(requested.as_str()) {
            matching_nqns.push(nqn);
        }
    }

    for nqn in &matching_nqns {
        tracing::info!(
            nqn = %nqn,
            block_device = %requested,
            "removing NVMe-oF export before ZVOL destruction"
        );
        remove_export(nqn)?;
    }

    Ok(matching_nqns)
}

/// Read-only guard for automatic resets. Inspect all exports, including ones
/// created outside the manager; an unreadable namespace is not safe to reset.
pub fn block_device_is_exported(block_device: &Path) -> std::io::Result<bool> {
    let subsystems = Path::new(NVMET_ROOT).join("subsystems");
    if !subsystems.try_exists()? {
        return Ok(false);
    }
    for subsystem in fs::read_dir(subsystems)? {
        for namespace in fs::read_dir(subsystem?.path().join("namespaces"))? {
            let device = fs::read_to_string(namespace?.path().join("device_path"))?;
            let device = Path::new(device.trim());
            if device == block_device {
                return Ok(true);
            }
            if let (Ok(left), Ok(right)) = (device.canonicalize(), block_device.canonicalize()) {
                if left == right {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn validate_nqn(nqn: &str) -> Result<(), String> {
    if !nqn.starts_with(NQN_PREFIX) || nqn.len() <= NQN_PREFIX.len() {
        return Err(format!(
            "refusing unmanaged NQN; expected prefix {NQN_PREFIX}"
        ));
    }
    if nqn.contains('/') || nqn.contains("..") {
        return Err("invalid NQN path characters".into());
    }
    Ok(())
}

fn validate_block_device(path: &Path) -> Result<(), String> {
    let value = path.to_string_lossy();
    if !value.starts_with("/dev/zvol/") {
        return Err(format!(
            "experimental NVMe-oF exports are restricted to /dev/zvol devices (got {value})"
        ));
    }
    if !path.exists() {
        return Err(format!("ZVOL block device does not exist: {value}"));
    }
    Ok(())
}

fn ensure_kernel_support() -> Result<(), String> {
    for module in ["nvmet", "nvmet-tcp"] {
        sudo_command(["modprobe", module])?;
    }
    Ok(())
}

fn ensure_nvmet_root() -> Result<(), String> {
    let root = Path::new(NVMET_ROOT);
    for required in [
        root.to_path_buf(),
        root.join("subsystems"),
        root.join("ports"),
    ] {
        if !required.exists() {
            return Err(format!(
                "required nvmet configfs path is missing: {}",
                required.display()
            ));
        }
    }
    Ok(())
}

fn ensure_tcp_port() -> Result<(), String> {
    let port = Path::new(NVMET_ROOT).join("ports").join(NVMET_PORT_ID);
    if !port.exists() {
        sudo_command(["mkdir", path_str(&port)?])?;
    }

    let current_type = read_attr(&port.join("addr_trtype")).unwrap_or_default();
    if current_type.is_empty() {
        write_attr(&port.join("addr_trsvcid"), &NVMET_TCP_PORT.to_string())?;
        write_attr(&port.join("addr_traddr"), "0.0.0.0")?;
        write_attr(&port.join("addr_adrfam"), "ipv4")?;
        write_attr(&port.join("addr_trtype"), "tcp")?;
    } else {
        let service = read_attr(&port.join("addr_trsvcid")).unwrap_or_default();
        if current_type != "tcp" || service != NVMET_TCP_PORT.to_string() {
            return Err(format!(
                "nvmet port {NVMET_PORT_ID} is already configured as {current_type}/{service}; expected tcp/{NVMET_TCP_PORT}"
            ));
        }
    }

    // Checking for the next request a little longer before going idle answers
    // small requests sooner. It is an optimization, so a failure is not fatal.
    if read_attr(Path::new(NVMET_IDLE_POLL)).as_deref() != Some(IDLE_POLL_MICROSECONDS) {
        if let Err(error) = write_attr(Path::new(NVMET_IDLE_POLL), IDLE_POLL_MICROSECONDS) {
            tracing::warn!("{error}");
        }
    }

    if !port.join("subsystems").exists() {
        return Err(format!(
            "nvmet port {} has no subsystems directory",
            port.display()
        ));
    }

    Ok(())
}

fn subsystem_path(nqn: &str) -> PathBuf {
    Path::new(NVMET_ROOT).join("subsystems").join(nqn)
}

fn port_link(nqn: &str) -> PathBuf {
    Path::new(NVMET_ROOT)
        .join("ports")
        .join(NVMET_PORT_ID)
        .join("subsystems")
        .join(nqn)
}

fn path_str(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("path is not valid UTF-8: {}", path.display()))
}

fn sudo_command<const N: usize>(args: [&str; N]) -> Result<(), String> {
    privileged(&args, b"").map_err(|error| {
        format!(
            "privileged NVMe target command failed: {error}; ensure diskless-manager has passwordless sudo for nvmet setup commands"
        )
    })
}

/// Run a command as root with `input` on its standard input.
fn privileged(args: &[&str], input: &[u8]) -> Result<(), String> {
    // Tests work on temporary files they own.
    let mut command = if cfg!(test) {
        Command::new(args[0])
    } else {
        let mut sudo = Command::new("sudo");
        sudo.arg("-n").arg(args[0]);
        sudo
    };
    let mut child = command
        .args(&args[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start {}: {error}", args[0]))?;
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(input));
    let output = child
        .wait_with_output()
        .map_err(|error| format!("could not wait for {}: {error}", args[0]))?;
    // The command's own message explains more than a closed pipe does.
    if !output.status.success() {
        return Err(format!(
            "{} ({})",
            String::from_utf8_lossy(&output.stderr).trim(),
            output.status
        ));
    }
    written.map_err(|error| format!("could not write to {}: {error}", args[0]))
}

fn write_attr(path: &Path, value: &str) -> Result<(), String> {
    let path = path_str(path)?;
    privileged(&["tee", path], value.as_bytes())
        .map_err(|error| format!("failed to write NVMe target attribute {path}: {error}"))
}

fn read_attr(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_client_nqn() {
        assert_eq!(
            nqn_for_client("PC001"),
            "nqn.2026-09.local.diskless:client.pc001"
        );
        assert_eq!(
            nqn_for_client("Lab PC/02"),
            "nqn.2026-09.local.diskless:client.lab_pc_02"
        );
    }

    #[test]
    fn stable_uuids_repeat_for_one_client_and_differ_between_clients() {
        let nqn = nqn_for_client("PC001");
        let namespace = stable_uuid("namespace", &nqn);
        assert_eq!(namespace, stable_uuid("namespace", &nqn));
        assert_ne!(
            namespace,
            stable_uuid("namespace", &nqn_for_client("PC002"))
        );
    }

    #[test]
    fn rejects_unmanaged_nqn() {
        assert!(validate_nqn("nqn.example:other").is_err());
        assert!(validate_nqn("nqn.2026-09.local.diskless:client.pc001").is_ok());
    }
}
