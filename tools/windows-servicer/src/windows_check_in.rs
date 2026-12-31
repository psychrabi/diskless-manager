//! The screen service's check-in with the server every few seconds.
//!
//! Each one reports the computer's details, which also tells the server that
//! Windows is up, and brings back what the server wants: SSH on or off, the
//! screen shared or not, and at most one power action. Every change is a fixed
//! command; nothing the server sends is run or interpreted.

use serde::{Deserialize, Serialize};

pub const DEFAULT_INTERVAL: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SshState {
    Running,
    Stopped,
    NotInstalled,
}

/// Values that could not be read are left out rather than guessed.
#[derive(Debug, Default, Serialize)]
pub struct Details {
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub architecture: String,
    pub uptime_seconds: Option<u64>,
    pub processor: Option<String>,
    pub threads: Option<usize>,
    pub memory_total: Option<u64>,
    pub memory_available: Option<u64>,
    pub disk_total: Option<u64>,
    pub disk_available: Option<u64>,
    pub users: Vec<String>,
    pub ssh: Option<SshState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    Shutdown,
    Reboot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct PowerRequest {
    pub action: PowerAction,
    /// Stop programs without waiting for them to close.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize)]
pub struct Instructions {
    #[serde(default)]
    pub interval_seconds: Option<u64>,
    /// Absent while the server leaves SSH as the image has it.
    #[serde(default)]
    pub ssh: Option<bool>,
    pub remote_access: bool,
    /// False when the server has no password for this computer's address.
    pub screen_registered: bool,
    #[serde(default)]
    pub power: Option<PowerRequest>,
}

pub fn shutdown_arguments(request: PowerRequest) -> Vec<&'static str> {
    let action = match request.action {
        PowerAction::Shutdown => "/s",
        PowerAction::Reboot => "/r",
    };
    let mut arguments = vec![action, "/t", "0"];
    if request.force {
        arguments.push("/f");
    }
    arguments
}

/// Windows 11 still calls itself Windows 10 in `ProductName`.
pub fn os_name(product: &str, release: Option<&str>, build: Option<u32>) -> String {
    let product = match build {
        Some(build) if build >= 22000 => product.replacen("Windows 10", "Windows 11", 1),
        _ => product.to_owned(),
    };
    match release {
        Some(release) => format!("{product} {release}"),
        None => product,
    }
}

#[cfg(windows)]
pub use windows::{apply_ssh, collect, power};

#[cfg(windows)]
mod windows {
    use super::{os_name, shutdown_arguments, Details, PowerRequest, SshState};
    use crate::windows_client_report::{run_accepting, run_bounded};
    use anyhow::{bail, Result};
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    use windows_sys::Win32::System::RemoteDesktop::{
        WTSEnumerateSessionsW, WTSFreeMemory, WTSQuerySessionInformationW, WTSUserName,
        WTS_SESSION_INFOW,
    };
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNamePhysicalDnsHostname, GetComputerNameExW, GetTickCount64, GlobalMemoryStatusEx,
        MEMORYSTATUSEX,
    };

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(Some(0)).collect()
    }

    fn text(buffer: &[u16]) -> Option<String> {
        let end = buffer.iter().position(|&unit| unit == 0)?;
        let text = String::from_utf16_lossy(&buffer[..end]);
        (!text.trim().is_empty()).then(|| text.trim().to_owned())
    }

    fn registry(key: &str, value: &str) -> Option<String> {
        let mut buffer = [0u16; 256];
        let mut size = size_of_val(&buffer) as u32;
        // SAFETY: the names are null-terminated and `size` is the buffer's size.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                wide(key).as_ptr(),
                wide(value).as_ptr(),
                RRF_RT_REG_SZ,
                null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        (status == 0).then(|| text(&buffer)).flatten()
    }

    fn hostname() -> Option<String> {
        let mut buffer = [0u16; 256];
        let mut length = buffer.len() as u32;
        // SAFETY: `length` is the buffer's length.
        let read = unsafe {
            GetComputerNameExW(
                ComputerNamePhysicalDnsHostname,
                buffer.as_mut_ptr(),
                &mut length,
            )
        };
        (read != 0).then(|| text(&buffer)).flatten()
    }

    fn memory() -> Option<(u64, u64)> {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: the structure carries its own size.
        let read = unsafe { GlobalMemoryStatusEx(&mut status) };
        (read != 0).then_some((status.ullTotalPhys, status.ullAvailPhys))
    }

    /// Size and free space of the system drive.
    fn disk() -> Option<(u64, u64)> {
        let drive = std::env::var("SystemDrive").ok()?;
        let root = wide(&format!("{drive}\\"));
        let (mut available, mut total) = (0u64, 0u64);
        // SAFETY: the path is null-terminated and both outputs are valid.
        let read =
            unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut available, &mut total, null_mut()) };
        (read != 0).then_some((total, available))
    }

    fn users() -> Vec<String> {
        let mut users = std::collections::BTreeSet::new();
        let mut sessions: *mut WTS_SESSION_INFOW = null_mut();
        let mut count = 0;
        // SAFETY: Windows fills in an array of `count` entries, freed below.
        unsafe {
            if WTSEnumerateSessionsW(null_mut(), 0, 1, &mut sessions, &mut count) == 0 {
                return Vec::new();
            }
            for session in std::slice::from_raw_parts(sessions, count as usize) {
                let mut name = null_mut();
                let mut bytes = 0;
                if WTSQuerySessionInformationW(
                    null_mut(),
                    session.SessionId,
                    WTSUserName,
                    &mut name,
                    &mut bytes,
                ) != 0
                {
                    let units = std::slice::from_raw_parts(name, bytes as usize / 2);
                    users.extend(text(units));
                    WTSFreeMemory(name.cast());
                }
            }
            WTSFreeMemory(sessions.cast());
        }
        users.into_iter().collect()
    }

    fn ssh_state() -> SshState {
        match run_bounded("sc.exe", &["query", "sshd"]) {
            Ok(state) if state.contains("RUNNING") => SshState::Running,
            Ok(_) => SshState::Stopped,
            Err(_) => SshState::NotInstalled,
        }
    }

    /// Turn the SSH server on or off now and for later starts.
    pub fn apply_ssh(enabled: bool) -> Result<()> {
        match (ssh_state(), enabled) {
            (SshState::NotInstalled, true) => {
                bail!("OpenSSH Server is not installed in this image")
            }
            (SshState::Running, true) => Ok(()),
            (SshState::Stopped, true) => {
                run_bounded("sc.exe", &["config", "sshd", "start=", "auto"])?;
                // 1056: it started in the meantime.
                run_accepting("sc.exe", &["start", "sshd"], &[0, 1056])
            }
            (SshState::Running, false) => {
                run_bounded("sc.exe", &["config", "sshd", "start=", "disabled"])?;
                // 1062: it stopped in the meantime.
                run_accepting("sc.exe", &["stop", "sshd"], &[0, 1062])
            }
            (_, false) => Ok(()),
        }
    }

    pub fn power(request: PowerRequest) -> Result<()> {
        run_bounded("shutdown.exe", &shutdown_arguments(request)).map(drop)
    }

    pub fn collect() -> Details {
        const VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
        let build = registry(VERSION, "CurrentBuildNumber").and_then(|value| value.parse().ok());
        let release = registry(VERSION, "DisplayVersion");
        let memory = memory();
        let disk = disk();
        Details {
            hostname: hostname(),
            os: registry(VERSION, "ProductName")
                .map(|product| os_name(&product, release.as_deref(), build)),
            kernel: build.map(|build| format!("10.0.{build}")),
            architecture: std::env::consts::ARCH.into(),
            // SAFETY: plain query.
            uptime_seconds: Some(unsafe { GetTickCount64() } / 1000),
            processor: registry(
                r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
                "ProcessorNameString",
            ),
            threads: std::thread::available_parallelism().ok().map(Into::into),
            memory_total: memory.map(|memory| memory.0),
            memory_available: memory.map(|memory| memory.1),
            disk_total: disk.map(|disk| disk.0),
            disk_available: disk.map(|disk| disk.1),
            users: users(),
            ssh: Some(ssh_state()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_power_actions_become_shutdown_arguments() {
        let parse = |text| serde_json::from_str::<PowerRequest>(text);
        let request = parse(r#"{"action":"reboot","force":true}"#).unwrap();
        assert_eq!(shutdown_arguments(request), ["/r", "/t", "0", "/f"]);
        let request = parse(r#"{"action":"shutdown"}"#).unwrap();
        assert_eq!(shutdown_arguments(request), ["/s", "/t", "0"]);
        assert!(parse(r#"{"action":"something-else"}"#).is_err());
    }

    #[test]
    fn windows_11_is_named_by_its_build() {
        assert_eq!(
            os_name("Windows 10 Pro", Some("24H2"), Some(26100)),
            "Windows 11 Pro 24H2"
        );
        assert_eq!(
            os_name("Windows 10 Pro", None, Some(19045)),
            "Windows 10 Pro"
        );
    }
}
