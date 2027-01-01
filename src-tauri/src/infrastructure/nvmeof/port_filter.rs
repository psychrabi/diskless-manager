//! Firewall table that closes the NVMe/TCP port to everyone but the clients
//! with an export. The kernel's NVMe target cannot filter by address.

use super::{privileged, NVMET_TCP_PORT};
use std::{collections::BTreeSet, net::Ipv4Addr};

const TABLE: &str = "inet diskless_nvme";

/// The whole table, replaced in one transaction. It only drops: a packet it
/// lets through still has to pass the host's own firewall.
fn ruleset(allowed: &BTreeSet<Ipv4Addr>) -> String {
    let addresses: Vec<String> = allowed.iter().map(Ipv4Addr::to_string).collect();
    // nft does not accept an empty element list.
    let elements = if addresses.is_empty() {
        String::new()
    } else {
        format!("\n    elements = {{ {} }}", addresses.join(", "))
    };
    // Adding the table first makes the delete valid when it does not exist.
    format!(
        r#"add table {TABLE}
delete table {TABLE}
table {TABLE} {{
  set clients {{
    type ipv4_addr{elements}
  }}
  chain input {{
    type filter hook input priority filter - 10; policy accept;
    meta nfproto ipv6 tcp dport {NVMET_TCP_PORT} drop
    tcp dport {NVMET_TCP_PORT} ip saddr != @clients drop
  }}
}}
"#
    )
}

/// Let only these addresses reach the NVMe/TCP port. An error leaves the
/// previous table in place, and the caller must not export anything.
pub fn restrict_port(allowed: &BTreeSet<Ipv4Addr>) -> Result<(), String> {
    // A test must never reach the firewall of the machine it runs on.
    if cfg!(test) {
        return Err("the firewall is not available in tests".into());
    }
    privileged(&["nft", "-f", "-"], ruleset(allowed).as_bytes()).map_err(|error| {
        format!("could not restrict TCP port {NVMET_TCP_PORT} with nftables (is nft installed?): {error}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_is_closed_to_everyone_but_the_listed_clients() {
        let allowed = ["192.0.2.9", "192.0.2.10"].map(|ip| ip.parse().unwrap());
        let rules = ruleset(&allowed.into());
        assert!(rules.contains("elements = { 192.0.2.9, 192.0.2.10 }"));
        assert!(rules.contains("tcp dport 4420 ip saddr != @clients drop"));
        assert!(rules.contains("meta nfproto ipv6 tcp dport 4420 drop"));
        // Replaced as a whole, in the same transaction.
        assert!(rules.starts_with(
            "add table inet diskless_nvme\ndelete table inet diskless_nvme\ntable inet diskless_nvme {"
        ));
        // Only the chain policy accepts, so the host firewall still decides.
        assert_eq!(rules.matches("accept").count(), 1);
    }

    #[test]
    fn without_clients_the_port_is_closed_to_all() {
        let rules = ruleset(&BTreeSet::new());
        assert!(!rules.contains("elements"));
        assert!(rules.contains("ip saddr != @clients drop"));
    }
}
