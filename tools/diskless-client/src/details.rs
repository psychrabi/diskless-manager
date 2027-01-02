//! What this computer reports about itself.

use crate::control::{self, SshState};
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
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
    /// Processor use since the previous report.
    pub cpu_percent: Option<f32>,
    pub temperature_celsius: Option<f32>,
    pub memory_total: Option<u64>,
    pub memory_available: Option<u64>,
    pub disk_total: Option<u64>,
    pub disk_available: Option<u64>,
    pub users: Vec<String>,
    /// For example `KDE (wayland)` or only `wayland`; absent while nobody is signed in.
    pub desktop: Option<String>,
    pub ssh: Option<SshState>,
    /// Tells the server that this version can show messages.
    pub shows_messages: bool,
}

fn read(path: impl AsRef<Path>) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Processor time since the start, in clock ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CpuTimes {
    busy: u64,
    total: u64,
}

/// The previous reading, which the next report is compared with.
#[derive(Default)]
pub struct CpuUse(Option<CpuTimes>);

impl CpuUse {
    /// Percentage since the previous call; the first one has nothing to compare.
    pub fn sample(&mut self) -> Option<f32> {
        let current = read("/proc/stat").and_then(|text| cpu_times(&text));
        let previous = std::mem::replace(&mut self.0, current);
        cpu_percent(previous?, current?)
    }
}

fn cpu_times(stat: &str) -> Option<CpuTimes> {
    let line = stat.lines().find_map(|line| line.strip_prefix("cpu "))?;
    // user nice system idle iowait irq softirq steal. Guest time follows, but
    // the kernel has already counted it in user and nice.
    let times: Vec<u64> = line
        .split_whitespace()
        .take(8)
        .map(|value| value.parse().ok())
        .collect::<Option<_>>()?;
    let total: u64 = times.iter().sum();
    let idle = times.get(3)? + times.get(4).unwrap_or(&0);
    Some(CpuTimes {
        busy: total - idle,
        total,
    })
}

fn cpu_percent(previous: CpuTimes, current: CpuTimes) -> Option<f32> {
    let total = current.total.checked_sub(previous.total)?;
    // The kernel may correct idle time downwards, so busy can exceed the total.
    let busy = current.busy.saturating_sub(previous.busy).min(total);
    (total > 0).then_some((busy as f64 * 100.0 / total as f64) as f32)
}

/// Sensor chips inside processors, before the mainboard's own zone.
const CPU_CHIPS: [&str; 6] = [
    "coretemp",
    "k10temp",
    "zenpower",
    "k8temp",
    "via_cputemp",
    "cpu_thermal",
];
const BOARD_CHIPS: [&str; 1] = ["acpitz"];

/// The warmest processor temperature. Disks and network cards have sensors as
/// well, which would be misleading here.
fn temperature(hwmon: &Path) -> Option<f32> {
    let chips: Vec<(String, std::path::PathBuf)> = fs::read_dir(hwmon)
        .ok()?
        .flatten()
        .filter_map(|entry| Some((read(entry.path().join("name"))?, entry.path())))
        .collect();
    let warmest = |names: &[&str]| {
        chips
            .iter()
            .filter(|(name, _)| names.contains(&name.as_str()))
            .filter_map(|(_, chip)| chip_temperature(chip))
            .max_by(f32::total_cmp)
    };
    warmest(&CPU_CHIPS).or_else(|| warmest(&BOARD_CHIPS))
}

fn chip_temperature(chip: &Path) -> Option<f32> {
    let sensors: Vec<(Option<String>, f32)> = fs::read_dir(chip)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name();
            let sensor = file.to_str()?.strip_suffix("_input")?;
            sensor.strip_prefix("temp")?;
            let celsius = read(entry.path())?.parse::<f32>().ok()? / 1000.0;
            // Sensors that are not connected report values such as 0 or -273.
            (celsius > 0.0 && celsius <= 150.0)
                .then(|| (read(chip.join(format!("{sensor}_label"))), celsius))
        })
        .collect();
    // AMD adds an offset to Tctl on some models, and then also reports Tdie.
    sensors
        .iter()
        .find(|(label, _)| label.as_deref() == Some("Tdie"))
        .map(|(_, celsius)| *celsius)
        .or_else(|| {
            sensors
                .iter()
                .map(|(_, celsius)| *celsius)
                .max_by(f32::total_cmp)
        })
}

