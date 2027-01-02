//! The screen service's check-in with the server every few seconds.
//!
//! Each one reports the computer's details, which also tells the server that
//! Windows is up, and brings back what the server wants: SSH on or off, the
//! screen shared or not, at most one power action, and at most one message for
//! the user. Every change is a fixed command; nothing the server sends is run or
//! interpreted.

use crate::received::Message;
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
    /// Processor use since the previous report. Windows has no dependable way
    /// to read the temperature without a vendor's driver, so that is not sent.
    pub cpu_percent: Option<f32>,
    pub memory_total: Option<u64>,
    pub memory_available: Option<u64>,
    pub disk_total: Option<u64>,
    pub disk_available: Option<u64>,
    pub users: Vec<String>,
    pub ssh: Option<SshState>,
    /// Tells the server that this version can show messages.
    pub shows_messages: bool,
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
    /// Plain text for the user of this computer.
    #[serde(default)]
    pub message: Option<Message>,
}

/// Processor time since the start, in units of 100 ns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTimes {
    pub idle: u64,
    /// Windows counts idle time as kernel time.
    pub kernel: u64,
    pub user: u64,
}

/// The previous reading, which the next report is compared with.
#[derive(Default)]
pub struct CpuUse(Option<CpuTimes>);

impl CpuUse {
    /// Percentage since the previous call; the first one has nothing to compare.
    pub fn update(&mut self, current: Option<CpuTimes>) -> Option<f32> {
        let previous = std::mem::replace(&mut self.0, current)?;
        let current = current?;
        let kernel = current.kernel.checked_sub(previous.kernel)?;
        let user = current.user.checked_sub(previous.user)?;
        let idle = current.idle.checked_sub(previous.idle)?;
        let total = kernel + user;
        let busy = total.saturating_sub(idle);
        (total > 0).then_some((busy as f64 * 100.0 / total as f64) as f32)
    }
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
pub use windows::{apply_ssh, collect, power, show_message};

#[cfg(windows)]
mod windows {
    use super::{os_name, shutdown_arguments, CpuTimes, CpuUse, Details, PowerRequest, SshState};
    use crate::received::{deliver, Outcome, TITLE};
    use crate::windows_client_report::{run_accepting, run_bounded};
    use anyhow::{bail, Result};
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    use windows_sys::Win32::System::RemoteDesktop::{
        WTSActive, WTSEnumerateSessionsW, WTSFreeMemory, WTSQuerySessionInformationW,
        WTSSendMessageW, WTSUserName, WTS_SESSION_INFOW,
    };
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNamePhysicalDnsHostname, GetComputerNameExW, GetTickCount64, GlobalMemoryStatusEx,
        MEMORYSTATUSEX,
    };
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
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

    fn cpu_times() -> Option<CpuTimes> {
        let (mut idle, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: all three outputs are valid.
        let read = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        let value =
            |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
        (read != 0).then(|| CpuTimes {
            idle: value(idle),
            kernel: value(kernel),
            user: value(user),
        })
    }

    /// A session somebody is signed in to.
    struct Session {
        id: u32,
        user: String,
        active: bool,
    }

    fn sessions() -> Vec<Session> {
        let mut found = Vec::new();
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
                    found.extend(text(units).map(|user| Session {
                        id: session.SessionId,
                        user,
                        active: session.State == WTSActive,
                    }));
                    WTSFreeMemory(name.cast());
                }
            }
            WTSFreeMemory(sessions.cast());
        }
        found
    }

    fn users() -> Vec<String> {
        let users: std::collections::BTreeSet<String> =
            sessions().into_iter().map(|session| session.user).collect();
        users.into_iter().collect()
    }

    /// Show a message to everybody who is using this computer now. Windows
    /// shows the text as it is. Does not wait for anybody to close it.
    pub fn show_message(text: &str) -> Outcome {
        let active: Vec<u32> = sessions()
            .into_iter()
            .filter(|session| session.active)
            .map(|session| session.id)
            .collect();
        deliver(text, &active, message_box)
    }

    fn message_box(session: u32, text: &str) -> Outcome {
        let (title, text) = (wide(TITLE), wide(text));
        // Both lengths are in bytes and leave out the terminating null.
        let bytes = |text: &[u16]| ((text.len() - 1) * 2) as u32;
        let mut response = 0;
        // SAFETY: both texts are null-terminated and outlive the call, and
        // without waiting Windows does not use `response` afterwards.
        let sent = unsafe {
            WTSSendMessageW(
                null_mut(),
                session,
                title.as_ptr(),
                bytes(&title),
                text.as_ptr(),
                bytes(&text),
                MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND | MB_TOPMOST,
                0,
                &mut response,
                0,
            )
        };
        if sent == 0 {
            Outcome::Refused
        } else {
            Outcome::Shown
        }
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

    pub fn collect(cpu: &mut CpuUse) -> Details {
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
            cpu_percent: cpu.update(cpu_times()),
            memory_total: memory.map(|memory| memory.0),
            memory_available: memory.map(|memory| memory.1),
            disk_total: disk.map(|disk| disk.0),
            disk_available: disk.map(|disk| disk.1),
            users: users(),
            ssh: Some(ssh_state()),
            shows_messages: true,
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
    fn idle_time_is_not_counted_as_kernel_work() {
        let times = |idle, kernel, user| Some(CpuTimes { idle, kernel, user });
        let mut cpu = CpuUse::default();
        assert_eq!(cpu.update(times(100, 150, 50)), None);
        // 80 of the 100 units of kernel time were idle.
        assert_eq!(cpu.update(times(180, 250, 110)), Some(50.0));
        assert_eq!(cpu.update(times(180, 250, 110)), None);
        assert_eq!(cpu.update(times(0, 0, 0)), None);
        assert_eq!(cpu.update(None), None);
        assert_eq!(cpu.update(times(1, 1, 1)), None);
    }

    #[test]
    fn a_message_is_optional_in_the_servers_answer() {
        let parse = |text| serde_json::from_str::<Instructions>(text).unwrap().message;
        let old = r#"{"remote_access":true,"screen_registered":true}"#;
        assert!(parse(old).is_none());
        let new = r#"{"remote_access":true,"screen_registered":true,"message":{"id":"a","text":"<b>\n%PATH%"}}"#;
        assert_eq!(parse(new).unwrap().text, "<b>\n%PATH%");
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
