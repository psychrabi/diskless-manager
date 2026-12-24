//! The client's screen as a VNC server, sharing the protocol with the Linux
//! client in `tools/diskless-client`.
//!
//! Windows separates services from the desktop, so [`crate::windows_screen_service`]
//! starts this as a process of its own inside the session on the monitor.

mod capture;
mod desktop;
mod input;
#[path = "../../../diskless-client/src/screen/rfb.rs"]
mod rfb;
#[path = "../../../diskless-client/src/screen/server.rs"]
mod server;

use anyhow::{Context, Result};
use std::io::{BufRead, Read};
use std::net::Ipv4Addr;
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

/// Serve the screen to `allowed`. The first line of standard input is the
/// password, so that it never appears in the process list. The process ends
/// when standard input closes, so it never outlives the service.
pub fn run(allowed: Ipv4Addr, port: u16) -> Result<()> {
    let mut password = String::new();
    std::io::stdin().lock().read_line(&mut password)?;
    let password = password
        .trim_end()
        .as_bytes()
        .try_into()
        .ok()
        .context("the screen password must have eight characters")?;
    std::thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin().lock().by_ref(), &mut std::io::sink());
        std::process::exit(0);
    });
    // Without this Windows reports a scaled size and the picture is cut off.
    // SAFETY: a constant context, set before anything draws.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    server::serve(allowed, port, password)
}
