//! Shared library behind the Diskless Manager Windows helper binaries.
//!
//! `diskless-windows-servicer` is the console binary: it serves the server's
//! SSH servicing protocol, hosts the Windows services, and provides the WinPE
//! entry points. `diskless-windows-servicer-gui` opens the operator window.
//! Both link this library so capabilities, reporting contracts, and servicing
//! code cannot drift.
//!
//! Servicing requests are JSON on stdin and responses are versioned JSON on
//! stdout; see [`cli`] for the command list.

pub mod cli;
pub mod service_config;

#[cfg(all(windows, feature = "gui"))]
pub mod gui;
#[cfg(all(windows, feature = "winpe", not(feature = "gui")))]
#[path = "winpe_gui.rs"]
pub mod gui;

#[cfg(all(windows, any(feature = "gui", feature = "winpe")))]
mod command_prompt;

#[cfg(any(windows, test))]
#[path = "../../../src-tauri/src/infrastructure/pxe/ibft.rs"]
mod ibft;
#[cfg(windows)]
#[path = "../../../src-tauri/src/domain/network_diagnostics.rs"]
mod network_diagnostics;
#[cfg(windows)]
mod windows_backup_privilege;
#[path = "../../../src-tauri/src/infrastructure/pxe/windows_boot_arming.rs"]
mod windows_boot_arming;
#[cfg(any(windows, test))]
mod windows_boot_gateway;
mod windows_client_report;
#[path = "../../../src-tauri/src/infrastructure/pxe/windows_driver_injection.rs"]
mod windows_driver_injection;
mod windows_gpt_identity;
#[path = "../../../src-tauri/src/infrastructure/pxe/windows_inf.rs"]
mod windows_inf;
#[path = "../../../src-tauri/src/infrastructure/pxe/windows_iscsi_servicing.rs"]
mod windows_iscsi_servicing;
mod windows_local_boot;
#[path = "../../../src-tauri/src/infrastructure/pxe/windows_nexboot_adaptation.rs"]
mod windows_nexboot_adaptation;
#[path = "../../../src-tauri/src/infrastructure/pxe/windows_personalization.rs"]
mod windows_personalization;
// The screen service that uses most of it exists only on Windows.
#[cfg_attr(not(windows), allow(dead_code))]
mod windows_remote_console;
#[path = "../../../src-tauri/src/infrastructure/pxe/windows_volume_safety.rs"]
mod windows_volume_safety;
#[cfg(any(windows, test))]
mod winpe_boot_nic;
#[cfg(any(windows, test))]
mod winpe_inventory;

#[cfg_attr(not(windows), allow(dead_code))]
#[path = "../../diskless-client/src/received.rs"]
mod received;
#[cfg(windows)]
mod screen;
mod windows_agent_service;
// Checking in is done by the screen service, which exists only on Windows.
#[cfg_attr(not(windows), allow(dead_code))]
mod windows_check_in;
#[cfg(windows)]
mod windows_event_log;
#[cfg(windows)]
mod windows_report_service;
#[cfg(windows)]
mod windows_screen_service;

#[path = "../../../src-tauri/src/infrastructure/pxe/windows_image_preparation.rs"]
mod windows_image_preparation;

pub use windows_boot_arming::{WindowsBootArmConfig, WindowsBootArmResult, WindowsBootArmer};
pub use windows_driver_injection::WindowsDriverInjector;

use serde::Serialize;
use std::io::{Read, Write};
use windows_image_preparation::{
    servicing_available as windows_servicing_available, WindowsImagePreparationRequest,
    WindowsImagePreparationResult,
};

pub const PROTOCOL_VERSION: u32 = 5;
/// Deployed helper version, surfaced through `capabilities` and the `version`
/// verb so an administrator can compare installations. Updates flow through
/// re-running `install-client.ps1`; the helper never downloads executables
/// from the server.
pub const HELPER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
pub const DEFAULT_REPORT_CONFIG: &str = r"C:\ProgramData\Diskless Manager\client-report.json";

