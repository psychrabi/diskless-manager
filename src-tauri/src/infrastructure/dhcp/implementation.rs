use crate::{infrastructure::command::run_command, DHCP_CLIENTS_PATH, DHCP_CONFIG_PATH};
use log::info;
use once_cell::sync::Lazy;
use regex::Regex;
use std::path::Path;

// Generic host-block patterns, compiled once. The client name is captured and
// compared separately instead of being interpolated into a fresh regex per
// client during reconciliation.
static HOST_BLOCK_REMOVAL: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?ms)^[ \t]*host\s+(\S+)\s*\{.*?^[ \t]*\}[ \t]*(?:\n|$)")
        .expect("host block removal pattern is valid")
});
static HOST_BLOCK_MATCH: Lazy<Regex> = Lazy::new(|| {
    // One level of nested braces: a client's boot file rule is a block.
    Regex::new(r"host\s+(\S+)\s*\{(?:[^{}]|\{[^{}]*\})*\}")
        .expect("host block match pattern is valid")
});

pub async fn update_dhcp_config(
    client_id: &str,
    dhcp_entry: &str,
    _is_new: bool,
) -> Result<(), String> {
    info!("update_dhcp_config: client_id={}", client_id);

    let client_id = client_id.to_owned();
    let dhcp_entry = dhcp_entry.to_owned();
    run_config_update(move |runtime| {
        let content = read_optional_config(DHCP_CLIENTS_PATH)?;
        let reconciled = reconcile_client_entry(
            &content,
            &client_id,
            (!dhcp_entry.trim().is_empty()).then_some(dhcp_entry.as_str()),
        );

        runtime.block_on(install_reservations(&reconciled))
    })
    .await
}

/// Atomically replace the manager-owned static client file, validate the
/// complete ISC DHCP configuration, and restore the previous file if the
/// staged configuration is invalid. Callers reload only after this succeeds.
pub async fn replace_dhcp_clients_config(content: &str) -> Result<(), String> {
    let content = content.to_owned();
    run_config_update(move |runtime| runtime.block_on(install_reservations(&content))).await
}

/// Render client reservations and install them while holding the shared DHCP
/// configuration lock. Rendering and the unchanged comparison must happen in
/// the same critical section as the install; otherwise a bulk regeneration can
/// read stale state and overwrite a concurrent single-client update.
pub async fn update_dhcp_clients_config<F, Fut>(render: F) -> Result<bool, String>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    update_clients_config_with(
        move |runtime| runtime.block_on(render()),
        || read_optional_config(DHCP_CLIENTS_PATH).map(Some),
        |runtime, rendered| runtime.block_on(install_reservations(rendered)),
    )
    .await
}

async fn update_clients_config_with<R, D, I>(
    render: R,
    read_installed: D,
    install: I,
) -> Result<bool, String>
where
    R: FnOnce(&tokio::runtime::Handle) -> Result<String, String> + Send + 'static,
    D: FnOnce() -> Result<Option<String>, String> + Send + 'static,
    I: FnOnce(&tokio::runtime::Handle, &str) -> Result<(), String> + Send + 'static,
{
    run_config_update(move |runtime| {
        let rendered = render(&runtime)?;
        let installed = read_installed()?;
        if reservations_unchanged(&rendered, installed.as_deref()) {
            info!("DHCP client reservations unchanged; skipping reinstall");
            return Ok(false);
        }
        install(&runtime, &rendered)?;
        info!("Static DHCP client configuration validated and written");
        Ok(true)
    })
    .await
}

/// Atomically replace the primary ISC DHCP configuration and restore it when
/// `dhcpd -t` rejects the staged content.
pub async fn replace_dhcp_config(content: &str) -> Result<(), String> {
    let content = content.to_owned();
    run_config_update(move |runtime| {
        let clients = read_optional_config(DHCP_CLIENTS_PATH)?;
        runtime.block_on(install_configuration(&content, &clients))
    })
    .await
}

async fn run_config_update<T, F>(update: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(tokio::runtime::Handle) -> Result<T, String> + Send + 'static,
{
    static UPDATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let guard = UPDATE_LOCK.lock().await;
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let _lock = lock_dhcp_config()?;
        update(runtime)
    })
    .await
    .map_err(|error| format!("DHCP configuration worker failed: {error}"))?
}