pub fn collect(cpu: &mut CpuUse) -> Details {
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
        cpu_percent: cpu.sample(),
        temperature_celsius: temperature(Path::new("/sys/class/hwmon")),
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
        shows_messages: true,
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
pub struct Session {
    pub user: String,
    pub uid: Option<u32>,
    /// Whether it is the one on the monitor, not one in the background.
    pub active: bool,
    pub desktop: Option<String>,
}

pub fn sessions() -> Vec<Session> {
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
                "User",
                "-p",
                "Active",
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
        uid: value("User").and_then(|uid| uid.parse().ok()),
        active: value("Active") == Some("yes"),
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
    fn processor_use_is_the_busy_share_between_two_readings() {
        // Guest time (the last two values) is already part of user and nice.
        let first = cpu_times("cpu  100 0 50 800 50 0 0 0 90 0\ncpu0 1 1 1 1\n").unwrap();
        assert_eq!(
            first,
            CpuTimes {
                busy: 150,
                total: 1000
            }
        );
        let second = cpu_times("cpu  140 0 60 840 60 0 0 0 130 0\n").unwrap();
        assert_eq!(cpu_percent(first, second), Some(50.0));
        assert_eq!(cpu_percent(first, first), None);
        assert_eq!(cpu_percent(second, first), None);
        assert_eq!(cpu_times("cpu  1 2 x 4\n"), None);
        assert_eq!(cpu_times("intr 1\n"), None);
    }

    #[test]
    fn the_processors_own_sensor_is_preferred() {
        let mut nonce = [0; 8];
        getrandom::getrandom(&mut nonce).unwrap();
        let root = std::env::temp_dir().join(format!(
            "diskless-client-hwmon-{:x}",
            u64::from_ne_bytes(nonce)
        ));
        let chip = |index: u32, name: &str, sensors: &[(&str, &str)]| {
            let path = root.join(format!("hwmon{index}"));
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("name"), format!("{name}\n")).unwrap();
            for (number, (label, value)) in sensors.iter().enumerate() {
                fs::write(path.join(format!("temp{number}_label")), label).unwrap();
                fs::write(path.join(format!("temp{number}_input")), value).unwrap();
            }
        };
        assert_eq!(temperature(&root), None);
        chip(0, "nvme", &[("Composite", "70000")]);
        let only_disk = temperature(&root);
        chip(1, "acpitz", &[("", "27800")]);
        let board = temperature(&root);
        chip(2, "k10temp", &[("Tctl", "80000"), ("Tdie", "60000")]);
        let amd = temperature(&root);
        chip(3, "coretemp", &[("Core 0", "64500"), ("Core 1", "-273000")]);
        let warmest = temperature(&root);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            (only_disk, board, amd, warmest),
            (None, Some(27.8), Some(60.0), Some(64.5))
        );
    }

    #[test]
    fn only_people_count_as_signed_in() {
        let person = "Name=sam\nUser=1000\nActive=yes\nClass=user\nType=wayland\nDesktop=KDE\n";
        assert_eq!(
            session(person),
            Some(Session {
                user: "sam".into(),
                uid: Some(1000),
                active: true,
                desktop: Some("KDE (wayland)".into())
            })
        );
        let terminal = "Name=sam\nClass=user\nType=tty\nDesktop=\n";
        assert_eq!(session(terminal).unwrap().desktop, None);
        assert_eq!(session("Name=sddm\nClass=greeter\nType=wayland\n"), None);
    }
}
