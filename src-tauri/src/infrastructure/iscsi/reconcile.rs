use anyhow::{Context, Result};
use std::fs;
use std::net::IpAddr;
use std::path::Path;
use std::path::PathBuf;

const ISCSI_PORT: u16 = 3260;

/// Return the configfs file that tracks dynamic iSCSI sessions for a target.
fn dynamic_sessions_path(target_iqn: &str) -> PathBuf {
    PathBuf::from(format!(
        "/sys/kernel/config/target/iscsi/{target_iqn}/tpgt_1/dynamic_sessions"
    ))
}

/// `ss` arguments that discard one peer's connections to local `ports` in `state`.
fn discard_connections_args(peer: IpAddr, ports: &[u16], state: &str) -> Vec<String> {
    let ports = ports
        .iter()
        .map(|port| format!("sport = :{port}"))
        .collect::<Vec<_>>()
        .join(" or ");
    let peer = match peer {
        // A dual-stack listener reports IPv4 peers as mapped IPv6 addresses.
        IpAddr::V4(ip) => format!("dst = {ip} or dst = [::ffff:{ip}]"),
        IpAddr::V6(ip) => format!("dst = [{ip}]"),
    };
    vec![
        "--no-header".into(),
        "--kill".into(),
        "--tcp".into(),
        "--numeric".into(),
        "state".into(),
        state.into(),
        format!("( {ports} ) and ( {peer} )"),
    ]
}

/// Discard one peer's connections and return the `ss` listing of them.
async fn discard_connections(peer: IpAddr, ports: &[u16], state: &str) -> Result<String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::process::Command::new("ss")
            .args(discard_connections_args(peer, ports, state))
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("ss timed out")?
    .context("failed to run ss")?;
    anyhow::ensure!(
        output.status.success(),
        "ss failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Forget iSCSI connections of a restarting client that LIO has already closed.
///
/// Windows does not finish closing its connection at shutdown, and always uses
/// the same source port. Until the kernel gives up on the old connection, it
/// refuses the new one, and Windows waits over 3 seconds before trying again.
///
/// Only connections the server has closed itself are matched, so an unexpected
/// request can never cut off a running client. Needs root; without it nothing
/// matches and the client only starts slower.
pub async fn discard_closed_connections(peer: IpAddr) -> Result<()> {
    for state in ["fin-wait-1", "last-ack"] {
        if !discard_connections(peer, &[ISCSI_PORT], state)
            .await?
            .is_empty()
        {
            tracing::info!(%peer, state, "discarded a closed iSCSI connection of a restarting client");
        }
    }
    Ok(())
}

/// Forget the boot loader's connections once it has closed them.
///
/// The loader hands over to the OS without waiting for the server's side of the
/// close, so the kernel keeps repeating it. When a repeat reaches Windows while
/// it resolves the server's address, Windows' reset takes the place of its
/// queued iSCSI connection request, which it repeats only after 3 seconds.
///
/// Runs until the loader's iSCSI connection is gone, for a minute at most. It
/// matches only `last-ack`: there the client has closed its side first, whereas
/// a connection the server closes may still be delivering a download.
pub async fn discard_boot_loader_connections(peer: IpAddr, http_port: u16) -> Result<()> {
    // The network card needs several seconds to come up again in the OS.
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let discarded = discard_connections(peer, &[ISCSI_PORT, http_port], "last-ack").await?;
        if !discarded.is_empty() {
            tracing::info!(%peer, "discarded closed boot loader connections");
        }
        // LIO closes its side last, up to two seconds after the HTTP server.
        if lists_local_port(&discarded, ISCSI_PORT) {
            break;
        }
    }
    Ok(())
}

/// Whether an `ss` listing of one state has a connection to local `port`.
fn lists_local_port(listing: &str, port: u16) -> bool {
    listing.lines().any(|line| {
        line.split_whitespace()
            .nth(2)
            .and_then(|local| local.rsplit_once(':'))
            .is_some_and(|(_, found)| found == port.to_string())
    })
}

