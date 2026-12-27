use crate::validation::validate_ip_address;
use serde::Serialize;

use std::process::Command;

fn read_interface_address(interface: &str) -> Option<(String, Option<String>)> {
    let output = Command::new("ip")
        .args(["addr", "show", interface])
        .output()
        .ok()?;

    let stdout = String::from_utf8_lossy(&output.stdout);

    for line in stdout.lines() {
        if line.contains("inet ") && !line.contains("inet6") {
            if let Some(ip_part) = line.split_whitespace().nth(1) {
                let mut parts = ip_part.split('/');
                if let Some(ip) = parts.next() {
                    let mask = parts
                        .next()
                        .and_then(|prefix| prefix.parse::<u32>().ok())
                        .map(cidr_to_netmask);
                    return Some((ip.to_string(), mask));
                }
            }
        }
    }

    None
}

pub fn get_interface_ip(interface: &str) -> Option<String> {
    read_interface_address(interface).map(|(ip, _)| ip)
}

/// Read address and netmask with a single `ip addr show` invocation.
pub fn get_interface_ip_and_mask(interface: &str) -> (Option<String>, Option<String>) {
    match read_interface_address(interface) {
        Some((ip, mask)) => (Some(ip), mask),
        None => (None, None),
    }
}

/// Check a proposed LAN address with iputils ARP probes. Reapplying an address
/// already present on the selected interface needs no probe.
pub async fn duplicate_ipv4(interface: &str, ip: &str) -> anyhow::Result<bool> {
    let check = async {
        let addresses = tokio::process::Command::new("ip")
            .args(["-o", "-4", "addr", "show", "dev", interface])
            .kill_on_drop(true)
            .output()
            .await?;
        anyhow::ensure!(
            addresses.status.success(),
            "could not read interface IPv4 addresses"
        );
        if interface_owns_ipv4(&String::from_utf8_lossy(&addresses.stdout), ip) {
            return Ok(false);
        }
        let version = tokio::process::Command::new("arping")
            .arg("-V")
            .kill_on_drop(true)
            .output()
            .await?;
        anyhow::ensure!(
            version.status.success()
                && String::from_utf8_lossy(&version.stdout).contains("arping from iputils"),
            "duplicate-address probing requires iputils arping"
        );
        let probe = tokio::process::Command::new("arping")
            .args(["-D", "-q", "-f", "-c", "2", "-w", "3", "-I", interface, ip])
            .kill_on_drop(true)
            .output()
            .await?;
        interpret_arp_probe(probe.status.code(), &probe.stderr)
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), check).await?
}

fn interface_owns_ipv4(addresses: &str, ip: &str) -> bool {
    addresses.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.nth(2) == Some("inet")
            && fields
                .next()
                .and_then(|cidr| cidr.split_once('/'))
                .is_some_and(|(local, _)| local == ip)
    })
}

fn interpret_arp_probe(code: Option<i32>, stderr: &[u8]) -> anyhow::Result<bool> {
    match (code, stderr.is_empty()) {
        (Some(0), true) => Ok(false),
        (Some(1), true) => Ok(true),
        _ => anyhow::bail!(
            "ARP probe could not run: {}",
            String::from_utf8_lossy(stderr).trim()
        ),
    }
}

#[cfg(test)]
#[test]
fn duplicate_probe_distinguishes_conflicts_from_command_failures() {
    let addresses = "2: eth0 inet 192.0.2.1/24 scope global eth0\n2: eth0 inet 192.0.2.10/24 scope global secondary eth0";
    assert!(interface_owns_ipv4(addresses, "192.0.2.10"));
    assert!(!interface_owns_ipv4(addresses, "192.0.2.100"));
    assert!(interpret_arp_probe(Some(1), b"").unwrap());
    assert!(!interpret_arp_probe(Some(0), b"").unwrap());
    assert!(interpret_arp_probe(Some(1), b"permission denied").is_err());
    assert!(interpret_arp_probe(Some(0), b"interface is down").is_err());
    assert!(interpret_arp_probe(None, b"").is_err());
}

fn cidr_to_netmask(prefix: u32) -> String {
    let mask: u32 = if prefix == 0 {
        0
    } else {
        0xFFFFFFFFu32 << (32 - prefix)
    };
    format!(
        "{}.{}.{}.{}",
        (mask >> 24) & 0xFF,
        (mask >> 16) & 0xFF,
        (mask >> 8) & 0xFF,
        mask & 0xFF
    )
}