/// Compile-time build stamp (Unix seconds, UTC) emitted by `build.rs`.
pub fn build_date() -> String {
    windows_client_report::format_utc(env!("DM_BUILD_UNIX").parse().unwrap_or(0))
}

/// Capability payload reported to the server and displayed by the GUI. The GUI
/// reuses this constructor so the two surfaces cannot drift.
#[derive(Debug, Serialize)]
pub struct WindowsServicerCapabilities {
    pub protocol_version: u32,
    pub version: &'static str,
    pub platform: &'static str,
    pub available: bool,
    pub elevated: bool,
    pub iscsi_volume_servicing: bool,
    pub volume_safety: bool,
    pub nexboot_boot_time: bool,
    pub wim_updates: bool,
    pub nic_collection: bool,
    pub local_nic_installation: bool,
    pub personalization: bool,
    pub local_boot_preparation: bool,
}

pub fn capabilities() -> WindowsServicerCapabilities {
    WindowsServicerCapabilities {
        protocol_version: PROTOCOL_VERSION,
        version: HELPER_VERSION,
        platform: std::env::consts::OS,
        available: windows_servicing_available(),
        elevated: is_elevated(),
        iscsi_volume_servicing: cfg!(windows),
        volume_safety: cfg!(windows),
        nexboot_boot_time: cfg!(windows),
        wim_updates: cfg!(windows),
        nic_collection: cfg!(windows),
        local_nic_installation: cfg!(windows),
        personalization: cfg!(windows),
        local_boot_preparation: cfg!(windows),
    }
}

pub(crate) fn read_request() -> anyhow::Result<Vec<u8>> {
    let mut stdin = std::io::stdin().take(MAX_REQUEST_BYTES + 1);
    let mut payload = Vec::new();
    stdin.read_to_end(&mut payload)?;
    if payload.len() as u64 > MAX_REQUEST_BYTES {
        anyhow::bail!("servicing request exceeds {} bytes", MAX_REQUEST_BYTES);
    }
    if payload.is_empty() {
        anyhow::bail!("servicing request JSON is required on stdin");
    }
    Ok(payload)
}

pub(crate) fn write_json(value: &impl Serialize) -> std::io::Result<()> {
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    serde_json::to_writer(&mut output, value).map_err(std::io::Error::other)?;
    output.write_all(b"\n")?;
    output.flush()
}

pub(crate) fn report_output_error(error: std::io::Error) -> i32 {
    eprintln!("failed to write response: {error}");
    1
}

/// A command without its own console window. The graphical tool has no console,
/// so Windows would otherwise open one for every child process.
pub(crate) fn background_command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut command = std::process::Command::new(program);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut command,
        windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
    );
    command
}

pub(crate) fn is_elevated() -> bool {
    #[cfg(windows)]
    {
        let output = match background_command("whoami.exe")
            .args(["/groups", "/fo", "csv", "/nh"])
            .output()
        {
            Ok(output) if output.status.success() => output,
            _ => return false,
        };

        let groups = String::from_utf8_lossy(&output.stdout).to_ascii_uppercase();
        // High Mandatory Level and System Mandatory Level respectively.
        groups.contains("S-1-16-12288") || groups.contains("S-1-16-16384")
    }

    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod gui_contract_tests {
    /// The GUI must display the shared capability payload instead of a
    /// hand-built stale copy (it once reported protocol version 3).
    #[test]
    fn gui_capabilities_come_from_the_shared_helper() {
        let source = include_str!("gui.rs");
        assert!(source.contains("crate::capabilities()"));
        assert!(!source.contains("protocol_version"));
    }

    /// The GUI must save the complete ReporterConfig contract instead of a
    /// hand-built JSON subset (it once reset export_package to false) and must
    /// load the on-disk configuration at startup.
    #[test]
    fn gui_uses_the_reporter_config_contract() {
        let source = include_str!("gui.rs");
        assert!(source.contains("ReporterConfig {"));
        assert!(source.contains("ReporterConfig::load"));
        assert!(!source.contains(r#""export_package""#));
    }
}