/// Peer addresses in an `ss -Htn` listing restricted to one state.
pub fn peer_addresses(output: &str) -> std::collections::HashSet<String> {
    output
        .lines()
        .filter_map(|line| {
            let endpoint = line.split_whitespace().nth(3)?;
            let (ip, port) = endpoint.rsplit_once(':')?;
            port.parse::<u16>().ok()?;
            let ip = ip.trim_matches(['[', ']']);
            // A dual-stack portal reports IPv4 initiators as `::ffff:a.b.c.d`;
            // clients are recorded by their plain IPv4 address.
            ip.parse::<std::net::IpAddr>()
                .ok()
                .map(|ip| ip.to_canonical().to_string())
        })
        .collect()
}

/// Active TCP peers for the client's named initiator ACL. Missing or unreadable state
/// is an error so a report cannot authenticate from an unknown session.
pub fn active_session_peer_ips(target_iqn: &str, client_name: &str) -> Result<Vec<IpAddr>> {
    anyhow::ensure!(!client_name.trim().is_empty(), "invalid client name");
    anyhow::ensure!(
        !target_iqn.is_empty() && !target_iqn.contains('/') && !target_iqn.contains(".."),
        "invalid target identifier"
    );
    active_session_peer_ips_at(
        dynamic_sessions_path(target_iqn)
            .parent()
            .context("session path has no parent")?,
        &crate::infrastructure::pxe::client_initiator_iqn(client_name),
    )
}

fn active_session_peer_ips_at(tpg: &Path, initiator_iqn: &str) -> Result<Vec<IpAddr>> {
    anyhow::ensure!(
        initiator_iqn.starts_with("iqn.")
            && !initiator_iqn.contains('/')
            && !initiator_iqn.contains(".."),
        "invalid initiator identifier"
    );
    let info = fs::read_to_string(tpg.join("acls").join(initiator_iqn).join("info"))
        .context("named iSCSI ACL session state unavailable")?;
    if info.trim() == format!("No active iSCSI Session for Initiator Endpoint: {initiator_iqn}") {
        return Ok(Vec::new());
    }
    anyhow::ensure!(
        info.lines()
            .any(|line| line == format!("InitiatorName: {initiator_iqn}"))
            && info
                .lines()
                .any(|line| line == "Session State: TARG_SESS_STATE_LOGGED_IN"),
        "malformed or inactive named iSCSI ACL session"
    );
    let mut peers = Vec::new();
    let mut expecting_address = false;
    for line in info.lines() {
        if let Some(state) = line
            .strip_prefix("CID: ")
            .and_then(|line| line.split_once(" Connection State: "))
        {
            anyhow::ensure!(!expecting_address, "missing iSCSI connection address");
            // LIO pads the connection ID column; tolerate any run of spaces
            // before "Connection State" instead of requiring exactly one.
            let _: u16 = state
                .0
                .trim()
                .parse()
                .context("malformed iSCSI connection ID")?;
            anyhow::ensure!(
                matches!(
                    state.1,
                    "TARG_CONN_STATE_FREE"
                        | "TARG_CONN_STATE_XPT_UP"
                        | "TARG_CONN_STATE_IN_LOGIN"
                        | "TARG_CONN_STATE_LOGGED_IN"
                        | "TARG_CONN_STATE_IN_LOGOUT"
                        | "TARG_CONN_STATE_LOGOUT_REQUESTED"
                        | "TARG_CONN_STATE_CLEANUP_WAIT"
                ),
                "malformed iSCSI connection state"
            );
            expecting_address = state.1 == "TARG_CONN_STATE_LOGGED_IN";
        } else if let Some(rest) = line.trim_start().strip_prefix("Address ") {
            let address = rest
                .split_whitespace()
                .next()
                .context("missing iSCSI peer address")?;
            let peer: IpAddr = address.parse().context("malformed iSCSI peer address")?;
            if expecting_address {
                let ip = match peer {
                    IpAddr::V6(ip) => ip
                        .to_ipv4_mapped()
                        .map(IpAddr::V4)
                        .unwrap_or(IpAddr::V6(ip)),
                    ip => ip,
                };
                peers.push(ip);
                expecting_address = false;
            }
        }
    }
    anyhow::ensure!(!expecting_address, "missing iSCSI connection address");
    anyhow::ensure!(
        !peers.is_empty(),
        "logged-in iSCSI session has no active connection"
    );
    Ok(peers)
}

