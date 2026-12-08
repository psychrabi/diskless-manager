//! Graphical entry point for the Diskless Manager Windows client.
//!
//! This binary exists so the worker window can be launched, pinned, and
//! packaged independently of the console/service executable.

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    #[cfg(all(windows, feature = "gui"))]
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
            eprintln!("GUI failed: {error:#}");
            std::process::exit(1);
        }
    }

    #[cfg(not(all(windows, feature = "gui")))]
    {
        eprintln!("diskless-windows-servicer-gui requires a Windows build with the gui feature");
        std::process::exit(1);
    }
}