pub fn get_gateway() -> Option<String> {
    let output = Command::new("ip")
        .args(["route", "show", "default"])
        .output()
        .ok()?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.lines().next().and_then(|line| {
        line.split_whitespace()
            .position(|s| s == "via")
            .and_then(|pos| line.split_whitespace().nth(pos + 1))
            .map(|s| s.to_string())
    })
}

pub fn get_dns() -> Vec<String> {
    // Try resolvectl first (modern systemd based systems)
    if let Ok(output) = Command::new("resolvectl").arg("status").output() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut dns_servers = Vec::new();
        for line in stdout.lines() {
            if line.trim().starts_with("DNS Servers:")
                || line.trim().starts_with("Current DNS Server:")
            {
                let parts: Vec<&str> = line
                    .split_whitespace()
                    .skip_while(|s| !s.contains('.'))
                    .collect();
                for part in parts {
                    if is_valid_ip(part) {
                        dns_servers.push(part.to_string());
                    }
                }
            }
        }
        if !dns_servers.is_empty() {
            // Deduplicate preserving order
            let mut unique_dns = Vec::new();
            for dns in dns_servers {
                if !unique_dns.contains(&dns) {
                    unique_dns.push(dns);
                }
            }
            return unique_dns;
        }
    }

    // Fallback to reading /etc/resolv.conf
    let content = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    content
        .lines()
        .filter(|l| l.starts_with("nameserver "))
        .filter_map(|l| l.split_whitespace().nth(1))
        .filter(|ip| *ip != "127.0.0.53") // Ignore systemd-resolved stub
        .map(|s| s.to_string())
        .collect()
}

#[derive(Debug, Clone, Serialize)]
pub struct InterfaceInfo {
    pub name: String,
    pub ip: Option<String>,
    pub mask: Option<String>,
}

pub fn get_domain() -> String {
    Command::new("hostname")
        .arg("-d")
        .output()
        .ok()
        .and_then(|o| {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        })
        .unwrap_or_else(|| "local".to_string())
}

pub fn list_interfaces() -> Vec<String> {
    let output = Command::new("ip").args(["link", "show"]).output().ok();

    match output {
        Some(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            stdout
                .lines()
                .filter(|l| l.contains(": ") && !l.starts_with(' '))
                .filter_map(|l| {
                    l.split(": ")
                        .nth(1)
                        .map(|s| s.split('@').next().unwrap_or(s).to_string())
                })
                .filter(|name| name != "lo")
                .collect()
        }
        None => Vec::new(),
    }
}

pub fn is_valid_ip(ip: &str) -> bool {
    validate_ip_address(ip).is_ok()
}

/// Consider a host reachable when a single ping succeeds.
///
/// Runs through tokio's process driver so async request handlers never block
/// on the ping timeout. Unreachable or malformed addresses count as offline.
pub async fn is_online(ip: &str) -> bool {
    if ip.is_empty() || ip == "N/A" {
        return false;
    }

    tokio::process::Command::new("ping")
        .args(["-c", "1", "-W", "1", ip])
        .output()
        .await
        .map(|output| output.status.success())
        .unwrap_or(false)
}

pub fn calculate_network(ip: &str, netmask: &str) -> anyhow::Result<String> {
    let ip_parts: Vec<u8> = ip
        .split('.')
        .map(|s| s.parse())
        .collect::<Result<Vec<_>, _>>()?;
    let mask_parts: Vec<u8> = netmask
        .split('.')
        .map(|s| s.parse())
        .collect::<Result<Vec<_>, _>>()?;

    if ip_parts.len() != 4 || mask_parts.len() != 4 {
        return Err(anyhow::anyhow!("Invalid IP or Netmask format"));
    }

    let network: Vec<String> = ip_parts
        .iter()
        .zip(mask_parts.iter())
        .map(|(ip, mask)| (ip & mask).to_string())
        .collect();

    Ok(network.join("."))
}

pub fn calculate_broadcast(ip: &str, netmask: &str) -> anyhow::Result<String> {
    let ip_parts: Vec<u8> = ip
        .split('.')
        .map(|s| s.parse())
        .collect::<Result<Vec<_>, _>>()?;
    let mask_parts: Vec<u8> = netmask
        .split('.')
        .map(|s| s.parse())
        .collect::<Result<Vec<_>, _>>()?;

    if ip_parts.len() != 4 || mask_parts.len() != 4 {
        return Err(anyhow::anyhow!("Invalid IP or Netmask format"));
    }

    let broadcast: Vec<String> = ip_parts
        .iter()
        .zip(mask_parts.iter())
        .map(|(ip, mask)| (ip | (!mask)).to_string())
        .collect();

    Ok(broadcast.join("."))
}
