use std::{fs, future::Future, path::Path, time::Duration};
use tokio::{sync::Mutex, time::Instant};

use axum::{extract::State, Json};
use serde::Serialize;

use crate::state::AppState;

#[derive(Clone, Serialize)]
pub struct SystemHealth {
    cpu_percent: Option<f64>,
    load_averages: Option<[f64; 3]>,
    memory_percent: Option<f64>,
    temperatures: Vec<Temperature>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct Temperature {
    chip: String,
    label: String,
    celsius: f64,
}

#[derive(Default)]
pub struct HealthCache(Mutex<Option<(Instant, SystemHealth)>>);

impl HealthCache {
    async fn get(&self, sample: impl Future<Output = SystemHealth>) -> SystemHealth {
        let mut cached = self.0.lock().await;
        if let Some((measured, snapshot)) = &*cached {
            if measured.elapsed() < Duration::from_millis(1500) {
                return snapshot.clone();
            }
        }
        let snapshot = sample.await;
        *cached = Some((Instant::now(), snapshot.clone()));
        snapshot
    }
}

/// Report a short-lived shared health snapshot with unavailable readings as null.
pub async fn get_system_health(State(state): State<AppState>) -> Json<SystemHealth> {
    Json(state.health_cache.get(sample_health()).await)
}

async fn sample_health() -> SystemHealth {
    let cpu = async {
        let first = tokio::fs::read_to_string("/proc/stat").await.ok()?;
        let first = cpu_sample(&first)?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let second = tokio::fs::read_to_string("/proc/stat").await.ok()?;
        cpu_percent(first, cpu_sample(&second)?)
    };
    let (cpu_percent, load, memory, temperatures) = tokio::join!(
        cpu,
        tokio::fs::read_to_string("/proc/loadavg"),
        tokio::fs::read_to_string("/proc/meminfo"),
        tokio::task::spawn_blocking(|| temperatures(Path::new("/sys/class/hwmon"))),
    );
    let temperatures = temperatures.unwrap_or_else(|error| {
        tracing::warn!(%error, "hwmon reader failed");
        Vec::new()
    });
    SystemHealth {
        cpu_percent,
        load_averages: load.ok().as_deref().and_then(load_averages),
        memory_percent: memory.ok().as_deref().and_then(memory_percent),
        temperatures,
    }
}

fn cpu_sample(text: &str) -> Option<[u64; 8]> {
    let mut fields = text
        .lines()
        .find_map(|line| line.strip_prefix("cpu "))?
        .split_whitespace();
    let mut counters = [0; 8];
    // Guest and guest_nice already appear in user and nice.
    for counter in &mut counters {
        *counter = fields.next()?.parse().ok()?;
    }
    Some(counters)
}

fn cpu_percent(first: [u64; 8], second: [u64; 8]) -> Option<f64> {
    let mut total = 0.0;
    let mut idle = 0.0;
    for (index, (before, after)) in first.into_iter().zip(second).enumerate() {
        let delta = after.checked_sub(before)? as f64;
        total += delta;
        if index == 3 || index == 4 {
            idle += delta;
        }
    }
    (total > 0.0).then_some(100.0 * (total - idle) / total)
}

fn load_averages(text: &str) -> Option<[f64; 3]> {
    let mut fields = text.split_whitespace();
    let mut loads = [0.0; 3];
    for load in &mut loads {
        *load = fields
            .next()?
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0)?;
    }
    Some(loads)
}

fn memory_percent(text: &str) -> Option<f64> {
    let total = super::system::meminfo_kib(text, "MemTotal").filter(|total| *total > 0)?;
    let available = super::system::meminfo_kib(text, "MemAvailable")?;
    Some(100.0 * total.checked_sub(available)? as f64 / total as f64)
}

