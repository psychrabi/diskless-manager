//! Diskless Client for Linux.
//!
//! A service on a computer that runs from a Diskless Manager network disk. It
//! reports the computer's details, shuts down or restarts on request, turns SSH
//! on or off, shows messages from the administrator, and shows the screen on the
//! server's Remote page.

mod control;
mod details;
mod install;
mod message;
mod received;
mod screen;
mod service;

use anyhow::{bail, Context, Result};
use std::io::BufRead;

const USAGE: &str = "Diskless Client

Usage:
  diskless-client install --server URL [--no-start]
        Install or update the service on this computer. URL is the server's
        client address, for example http://192.0.2.1:4237.
  diskless-client uninstall
        Remove the service.
  diskless-client status
        Print what is reported to the server.
  diskless-client version";

fn main() -> Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    match arguments[..] {
        ["run"] => service::run(),
        ["install", "--server", url] => install::install(url, true),
        ["install", "--server", url, "--no-start"] => install::install(url, false),
        ["uninstall"] => install::uninstall(),
        ["status"] => {
            let mut cpu = details::CpuUse::default();
            cpu.sample();
            std::thread::sleep(std::time::Duration::from_millis(500));
            let details = details::collect(&mut cpu);
            println!("{}", serde_json::to_string_pretty(&details)?);
            Ok(())
        }
        ["version"] => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        // Started by the service, which writes the password to standard input
        // so that it never appears in the process list.
        ["screen", allowed, port] => {
            let mut password = String::new();
            std::io::stdin().lock().read_line(&mut password)?;
            let password = password
                .trim_end()
                .as_bytes()
                .try_into()
                .ok()
                .context("the screen password must have eight characters")?;
            screen::serve(allowed.parse()?, port.parse()?, password)
        }
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}
