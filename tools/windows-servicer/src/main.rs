//! Console entry point for the Diskless Manager Windows helper.
//!
//! The executable keeps its historical name and command contract because the
//! server, installers, prepared images, and WinPE scripts reference it. All
//! command handling lives in the shared library so the GUI binary uses the
//! same code.

#![cfg_attr(all(windows, feature = "gui"), windows_subsystem = "windows")]

fn main() {
    std::process::exit(diskless_windows_servicer::cli::run());
}
