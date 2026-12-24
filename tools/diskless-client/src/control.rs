//! Changes the server may ask for. Each one is a fixed command: nothing the
//! server sends is run or interpreted by a shell.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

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

pub fn power(request: PowerRequest) -> Result<()> {
    systemctl(&power_arguments(request)).map(drop)
}

fn power_arguments(request: PowerRequest) -> Vec<&'static str> {
    let mut arguments = vec!["--no-block"];
    if request.force {
        arguments.push("--force");
    }
    arguments.push(match request.action {
        PowerAction::Shutdown => "poweroff",
        PowerAction::Reboot => "reboot",
    });
    arguments
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SshState {
    Running,
    Stopped,
    NotInstalled,
}

/// Debian names the service `ssh`, others `sshd`; either can be started through
/// a socket instead.
const SSH_SERVICES: [&str; 2] = ["ssh.service", "sshd.service"];
const SSH_UNITS: [&str; 4] = ["ssh.socket", "sshd.socket", "ssh.service", "sshd.service"];

pub fn ssh_state() -> SshState {
    let installed = ["/usr/sbin/sshd", "/usr/bin/sshd"]
        .iter()
        .any(|path| Path::new(path).exists());
    if !installed {
        return SshState::NotInstalled;
    }
    // The exit status only tells about all units together.
    let output = Command::new("systemctl")
        .arg("is-active")
        .args(SSH_UNITS)
        .output();
    let running = output.is_ok_and(|output| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|state| state == "active")
    });
    if running {
        SshState::Running
    } else {
        SshState::Stopped
    }
}

/// Turn the SSH server on or off now and for later starts.
pub fn set_ssh(enabled: bool) -> Result<()> {
    if ssh_state() == SshState::NotInstalled {
        if !enabled {
            return Ok(());
        }
        bail!("OpenSSH server is not installed in this image");
    }
    let known = |unit: &&str| {
        Command::new("systemctl")
            .args(["cat", unit])
            .output()
            .is_ok_and(|output| output.status.success())
    };
    if enabled {
        let service = SSH_SERVICES
            .iter()
            .find(|unit| known(unit))
            .context("this image has no SSH service")?;
        systemctl(&["enable", "--now", service])?;
    } else {
        // Sockets first: a connection would start the service again.
        for unit in SSH_UNITS.iter().filter(|unit| known(unit)) {
            // An alias such as Debian's sshd.service cannot be disabled by that
            // name, but it can be stopped; the real unit is handled as well.
            systemctl(&["stop", unit])?;
            let _ = systemctl(&["disable", unit]);
        }
    }
    let expected = if enabled {
        SshState::Running
    } else {
        SshState::Stopped
    };
    ensure!(
        ssh_state() == expected,
        "the SSH service did not {}",
        if enabled { "start" } else { "stop" }
    );
    Ok(())
}

pub fn systemctl(arguments: &[&str]) -> Result<String> {
    let output = Command::new("systemctl")
        .args(arguments)
        .output()
        .context("could not run systemctl")?;
    ensure!(
        output.status.success(),
        "systemctl {} failed: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_power_actions_are_accepted() {
        let parse = |text| serde_json::from_str::<PowerRequest>(text);
        let request = parse(r#"{"action":"reboot","force":true}"#).unwrap();
        assert_eq!(
            power_arguments(request),
            ["--no-block", "--force", "reboot"]
        );
        let request = parse(r#"{"action":"shutdown"}"#).unwrap();
        assert_eq!(power_arguments(request), ["--no-block", "poweroff"]);
        assert!(parse(r#"{"action":"rm -rf /"}"#).is_err());
    }
}
