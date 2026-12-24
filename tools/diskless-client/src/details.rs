//! What this computer reports about itself.

use crate::control::{self, SshState};
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::process::Command;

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
    pub load: Option<f32>,
    pub memory_total: Option<u64>,
    pub memory_available: Option<u64>,
    pub disk_total: Option<u64>,
    pub disk_available: Option<u64>,
    pub users: Vec<String>,
    /// For example `KDE (wayland)` or only `wayland`; absent while nobody is signed in.
    pub desktop: Option<String>,
    pub ssh: Option<SshState>,
}

fn read(path: &str) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

pub fn collect() -> Details {
    let memory = read("/proc/meminfo").unwrap_or_default();
    let disk = rustix::fs::statvfs("/").ok();
    let sessions = sessions();
    Details {
        hostname: read("/proc/sys/kernel/hostname"),
        os: read("/etc/os-release").and_then(|text| os_name(&text)),
        kernel: read("/proc/sys/kernel/osrelease"),
        architecture: std::env::consts::ARCH.into(),
        uptime_seconds: read("/proc/uptime").and_then(|text| text.split('.').next()?.parse().ok()),
        processor: read("/proc/cpuinfo").and_then(|text| processor(&text)),
        threads: std::thread::available_parallelism().ok().map(Into::into),
        load: read("/proc/loadavg").and_then(|text| text.split(' ').next()?.parse().ok()),
        memory_total: memory_value(&memory, "MemTotal"),
        memory_available: memory_value(&memory, "MemAvailable"),
        disk_total: disk.as_ref().map(|disk| disk.f_blocks * disk.f_frsize),
        disk_available: disk.map(|disk| disk.f_bavail * disk.f_frsize),
        users: sessions
            .iter()
            .map(|session| session.user.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        desktop: sessions.into_iter().find_map(|session| session.desktop),
        ssh: Some(control::ssh_state()),
    }
}

fn os_name(os_release: &str) -> Option<String> {
    let value = |key: &str| {
        os_release.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix('=')?;
            Some(value.trim_matches(['"', '\'']).to_owned())
        })
    };
    value("PRETTY_NAME").or_else(|| value("NAME"))
}

fn processor(cpuinfo: &str) -> Option<String> {
    let line = cpuinfo
        .lines()
        .find(|line| line.starts_with("model name"))?;
    Some(line.split_once(':')?.1.trim().to_owned())
}

/// A `/proc/meminfo` value in bytes.
fn memory_value(meminfo: &str, key: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib * 1024)
}

#[derive(Debug, PartialEq, Eq)]
struct Session {
    user: String,
    desktop: Option<String>,
}

fn sessions() -> Vec<Session> {
    let loginctl = |arguments: &[&str]| {
        let output = Command::new("loginctl").args(arguments).output().ok()?;
        String::from_utf8(output.stdout).ok()
    };
    let list = loginctl(&["list-sessions", "--no-legend"]).unwrap_or_default();
    list.lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter_map(|id| {
            loginctl(&[
                "show-session",
                id,
                "-p",
                "Name",
                "-p",
                "Class",
                "-p",
                "Type",
                "-p",
                "Desktop",
            ])
        })
        .filter_map(|properties| session(&properties))
        .collect()
}

/// A person's session. The sign-in screen and services have sessions as well.
fn session(properties: &str) -> Option<Session> {
    let value = |key: &str| {
        properties
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
            .filter(|value| !value.is_empty())
    };
    if value("Class") != Some("user") {
        return None;
    }
    let kind = value("Type").filter(|kind| matches!(*kind, "wayland" | "x11"));
    Some(Session {
        user: value("Name")?.to_owned(),
        desktop: kind.map(|kind| match value("Desktop") {
            Some(name) => format!("{name} ({kind})"),
            // Automatic sign-in may not say which desktop it started.
            None => kind.to_owned(),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_files_are_parsed() {
        let release = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 26.10\"\nID=ubuntu\n";
        assert_eq!(os_name(release).as_deref(), Some("Ubuntu 26.10"));
        assert_eq!(os_name("NAME=Arch\n").as_deref(), Some("Arch"));
        let memory = "MemTotal:       16000 kB\nMemAvailable:    8000 kB\n";
        assert_eq!(memory_value(memory, "MemTotal"), Some(16_384_000));
        assert_eq!(memory_value(memory, "SwapTotal"), None);
        let cpu = "processor\t: 0\nmodel name\t: Example CPU 9000\n";
        assert_eq!(processor(cpu).as_deref(), Some("Example CPU 9000"));
    }

    #[test]
    fn only_people_count_as_signed_in() {
        let person = "Name=sam\nClass=user\nType=wayland\nDesktop=KDE\n";
        assert_eq!(
            session(person),
            Some(Session {
                user: "sam".into(),
                desktop: Some("KDE (wayland)".into())
            })
        );
        let terminal = "Name=sam\nClass=user\nType=tty\nDesktop=\n";
        assert_eq!(session(terminal).unwrap().desktop, None);
        assert_eq!(session("Name=sddm\nClass=greeter\nType=wayland\n"), None);
    }
}