/// Byte-identical reservations mean the daemon already serves them.
pub(crate) fn reservations_unchanged(rendered: &str, installed: Option<&str>) -> bool {
    installed == Some(rendered)
}

fn lock_dhcp_config() -> Result<std::fs::File, String> {
    let open = |directory: &std::path::Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(directory.join("diskless-manager-dhcp.lock"))
    };
    // Only root can write to /run. In the shared temp directory, a file that
    // another user made first locks the root service out.
    let lock_file = open(std::path::Path::new("/run"))
        .or_else(|error| match error.kind() {
            std::io::ErrorKind::PermissionDenied => open(&std::env::temp_dir()),
            _ => Err(error),
        })
        .map_err(|error| format!("Failed to open lock file: {error}"))?;

    use fs2::FileExt;
    lock_file
        .lock_exclusive()
        .map_err(|error| format!("Failed to acquire lock: {error}"))?;

    Ok(lock_file)
}

/// Tests may run where `sudo -n` works, on a server with live clients. They
/// must never read or replace that machine's DHCP configuration.
fn refuse_in_tests() -> Result<(), String> {
    if cfg!(test) {
        return Err("tests must not use this machine's DHCP configuration".into());
    }
    Ok(())
}

fn read_optional_config(path: &str) -> Result<String, String> {
    refuse_in_tests()?;
    crate::infrastructure::command::read_file_with_sudo(Path::new(path))
        .map(|content| content.unwrap_or_default())
        .map_err(|e| format!("Cannot read {path}: {e}"))
}

async fn install_reservations(clients: &str) -> Result<(), String> {
    refuse_in_tests()?;
    let primary = crate::infrastructure::command::read_file_with_sudo(Path::new(DHCP_CONFIG_PATH))
        .map_err(|e| format!("Cannot read DHCP configuration: {e}"))?
        .ok_or_else(|| {
            format!(
                "Cannot read DHCP configuration: {} missing",
                DHCP_CONFIG_PATH
            )
        })?;
    install_configuration(&primary, clients).await
}

// Caller holds the shared DHCP lock through staging, validation, and rollback.
async fn install_configuration(primary: &str, clients: &str) -> Result<(), String> {
    refuse_in_tests()?;
    let primary = super::reconcile_dynamic_pool(primary, clients).map_err(|e| format!("{e:#}"))?;
    // Staging lives in the user-writable temp directory; /srv/tftp is root-only
    // on Fedora/RHEL and would otherwise turn every install into an EACCES.
    let staging = std::env::temp_dir().join(format!("diskless-dhcp-{}", uuid::Uuid::new_v4()));
    super::config_install::install_files(
        &[
            (Path::new(DHCP_CONFIG_PATH), &primary),
            (Path::new(DHCP_CLIENTS_PATH), clients),
        ],
        &staging,
        |source, destination| {
            run_command([
                std::ffi::OsStr::new("mv"),
                std::ffi::OsStr::new("--"),
                source.as_os_str(),
                destination.as_os_str(),
            ])
            .map_err(|e| e.to_string())
        },
        |path| {
            run_command([
                std::ffi::OsStr::new("rm"),
                std::ffi::OsStr::new("-f"),
                std::ffi::OsStr::new("--"),
                path.as_os_str(),
            ])
            .map_err(|e| e.to_string())
        },
        || run_command(["dhcpd", "-t", "-cf", DHCP_CONFIG_PATH]).map_err(|e| e.to_string()),
    )
    .await?;
    info!("DHCP reservations and dynamic ranges validated and installed");
    // Staged files inherit temp-dir labels; confined dhcpd is denied them
    // under an enforcing policy (shows up as "Can't open ... Permission
    // denied" only when systemd starts the service).
    crate::infrastructure::command::restorecon_paths(&[DHCP_CONFIG_PATH, DHCP_CLIENTS_PATH])
        .map_err(|e| format!("SELinux relabel failed: {e}"))?;
    Ok(())
}

