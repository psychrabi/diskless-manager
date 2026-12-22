//! Default gateway for a Windows client booted from iSCSI.
//!
//! The boot script hides the gateway from firmware, because Windows would send
//! its iSCSI traffic through it. Windows keeps the firmware's address on the
//! boot NIC, so it starts without a default route and has no internet access.
//! At each boot the reporter asks the server for the gateway and adds the
//! route. The disk is on the client's own subnet, so its traffic never uses
//! this route. The route is not persistent and never reaches a captured image.

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::net::Ipv4Addr;

/// The server's network settings for this client. It answers only requests
/// from the address reserved for the MAC.
#[derive(Deserialize)]
struct NetConfig {
    ip: Ipv4Addr,
    gateway: Ipv4Addr,
}

/// Whether `route print -4` lists an active default route on `address`. Only
/// the numeric columns are read: headings and "On-link" are translated. A
/// persistent route has no interface column, so it is not matched here.
fn has_default_route(table: &str, address: Ipv4Addr) -> bool {
    let address = address.to_string();
    table.lines().any(|line| {
        let columns: Vec<&str> = line.split_whitespace().collect();
        columns.len() == 5
            && columns[..2] == ["0.0.0.0", "0.0.0.0"]
            && columns[2].parse::<Ipv4Addr>().is_ok()
            && columns[3] == address
    })
}

/// Add the default route unless the boot NIC already has one. `run` executes a
/// command and returns its output.
fn apply(config: &NetConfig, run: &dyn Fn(&str, &[&str]) -> Result<String>) -> Result<bool> {
    let table = || run("route.exe", &["print", "-4"]);
    if has_default_route(&table()?, config.ip) {
        return Ok(false);
    }
    let gateway = config.gateway.to_string();
    run(
        "route.exe",
        &["add", "0.0.0.0", "mask", "0.0.0.0", &gateway],
    )?;
    // `route add` can exit with success without adding the route.
    ensure!(
        has_default_route(&table()?, config.ip),
        "Windows did not accept the default gateway {gateway}"
    );
    Ok(true)
}

/// Give the boot NIC the server's default gateway when it has none.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn ensure_route(server_url: &str, boot_mac: &str, log: &dyn Fn(&str)) -> Result<()> {
    let base = server_url.trim().trim_end_matches('/');
    let config: NetConfig = serde_json::from_str(
        &reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(10))
            .build()?
            .get(format!("{base}/boot/net-config/{boot_mac}"))
            .send()
            .context("failed to request the network settings")?
            .error_for_status()
            .context("the server has no network settings for this client")?
            .text()
            .context("failed to read the network settings")?,
    )
    .context("invalid network settings")?;
    if apply(&config, &crate::windows_client_report::run_bounded)? {
        log(&format!("default gateway {} added", config.gateway));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const CONFIG: NetConfig = NetConfig {
        ip: Ipv4Addr::new(192, 0, 2, 100),
        gateway: Ipv4Addr::new(192, 0, 2, 1),
    };
    const NO_ROUTE: &str = "IPv4 Route Table\r\n      192.0.2.0    255.255.255.0         On-link       192.0.2.100    281\r\nPersistent Routes:\r\n          0.0.0.0          0.0.0.0        192.0.2.1  Default\r\n";
    const ROUTE: &str =
        "          0.0.0.0          0.0.0.0        192.0.2.1      192.0.2.100     26\r\n";

    /// Run `apply` against successive route tables; return its result and the
    /// commands that change something.
    fn applied(tables: &[&str]) -> (Result<bool>, Vec<String>) {
        let tables = RefCell::new(tables.iter());
        let changes = RefCell::new(Vec::new());
        let result = apply(&CONFIG, &|program, arguments| {
            if arguments[0] == "print" {
                return Ok(tables.borrow_mut().next().unwrap().to_string());
            }
            changes
                .borrow_mut()
                .push(format!("{program} {}", arguments.join(" ")));
            Ok(String::new())
        });
        (result, changes.into_inner())
    }

    #[test]
    fn a_missing_gateway_is_added_without_persisting_it() {
        let (result, changes) = applied(&[NO_ROUTE, ROUTE]);
        assert!(result.unwrap());
        assert_eq!(changes, ["route.exe add 0.0.0.0 mask 0.0.0.0 192.0.2.1"]);
    }

    #[test]
    fn an_existing_gateway_is_left_alone() {
        let (result, changes) = applied(&[ROUTE]);
        assert!(!result.unwrap());
        assert!(changes.is_empty());
    }

    #[test]
    fn another_adapters_gateway_does_not_count() {
        assert!(!has_default_route(ROUTE, Ipv4Addr::new(192, 0, 2, 10)));
    }

    #[test]
    fn a_route_windows_refused_is_an_error() {
        assert!(applied(&[NO_ROUTE, NO_ROUTE]).0.is_err());
    }
}
