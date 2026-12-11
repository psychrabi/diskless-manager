//! Graphical entry point for the Diskless Manager Windows client.
//!
//! This binary exists so the worker window can be launched, pinned, and
//! packaged independently of the console/service executable.

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    #[cfg(all(windows, any(feature = "gui", feature = "winpe")))]
    {
        // The console executable owns the command-line contract, including
        // service registration; accepting commands here would register the
        // GUI binary as the service host.
        if std::env::args_os().len() > 1 {
            eprintln!(
                "diskless-windows-servicer-gui takes no arguments; use diskless-windows-servicer.exe for commands and service registration"
            );
            std::process::exit(2);
        }
        if let Err(error) = diskless_windows_servicer::gui::run() {
            show_error(&format!("GUI failed: {error:#}"));
            std::process::exit(1);
        }
    }

    #[cfg(not(all(windows, any(feature = "gui", feature = "winpe"))))]
    {
        eprintln!(
            "diskless-windows-servicer-gui requires a Windows build with the gui or winpe feature"
        );
        std::process::exit(1);
    }
}

#[cfg(all(windows, any(feature = "gui", feature = "winpe")))]
fn show_error(message: &str) {
    use std::ptr::null_mut;
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR};

    let text = message.encode_utf16().chain([0]).collect::<Vec<_>>();
    let title = windows_sys::core::w!("Diskless Manager Windows Client");
    // Win32 reads both terminated strings synchronously.
    unsafe { MessageBoxW(null_mut(), text.as_ptr(), title, MB_ICONERROR) };
}