/// Replace or remove one manager-owned DHCP host block without disturbing
/// comments or host blocks owned by an operator. The result always has a
/// stable trailing newline so applying the same desired entry twice is a no-op.
pub fn reconcile_client_entry(
    content: &str,
    client_name: &str,
    desired_entry: Option<&str>,
) -> String {
    let formatted_name = format_client_name(client_name);
    // Drop every manager-owned block for this client, keeping all other text
    // exactly as it was.
    let mut remaining = String::with_capacity(content.len());
    let mut last = 0;
    for captures in HOST_BLOCK_REMOVAL.captures_iter(content) {
        let matched = captures.get(0).expect("whole host block");
        if captures.get(1).map(|name| name.as_str()) != Some(formatted_name.as_str()) {
            continue;
        }
        remaining.push_str(&content[last..matched.start()]);
        last = matched.end();
    }
    remaining.push_str(&content[last..]);
    let remaining = remaining.trim_end();

    match desired_entry
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        Some(entry) if remaining.is_empty() => format!("{entry}\n"),
        Some(entry) => format!("{remaining}\n\n{entry}\n"),
        None if remaining.is_empty() => String::new(),
        None => format!("{remaining}\n"),
    }
}

pub fn format_client_name(name: &str) -> String {
    name.find('_')
        .and_then(|idx| name[idx + 1..].parse::<u32>().ok())
        .map(|num| format!("PC{:03}", num))
        .unwrap_or_else(|| name.to_uppercase())
}

/// Build a static host entry using the configured iSCSI portal rather than
/// discovering an unrelated host interface at reconciliation time.
pub fn create_dhcp_entry_for_server(
    name: &str,
    mac: &str,
    ip: &str,
    _target_iqn: &str,
    _server_ip: &str,
) -> String {
    let formatted_name = format_client_name(name);

    let entry = format!(
        r#"host {formatted_name} {{
hardware ethernet {mac};
fixed-address {ip};
option host-name "{formatted_name}";
}}"#,
        formatted_name = formatted_name,
        mac = mac,
        ip = ip,
    );

    info!("DHCP entry for {}: {} bytes", name, entry.len());

    entry
}

/// Build a static host entry for a registered client that has not yet been
/// assigned an image (no iSCSI target exists).
///
/// The entry pins the client's MAC/IP and sets a host name but omits
/// `option root-path`, so an unprovisioned machine keeps the same address and
/// still receives the subnet's boot script (`autoexec.ipxe`). The full entry
/// with the iSCSI root path replaces this block when the client is provisioned.
pub fn create_pending_dhcp_entry(name: &str, mac: &str, ip: &str) -> String {
    let formatted_name = format_client_name(name);

    let entry = format!(
        r#"host {formatted_name} {{
hardware ethernet {mac};
fixed-address {ip};
option host-name "{formatted_name}";
}}"#,
        formatted_name = formatted_name,
        mac = mac,
        ip = ip,
    );

    info!("DHCP pending entry for {}: {} bytes", name, entry.len());

    entry
}

/// Give one host entry its own first-stage loader for x86-64 UEFI firmware.
///
/// The host scope overrides the subnet's `filename`, so the rule leaves iPXE
/// itself alone: once loaded, iPXE must still receive the subnet's boot script. The
/// rule stays on one line because host blocks end at the first line that
/// starts with a closing brace.
pub fn with_uefi_x64_boot_file(entry: String, boot_file: Option<&str>) -> String {
    let (Some(boot_file), Some(body)) = (boot_file, entry.strip_suffix('}')) else {
        return entry;
    };
    format!(
        r#"{body}if exists user-class and option user-class = "iPXE" {{ }} elsif option client-architecture = 00:07 or option client-architecture = 00:09 {{ filename "{boot_file}"; }}
}}"#
    )
}

/// Check whether a client's DHCP host block exactly matches the desired entry.
pub fn dhcp_entry_matches(content: &str, client_name: &str, desired_entry: &str) -> bool {
    let formatted_name = format_client_name(client_name);
    let desired = normalize_dhcp_block(desired_entry);

    HOST_BLOCK_MATCH
        .captures_iter(content)
        .filter(|captures| {
            captures.get(1).map(|name| name.as_str()) == Some(formatted_name.as_str())
        })
        .any(|captures| normalize_dhcp_block(&captures[0]) == desired)
}

