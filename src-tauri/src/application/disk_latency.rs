//! Short disk response times while clients run over NVMe/TCP.
//!
//! An idle CPU core sleeps between requests, and waking it from a deep state
//! can take longer than serving a small read. Light sleep costs some power, so
//! it is requested only while NVMe clients are connected. It made small iSCSI
//! requests slower in tests, so a connected iSCSI client turns it off.

use crate::infrastructure::nvmeof::NVMET_TCP_PORT;
use std::{fs::File, io::Write, process::Command, time::Duration};
use tokio::sync::watch;

const CHECK_INTERVAL: Duration = Duration::from_secs(10);
/// Longest wake-up time accepted, in microseconds.
const MAX_WAKE_MICROSECONDS: i32 = 20;

/// The kernel honours the limit for as long as the file stays open.
fn limit_sleep() -> std::io::Result<File> {
    let mut file = File::options().write(true).open("/dev/cpu_dma_latency")?;
    file.write_all(&MAX_WAKE_MICROSECONDS.to_ne_bytes())?;
    Ok(file)
}

/// Whether an `ss -Htn` listing of both disk ports shows NVMe clients only.
fn only_nvme(connections: &str) -> bool {
    let mut ports = connections.lines().filter_map(|line| {
        let local = line.split_whitespace().nth(2)?;
        local.rsplit_once(':')?.1.parse::<u16>().ok()
    });
    ports
        .next()
        .is_some_and(|first| first == NVMET_TCP_PORT && ports.all(|port| port == NVMET_TCP_PORT))
}

fn limit_wanted(iscsi_port: u16) -> std::io::Result<bool> {
    let output = Command::new("ss")
        .args(["-Htn", "state", "established"])
        .arg(format!(
            "( sport = :{NVMET_TCP_PORT} or sport = :{iscsi_port} )"
        ))
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other("ss failed"));
    }
    Ok(only_nvme(&String::from_utf8_lossy(&output.stdout)))
}

/// Hold the limit while only NVMe clients are connected, until shutdown.
pub async fn run(iscsi_port: u16, mut shutdown: watch::Receiver<bool>) {
    let mut limit = None;
    let mut interval = tokio::time::interval(CHECK_INTERVAL);
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = shutdown.changed() => return,
        }
        match tokio::task::spawn_blocking(move || limit_wanted(iscsi_port)).await {
            Ok(Ok(false)) => limit = None,
            Ok(Ok(true)) if limit.is_none() => match limit_sleep() {
                Ok(file) => limit = Some(file),
                Err(error) => {
                    tracing::warn!(
                        "cannot limit CPU sleep; small NVMe requests will be slower: {error}"
                    );
                    return;
                }
            },
            // Keep the current state when the connections are unknown.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::only_nvme;

    #[test]
    fn the_limit_needs_nvme_clients_and_no_iscsi_client() {
        let nvme = "0 0 192.0.2.1:4420 192.0.2.10:49664\n";
        let iscsi = "0 0 192.0.2.1:3260 192.0.2.11:49665\n";
        assert!(only_nvme(nvme));
        assert!(!only_nvme(""));
        assert!(!only_nvme(iscsi));
        assert!(!only_nvme(&format!("{nvme}{iscsi}")));
        assert!(!only_nvme(&format!("{iscsi}{nvme}")));
    }
}