fn temperatures(root: &Path) -> Vec<Temperature> {
    let mut sensors = Vec::new();
    for directory in fs::read_dir(root).into_iter().flatten().flatten() {
        let path = directory.path();
        let Ok(chip) = fs::read_to_string(path.join("name")) else {
            continue;
        };
        for entry in fs::read_dir(&path).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(channel) = name.to_str().and_then(|name| name.strip_suffix("_input")) else {
                continue;
            };
            let Some(index) = channel.strip_prefix("temp") else {
                continue;
            };
            if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            let Some(value) = fs::read_to_string(entry.path())
                .ok()
                .and_then(|reading| reading.trim().parse::<i64>().ok())
            else {
                continue;
            };
            let label = fs::read_to_string(path.join(format!("{channel}_label")))
                .ok()
                .filter(|label| !label.trim().is_empty());
            sensors.push(Temperature {
                chip: chip.trim().to_owned(),
                label: label.as_deref().map_or(channel, str::trim).to_owned(),
                celsius: value as f64 / 1000.0,
            });
        }
    }
    sensors.sort_by(|a, b| (&a.chip, &a.label).cmp(&(&b.chip, &b.label)));
    sensors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_viewers_share_one_sample_until_it_expires() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = HealthCache::default();
        let samples = AtomicUsize::new(0);
        let sample = || async {
            let count = samples.fetch_add(1, Ordering::Relaxed) + 1;
            tokio::task::yield_now().await;
            SystemHealth {
                cpu_percent: Some(count as f64),
                load_averages: None,
                memory_percent: None,
                temperatures: Vec::new(),
            }
        };
        let (first, second) = tokio::join!(cache.get(sample()), cache.get(sample()));
        assert_eq!(first.cpu_percent, Some(1.0));
        assert_eq!(second.cpu_percent, first.cpu_percent);
        cache.0.lock().await.as_mut().unwrap().0 -= Duration::from_secs(2);
        assert_eq!(cache.get(sample()).await.cpu_percent, Some(2.0));
    }

    #[test]
    fn cpu_uses_aggregate_deltas_without_counting_guest_twice() {
        let first = cpu_sample("cpu 100 0 0 100 10 0 0 0 30 0\ncpu0 9").unwrap();
        let second = cpu_sample("cpu 120 0 0 120 20 0 0 0 45 0").unwrap();
        assert_eq!(cpu_percent(first, second), Some(40.0));
        assert_eq!(cpu_percent(first, first), None);
        assert_eq!(cpu_percent(second, first), None);
        assert_eq!(cpu_sample("cpu0 1 2 3 4 5 6 7 8"), None);
    }

    #[test]
    fn distinguishes_missing_counters_from_zero_use() {
        assert_eq!(
            load_averages("0.00 0.25 1.00 1/42 57"),
            Some([0.0, 0.25, 1.0])
        );
        assert_eq!(load_averages("NaN 0 0"), None);
        assert_eq!(
            memory_percent("MemTotal: 100 kB\nMemAvailable: 80 kB"),
            Some(20.0)
        );
        assert_eq!(memory_percent("MemTotal: 100 kB"), None);
    }

    #[test]
    fn reads_hwmon_channels_and_skips_unreadable_values() {
        let root = tempfile::tempdir().unwrap();
        assert!(temperatures(root.path()).is_empty());
        let hwmon = root.path().join("hwmon0");
        fs::create_dir(&hwmon).unwrap();
        for (file, value) in [
            ("name", "coretemp\n"),
            ("temp1_label", "Package id 0\n"),
            ("temp1_input", "42500\n"),
            ("temp2_input", "-500\n"),
            ("temp3_input", "missing"),
            ("power1_input", "42000"),
        ] {
            fs::write(hwmon.join(file), value).unwrap();
        }
        let sensors = temperatures(root.path());
        assert_eq!(sensors.len(), 2);
        assert_eq!(
            sensors[0],
            Temperature {
                chip: "coretemp".into(),
                label: "Package id 0".into(),
                celsius: 42.5,
            }
        );
        assert_eq!(sensors[1].label, "temp2");
        assert_eq!(sensors[1].celsius, -0.5);
    }
}
