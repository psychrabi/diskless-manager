//! Installs the service on the computer it runs on. The server writes the same
//! files into an image that is not running; see `linux_client_tools.rs`.

use crate::control::systemctl;
use anyhow::{ensure, Context, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const PROGRAM: &str = "/usr/local/bin/diskless-client";
const UNIT: &str = "/etc/systemd/system/diskless-client.service";
const UNIT_TEXT: &str = include_str!("../diskless-client.service");
const SERVICE: &str = "diskless-client.service";
pub const CONFIG: &str = "/etc/diskless-client.json";

pub fn install(server: &str, start: bool) -> Result<()> {
    require_root()?;
    let server = check_server(server)?;
    let config = serde_json::json!({ "server_url": server });
    let current = std::env::current_exe().context("could not find this program's file")?;
    if current != Path::new(PROGRAM) {
        // A running program cannot be overwritten, but it can be replaced.
        let staged = format!("{PROGRAM}.new");
        fs::create_dir_all("/usr/local/bin")?;
        fs::copy(&current, &staged).with_context(|| format!("could not write {staged}"))?;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
        fs::rename(&staged, PROGRAM)?;
    }
    for (path, text) in [(UNIT, UNIT_TEXT), (CONFIG, &config.to_string())] {
        fs::write(path, text).with_context(|| format!("could not write {path}"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
    }
    // Only SELinux systems have the program, and only they need it.
    let _ = Command::new("restorecon")
        .args([PROGRAM, UNIT, CONFIG])
        .status();
    if start {
        systemctl(&["daemon-reload"])?;
    }
    systemctl(&["enable", SERVICE])?;
    if start {
        systemctl(&["restart", SERVICE])?;
    }
    println!("Diskless Client is installed and reports to {server}");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    require_root()?;
    systemctl(&["disable", "--now", SERVICE])?;
    for path in [UNIT, CONFIG, PROGRAM] {
        match fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| format!("could not remove {path}"))
            }
            _ => {}
        }
    }
    systemctl(&["daemon-reload"])?;
    println!("Diskless Client was removed");
    Ok(())
}

fn require_root() -> Result<()> {
    ensure!(
        rustix::process::geteuid().is_root(),
        "run this command with sudo"
    );
    Ok(())
}

fn check_server(server: &str) -> Result<&str> {
    let server = server.trim_end_matches('/');
    ensure!(
        server
            .strip_prefix("http://")
            .is_some_and(|host| !host.is_empty() && !host.contains(['/', ' ', '@'])),
        "the server address must look like http://192.0.2.1:4237"
    );
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_address_is_checked() {
        assert_eq!(
            check_server("http://192.0.2.1:4237/").unwrap(),
            "http://192.0.2.1:4237"
        );
        for invalid in ["192.0.2.1", "ftp://x", "http://", "http://a/b"] {
            assert!(check_server(invalid).is_err(), "{invalid}");
        }
    }
}