fn normalize_dhcp_block(value: &str) -> String {
    value
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_client_name() {
        assert_eq!(format_client_name("client_1"), "PC001");
        assert_eq!(format_client_name("client_10"), "PC010");
        assert_eq!(format_client_name("client_100"), "PC100");
        assert_eq!(format_client_name("my_pc"), "MY_PC");
        assert_eq!(format_client_name("test"), "TEST");
    }

    #[test]
    fn managed_reservation_leaves_iscsi_boot_path_to_the_ipxe_menu() {
        let entry = create_dhcp_entry_for_server(
            "client_1",
            "00:11:22:33:44:55",
            "192.168.1.100",
            "iqn.test",
            "192.168.1.250",
        );

        assert!(entry.contains("fixed-address 192.168.1.100;"));
        assert!(!entry.contains("root-path"));
    }

    #[test]
    fn pending_entries_pin_the_address_without_an_iscsi_root_path() {
        let entry =
            create_pending_dhcp_entry("client_aabbccddeeff", "aa:bb:cc:dd:ee:ff", "192.168.1.150");

        assert!(entry.starts_with("host CLIENT_AABBCCDDEEFF {"));
        assert!(entry.contains("hardware ethernet aa:bb:cc:dd:ee:ff;"));
        assert!(entry.contains("fixed-address 192.168.1.150;"));
        assert!(entry.contains("option host-name \"CLIENT_AABBCCDDEEFF\";"));
        assert!(!entry.contains("option root-path"));
    }

    #[test]
    fn a_client_boot_file_survives_matching_and_replacement() {
        let plain = create_pending_dhcp_entry("pc-a", "aa:bb:cc:dd:ee:ff", "192.168.1.150");
        assert_eq!(with_uefi_x64_boot_file(plain.clone(), None), plain);
        let custom = with_uefi_x64_boot_file(plain.clone(), Some("dir/loader.efi"));
        assert!(custom.contains(r#"{ filename "dir/loader.efi"; }"#));

        let other = create_pending_dhcp_entry("pc-b", "aa:bb:cc:dd:ee:00", "192.168.1.151");
        let content = reconcile_client_entry(&format!("{other}\n"), "pc-a", Some(&custom));
        assert!(dhcp_entry_matches(&content, "pc-a", &custom));
        assert!(!dhcp_entry_matches(&content, "pc-a", &plain));
        assert!(dhcp_entry_matches(&content, "pc-b", &other));

        // Going back to the default leaves nothing of the rule behind.
        let restored = reconcile_client_entry(&content, "pc-a", Some(&plain));
        assert_eq!(restored, format!("{other}\n\n{plain}\n"));
    }

    #[test]
    fn test_dhcp_entry_matches_exact_block() {
        let desired = r#"host PC001 {
hardware ethernet 00:11:22:33:44:55;
fixed-address 192.168.1.100;
option host-name "PC001";
option root-path "iscsi:192.168.1.1::::iqn.test";
}"#;

        let content = format!("# header\n\n{}\n\n# footer\n", desired);

        assert!(dhcp_entry_matches(&content, "client_1", desired));
    }

    #[test]
    fn test_dhcp_entry_matches_detects_drift() {
        let desired = r#"host PC001 {
hardware ethernet 00:11:22:33:44:55;
fixed-address 192.168.1.100;
option host-name "PC001";
option root-path "iscsi:192.168.1.1::::iqn.test";
}"#;

        let drifted = desired.replace("192.168.1.100", "192.168.1.101");

        assert!(!dhcp_entry_matches(&drifted, "client_1", desired));
    }

    #[test]
    fn reconcile_client_entry_replaces_only_the_managed_host_block() {
        let current = r#"# operator-maintained comment
host PC001 {
hardware ethernet 00:11:22:33:44:55;
fixed-address 192.168.1.101;
}

host PC002 {
hardware ethernet 00:11:22:33:44:66;
fixed-address 192.168.1.102;
}
"#;
        let desired = r#"host PC001 {
hardware ethernet 00:11:22:33:44:55;
fixed-address 192.168.1.100;
option host-name "PC001";
option root-path "iscsi:192.168.1.250::::iqn.test";
}"#;

        let reconciled = reconcile_client_entry(current, "client_1", Some(desired));

        assert!(reconciled.contains("# operator-maintained comment"));
        assert!(reconciled.contains(desired));
        assert!(reconciled.contains("host PC002 {"));
        assert!(!reconciled.contains("fixed-address 192.168.1.101;"));
    }

    #[test]
    fn reconcile_client_entry_is_idempotent() {
        let desired = r#"host PC001 {
hardware ethernet 00:11:22:33:44:55;
fixed-address 192.168.1.100;
option host-name "PC001";
option root-path "iscsi:192.168.1.250::::iqn.test";
}"#;

        let once = reconcile_client_entry("", "client_1", Some(desired));
        let twice = reconcile_client_entry(&once, "client_1", Some(desired));

        assert_eq!(twice, once);
        assert_eq!(twice.matches("host PC001 {").count(), 1);
    }

    #[test]
    fn reconcile_client_entry_removes_the_managed_host_and_preserves_other_content() {
        let current = r#"# operator-maintained comment
host PC001 {
hardware ethernet 00:11:22:33:44:55;
fixed-address 192.168.1.100;
}

host PC002 {
hardware ethernet 00:11:22:33:44:66;
fixed-address 192.168.1.102;
}
"#;

        let reconciled = reconcile_client_entry(current, "client_1", None);

        assert!(reconciled.contains("# operator-maintained comment"));
        assert!(reconciled.contains("host PC002 {"));
        assert!(!reconciled.contains("host PC001 {"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_client_config_updates_serialize_render_read_and_install() {
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct FakeState {
            installed: Option<String>,
            in_flight: usize,
            max_in_flight: usize,
            reads: Vec<(String, Option<String>)>,
        }

        let state = Arc::new(Mutex::new(FakeState::default()));
        let mut tasks = Vec::new();
        for value in ["first", "second"] {
            let state = state.clone();
            tasks.push(tokio::spawn(async move {
                let render_state = state.clone();
                let read_state = state.clone();
                let install_state = state.clone();
                update_clients_config_with(
                    move |_runtime| {
                        let mut state = render_state.lock().unwrap();
                        state.in_flight += 1;
                        state.max_in_flight = state.max_in_flight.max(state.in_flight);
                        drop(state);
                        std::thread::sleep(std::time::Duration::from_millis(75));
                        Ok::<_, String>(format!("{value}\n"))
                    },
                    move || {
                        let mut state = read_state.lock().unwrap();
                        let installed = state.installed.clone();
                        state.reads.push((value.to_string(), installed.clone()));
                        Ok(installed)
                    },
                    move |_runtime, rendered| {
                        let mut state = install_state.lock().unwrap();
                        state.installed = Some(rendered.to_string());
                        state.in_flight -= 1;
                        Ok(())
                    },
                )
                .await
            }));
        }

        for task in tasks {
            assert!(task.await.unwrap().unwrap());
        }
        let state = state.lock().unwrap();
        assert_eq!(state.max_in_flight, 1);
        assert_eq!(state.reads.len(), 2);
        assert!(state.reads.iter().any(|(_, installed)| installed.is_none()));
        assert!(state
            .reads
            .iter()
            .any(
                |(value, installed)| installed.as_deref() != Some(&format!("{value}\n"))
                    && installed.is_some()
            ));
        assert!(state
            .installed
            .as_deref()
            .is_some_and(|v| v == "first\n" || v == "second\n"));
    }

    #[tokio::test]
    async fn tests_cannot_replace_this_machines_configuration() {
        for result in [
            replace_dhcp_clients_config("\n").await,
            replace_dhcp_config("\n").await,
            update_dhcp_clients_config(|| async { Ok("\n".to_string()) })
                .await
                .map(|_| ()),
            crate::services::run_sudo_command(["true"])
                .await
                .map_err(|error| error.to_string()),
        ] {
            assert!(result.unwrap_err().contains("tests must not"));
        }
    }
}
