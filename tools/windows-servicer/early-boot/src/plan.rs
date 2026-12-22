//! Pure decisions of the boot-stage program: what to write, never how.

use crate::ibft::BootNic;

/// NetBIOS computer names hold at most 15 characters.
pub const MAX_NAME: usize = 15;

/// Fixed-capacity UTF-16 registry data, including its terminators.
#[derive(Clone, Copy)]
pub struct Text {
    units: [u16; 48],
    length: usize,
}

impl Text {
    const fn new() -> Self {
        Self {
            units: [0; 48],
            length: 0,
        }
    }

    fn push(&mut self, byte: u8) {
        // Callers write at most two dotted IPv4 addresses and terminators (33).
        self.units[self.length] = u16::from(byte);
        self.length += 1;
    }

    fn push_address(&mut self, address: [u8; 4]) {
        for (index, octet) in address.into_iter().enumerate() {
            if index > 0 {
                self.push(b'.');
            }
            if octet >= 100 {
                self.push(b'0' + octet / 100);
            }
            if octet >= 10 {
                self.push(b'0' + octet / 10 % 10);
            }
            self.push(b'0' + octet % 10);
        }
    }

    pub fn units(&self) -> &[u16] {
        &self.units[..self.length]
    }
}

/// The computer name firmware supplied as REG_SZ data, or `None` when it is
/// not a name Windows accepts. The server sends normalized names; anything
/// else (such as a DHCP host name with underscores) leaves the image's name.
pub fn computer_name(hostname: &[u8]) -> Option<Text> {
    let valid = !hostname.is_empty()
        && hostname.len() <= MAX_NAME
        && hostname
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        && !hostname.iter().all(u8::is_ascii_digit)
        && hostname[0] != b'-'
        && hostname[hostname.len() - 1] != b'-';
    valid.then(|| {
        let mut name = Text::new();
        for byte in hostname {
            name.push(byte.to_ascii_uppercase());
        }
        name.push(0);
        name
    })
}

/// Registry data for one static IPv4 configuration.
pub struct StaticAddress {
    /// REG_MULTI_SZ values.
    pub address: Text,
    pub mask: Text,
    pub gateway: Text,
    /// REG_SZ, comma separated; empty when no DNS server is known.
    pub dns: Text,
}

fn multi(address: [u8; 4]) -> Text {
    let mut text = Text::new();
    text.push_address(address);
    text.push(0);
    text.push(0);
    text
}

/// Pin the address firmware booted with. The server's boot script hides the
/// gateway from firmware, so the image supplies `gateway`; without a gateway on
/// the client's own subnet nothing is pinned, because a static address with no
/// route would cut the client off.
pub fn static_address(nic: &BootNic<'_>, gateway: Option<[u8; 4]>) -> Option<StaticAddress> {
    let ip = nic.ip?;
    if !(1..=30).contains(&nic.prefix) {
        return None;
    }
    let mask = u32::MAX << (32 - u32::from(nic.prefix));
    let gateway = nic.gateway.or(gateway)?;
    let (host, router) = (u32::from_be_bytes(ip), u32::from_be_bytes(gateway));
    if host & mask != router & mask || host == router {
        return None;
    }
    let mut dns = Text::new();
    for server in nic.dns.into_iter().flatten() {
        if dns.length > 0 {
            dns.push(b',');
        }
        dns.push_address(server);
    }
    dns.push(0);
    Some(StaticAddress {
        address: multi(ip),
        mask: multi(mask.to_be_bytes()),
        gateway: multi(gateway),
        dns,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &Text) -> String {
        String::from_utf16(value.units()).unwrap()
    }

    fn nic(ip: [u8; 4], prefix: u8) -> BootNic<'static> {
        BootNic {
            mac: [2, 0, 0, 0, 0, 1],
            ip: Some(ip),
            prefix,
            gateway: None,
            dns: [Some([192, 0, 2, 53]), Some([198, 51, 100, 253])],
            hostname: b"",
        }
    }

    #[test]
    fn only_valid_netbios_names_are_applied() {
        assert_eq!(text(&computer_name(b"pc-lab-07").unwrap()), "PC-LAB-07\0");
        assert!(computer_name(b"ABCDEFGHIJKLMNO").is_some());
        for invalid in [
            &b""[..],
            b"ABCDEFGHIJKLMNOP",
            b"CLIENT_AABB",
            b"-PC",
            b"PC-",
            b"12345",
            b"PC 1",
        ] {
            assert!(computer_name(invalid).is_none(), "{invalid:?}");
        }
    }

    #[test]
    fn the_firmware_address_is_pinned_with_the_image_gateway() {
        let plan = static_address(&nic([192, 0, 2, 100], 25), Some([192, 0, 2, 1])).unwrap();
        assert_eq!(text(&plan.address), "192.0.2.100\0\0");
        assert_eq!(text(&plan.mask), "255.255.255.128\0\0");
        assert_eq!(text(&plan.gateway), "192.0.2.1\0\0");
        assert_eq!(text(&plan.dns), "192.0.2.53,198.51.100.253\0");
    }

    #[test]
    fn a_firmware_gateway_wins_over_the_image_gateway() {
        let mut nic = nic([192, 0, 2, 100], 24);
        nic.gateway = Some([192, 0, 2, 254]);
        let plan = static_address(&nic, Some([192, 0, 2, 1])).unwrap();
        assert_eq!(text(&plan.gateway), "192.0.2.254\0\0");
    }

    #[test]
    fn an_unusable_configuration_is_never_pinned() {
        let client = [192, 0, 2, 100];
        assert!(static_address(&nic(client, 24), None).is_none());
        assert!(static_address(&nic(client, 24), Some([198, 51, 100, 1])).is_none());
        assert!(static_address(&nic(client, 24), Some(client)).is_none());
        assert!(static_address(&nic(client, 0), Some([192, 0, 2, 1])).is_none());
        assert!(static_address(&nic(client, 32), Some([192, 0, 2, 1])).is_none());
        let mut unset = nic(client, 24);
        unset.ip = None;
        assert!(static_address(&unset, Some([192, 0, 2, 1])).is_none());
    }

    #[test]
    fn the_longest_addresses_fit() {
        let mut nic = nic([223, 255, 255, 101], 24);
        nic.dns = [Some([223, 255, 255, 102]), Some([223, 255, 255, 103])];
        let plan = static_address(&nic, Some([223, 255, 255, 254])).unwrap();
        assert_eq!(text(&plan.dns), "223.255.255.102,223.255.255.103\0");
    }
}