/// Interpret the contents of LIO's dynamic-session file.
///
/// An empty file means that the target has no active dynamic sessions.
/// Non-empty session entries mean that an initiator is connected.
fn has_active_sessions_content(content: &str) -> bool {
    content.lines().any(|line| !line.trim().is_empty())
}

/// Conservative session observation for automatic destructive operations.
/// Missing/unreadable files are unknown. Explicit ACL sessions are inspected
/// as well as dynamic sessions, since either can hold the client disk open.
pub fn confirmed_target_connected(target_iqn: &str) -> Result<bool> {
    anyhow::ensure!(
        !target_iqn.is_empty() && !target_iqn.contains('/') && !target_iqn.contains(".."),
        "invalid target identifier"
    );
    confirmed_sessions_at(&dynamic_sessions_path(target_iqn))
}

fn confirmed_sessions_at(path: &std::path::Path) -> Result<bool> {
    let content = fs::read_to_string(path).context("iSCSI session state unavailable")?;
    if has_active_sessions_content(&content) {
        return Ok(true);
    }
    let parent = path.parent().context("session path has no parent")?;
    for acl in fs::read_dir(parent.join("acls")).context("iSCSI ACL state unavailable")? {
        let info = fs::read_to_string(acl?.path().join("info"))
            .context("iSCSI ACL session state unavailable")?;
        if !info.trim_start().starts_with("No active iSCSI Session") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Check whether an iSCSI target currently has active initiator sessions.
///
/// The configfs path is absent when the target does not exist. That is
/// treated as no active sessions rather than as an infrastructure error.
/// Every target on this server that an initiator is connected to. State that
/// cannot be read is an error, so callers never stop a target they cannot see.
pub fn connected_targets() -> Result<Vec<String>> {
    connected_targets_at(Path::new("/sys/kernel/config/target/iscsi"))
}

fn connected_targets_at(fabric: &Path) -> Result<Vec<String>> {
    let targets = match fs::read_dir(fabric) {
        Ok(targets) => targets,
        // The iSCSI fabric is not loaded, so nothing can be connected.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("failed to list iSCSI targets"),
    };
    let mut connected = Vec::new();
    for target in targets {
        let target = target.context("failed to list iSCSI targets")?;
        let name = target.file_name().to_string_lossy().into_owned();
        // Other entries are fabric attributes such as `discovery_auth`.
        if !name.starts_with("iqn.") && !name.starts_with("eui.") && !name.starts_with("naa.") {
            continue;
        }
        for group in fs::read_dir(target.path())
            .with_context(|| format!("failed to inspect iSCSI target {name}"))?
        {
            let group = group?;
            if group.file_name().to_string_lossy().starts_with("tpgt_")
                && confirmed_sessions_at(&group.path().join("dynamic_sessions"))?
            {
                connected.push(name.clone());
                break;
            }
        }
    }
    Ok(connected)
}

pub fn target_has_active_sessions(target_iqn: &str) -> Result<bool> {
    if target_iqn.trim().is_empty() {
        return Ok(false);
    }

    match fs::read_to_string(dynamic_sessions_path(target_iqn)) {
        Ok(content) if has_active_sessions_content(&content) => Ok(true),
        Ok(_) => confirmed_sessions_at(&dynamic_sessions_path(target_iqn)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("failed to inspect active iSCSI sessions"),
    }
}

#[cfg(test)]
mod tests {
    use super::has_active_sessions_content;

    /// `ss` accepts the filter, and it leaves a live connection alone.
    #[tokio::test]
    async fn discarding_closed_connections_keeps_live_ones() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let port = listener.local_addr().unwrap().port();
        for peer in ["127.0.0.1", "::1"] {
            let peer = peer.parse().unwrap();
            super::discard_closed_connections(peer).await.unwrap();
            let discarded = super::discard_connections(peer, &[3260, port], "last-ack")
                .await
                .unwrap();
            assert!(!super::lists_local_port(&discarded, port));
        }
        client.write_all(b"x").await.unwrap();
        assert_eq!(server.read_u8().await.unwrap(), b'x');
    }

    #[test]
    fn closed_connection_filter_covers_only_the_given_ports_and_peer() {
        let filter = |peer: &str| {
            super::discard_connections_args(peer.parse().unwrap(), &[3260, 4237], "last-ack")
                .pop()
                .unwrap()
        };
        assert_eq!(
            filter("192.0.2.5"),
            "( sport = :3260 or sport = :4237 ) and ( dst = 192.0.2.5 or dst = [::ffff:192.0.2.5] )"
        );
        assert_eq!(
            filter("2001:db8::5"),
            "( sport = :3260 or sport = :4237 ) and ( dst = [2001:db8::5] )"
        );
    }

    #[test]
    fn local_port_is_read_from_the_connection_list() {
        let http = "0 1 192.0.2.1:4237 192.0.2.5:3260\n";
        assert!(!super::lists_local_port(http, 3260));
        assert!(!super::lists_local_port("", 3260));
        let both = format!("{http}0 49 [::ffff:192.0.2.1]:3260 [::ffff:192.0.2.5]:49664\n");
        assert!(super::lists_local_port(&both, 3260));
    }

    #[test]
    fn connected_targets_cover_dynamic_and_named_sessions() {
        let root = tempfile::tempdir().unwrap();
        assert!(super::connected_targets_at(&root.path().join("absent"))
            .unwrap()
            .is_empty());
        std::fs::create_dir_all(root.path().join("discovery_auth")).unwrap();
        for name in ["idle", "dynamic", "named"] {
            std::fs::create_dir_all(root.path().join(format!("iqn.test:{name}/tpgt_1/acls")))
                .unwrap();
            std::fs::write(
                root.path()
                    .join(format!("iqn.test:{name}/tpgt_1/dynamic_sessions")),
                if name == "dynamic" {
                    "iqn.client\n"
                } else {
                    ""
                },
            )
            .unwrap();
        }
        let acl = root.path().join("iqn.test:named/tpgt_1/acls/iqn.client:pc");
        std::fs::create_dir_all(&acl).unwrap();
        std::fs::write(
            acl.join("info"),
            "InitiatorName: iqn.client:pc\nSession State: TARG_SESS_STATE_LOGGED_IN\n",
        )
        .unwrap();
        let mut connected = super::connected_targets_at(root.path()).unwrap();
        connected.sort();
        assert_eq!(connected, ["iqn.test:dynamic", "iqn.test:named"]);

        // Unknown state must not be reported as idle.
        std::fs::remove_file(root.path().join("iqn.test:idle/tpgt_1/dynamic_sessions")).unwrap();
        assert!(super::connected_targets_at(root.path()).is_err());
    }

    #[test]
    fn named_acl_peers_include_only_logged_in_connections() {
        let root = tempfile::tempdir().unwrap();
        let acl = root.path().join("acls/iqn.2026-01.client:client.pc_001");
        std::fs::create_dir_all(&acl).unwrap();
        std::fs::write(
            acl.join("info"),
            "InitiatorName: iqn.2026-01.client:client.pc_001\nSession State: TARG_SESS_STATE_LOGGED_IN\nCID: 0  Connection State: TARG_CONN_STATE_LOGGED_IN\n Address 192.0.2.10 TCP StatSN: 0x01\nCID: 1  Connection State: TARG_CONN_STATE_LOGGED_IN\n Address ::ffff:192.0.2.11 TCP StatSN: 0x02\nCID: 2 Connection State: TARG_CONN_STATE_IN_LOGOUT\n Address 192.0.2.12 TCP StatSN: 0x03\n",
        ).unwrap();
        assert_eq!(
            super::active_session_peer_ips_at(root.path(), "iqn.2026-01.client:client.pc_001")
                .unwrap(),
            [
                "192.0.2.10".parse::<std::net::IpAddr>().unwrap(),
                "192.0.2.11".parse().unwrap()
            ]
        );
    }

    #[test]
    fn named_acl_inactive_and_unavailable_states_are_distinct() {
        let root = tempfile::tempdir().unwrap();
        let acl = root.path().join("acls/iqn.2026-01.client:client.pc001");
        std::fs::create_dir_all(&acl).unwrap();
        assert!(
            super::active_session_peer_ips_at(root.path(), "iqn.2026-01.client:client.pc001")
                .is_err()
        );
        std::fs::write(
            acl.join("info"),
            "No active iSCSI Session for Initiator Endpoint: iqn.2026-01.client:client.pc001\n",
        )
        .unwrap();
        assert!(
            super::active_session_peer_ips_at(root.path(), "iqn.2026-01.client:client.pc001")
                .unwrap()
                .is_empty()
        );
        std::fs::write(
            acl.join("info"),
            "Session State: TARG_SESS_STATE_LOGGED_IN\nAddress surprise\n",
        )
        .unwrap();
        assert!(
            super::active_session_peer_ips_at(root.path(), "iqn.2026-01.client:client.pc001")
                .is_err()
        );
    }

    #[test]
    fn logged_in_session_without_logged_in_connection_is_unavailable() {
        let root = tempfile::tempdir().unwrap();
        let acl = root.path().join("acls/iqn.2026-01.client:client.pc001");
        std::fs::create_dir_all(&acl).unwrap();
        std::fs::write(acl.join("info"), "InitiatorName: iqn.2026-01.client:client.pc001\nSession State: TARG_SESS_STATE_LOGGED_IN\n----------------------[iSCSI Connections]-------------------------\n").unwrap();
        assert!(
            super::active_session_peer_ips_at(root.path(), "iqn.2026-01.client:client.pc001")
                .is_err()
        );
    }

    #[test]
    fn automatic_reset_requires_readable_session_and_acl_state() {
        let root = std::env::temp_dir().join(format!("diskless-session-{}", uuid::Uuid::new_v4()));
        let path = root.join("dynamic_sessions");
        assert!(super::confirmed_sessions_at(&path).is_err());
        std::fs::create_dir_all(root.join("acls/client")).unwrap();
        std::fs::write(&path, "").unwrap();
        assert!(super::confirmed_sessions_at(&path).is_err());
        std::fs::write(
            root.join("acls/client/info"),
            "No active iSCSI Session for Initiator Endpoint: client\n",
        )
        .unwrap();
        assert!(!super::confirmed_sessions_at(&path).unwrap());
        std::fs::write(
            root.join("acls/client/info"),
            "InitiatorName: client\nSession State: TARG_SESS_STATE_LOGGED_IN\n",
        )
        .unwrap();
        assert!(super::confirmed_sessions_at(&path).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn empty_dynamic_session_content_means_no_active_sessions() {
        assert!(!has_active_sessions_content(""));
        assert!(!has_active_sessions_content("\n  \n"));
    }

    #[test]
    fn dynamic_session_content_detects_active_sessions() {
        let content = "iqn.1993-08.org.debian:01:client-a\n";

        assert!(has_active_sessions_content(content));
    }

    #[test]
    fn dynamic_session_content_ignores_blank_lines() {
        let content = "\n\t\n iqn.1993-08.org.debian:01:client-b \n";

        assert!(has_active_sessions_content(content));
    }
}
