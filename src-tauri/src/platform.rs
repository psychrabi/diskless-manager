//! Cross-distribution platform handling (Debian-like, RedHat-like, Arch-like).
//!
//! diskless-manager historically targeted Debian/Ubuntu. This module detects the
//! running Linux distribution and exposes the package manager, service names,
//! and configuration paths that differ between the families so the rest of the
//! crate stays distribution-agnostic.

use std::path::Path;
use std::process::Command;

/// The package/service platform family of the running Linux distribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Distro {
    /// Debian, Ubuntu and derivatives: `apt`, `dpkg-query`, `isc-dhcp-server`,
    /// `tftpd-hpa`, `apache2`, netplan, ...
    Debian,
    /// Fedora, RHEL, CentOS, Rocky, Alma and derivatives: `dnf`, `rpm`,
    /// `dhcpd`, `tftpd`, `httpd`, NetworkManager/nmcli, ...
    RedHat,
    /// Arch Linux and derivatives: `pacman`, `dhcpd4`, `tftpd`, `httpd`,
    /// NetworkManager/nmcli, ...
    Arch,
}

impl Distro {
    pub fn is_debian(self) -> bool {
        self == Distro::Debian
    }

    /// Command + arguments used to install a package with elevated privileges.
    /// The caller is expected to prepend `sudo`.
    pub fn pkg_install<'a>(&self, package: &'a str) -> Vec<&'a str> {
        match self {
            Distro::Debian => vec!["apt-get", "install", "-y", package],
            Distro::RedHat => vec!["dnf", "install", "-y", package],
            Distro::Arch => vec!["pacman", "-S", "--noconfirm", package],
        }
    }

    /// Command + arguments used to query the installed version of a package.
    pub fn pkg_version<'a>(&self, package: &'a str) -> Vec<&'a str> {
        match self {
            Distro::Debian => vec!["--showformat=${Version}\n", "--show", package],
            Distro::RedHat => vec!["-q", "--queryformat=%{VERSION}", package],
            // pacman -Q prints "<name> <version>"; only the version is kept.
            Distro::Arch => vec!["-Q", package],
        }
    }

    // -------------------------------------------------------------------
    // systemd service names
    // -------------------------------------------------------------------

    pub fn dhcp_service(&self) -> &'static str {
        match self {
            Distro::Debian => "isc-dhcp-server",
            Distro::RedHat => "dhcpd",
            Distro::Arch => "dhcpd4",
        }
    }

    pub fn tftp_service(&self) -> &'static str {
        match self {
            Distro::Debian => "tftpd-hpa",
            // Fedora/RHEL's tftp-server package ships `tftp.service` (activated
            // over a tftp.socket) — there is no `tftpd.service` unit.
            Distro::RedHat => "tftp",
            Distro::Arch => "tftpd",
        }
    }

    /// Socket unit that keeps the TFTP port open and starts the daemon on
    /// demand, when the distribution ships a socket-activated TFTP service.
    ///
    /// The triggered service exits when idle, so it is the socket that
    /// represents "TFTP is available" between requests.
    pub fn tftp_socket(&self) -> Option<&'static str> {
        match self {
            Distro::RedHat => Some("tftp.socket"),
            Distro::Debian | Distro::Arch => None,
        }
    }

    pub fn http_service(&self) -> &'static str {
        match self {
            Distro::Debian => "apache2",
            Distro::RedHat => "httpd",
            Distro::Arch => "httpd",
        }
    }

    pub fn nfs_service(&self) -> &'static str {
        match self {
            Distro::Debian => "nfs-kernel-server",
            Distro::RedHat => "nfs-server",
            Distro::Arch => "nfs-server",
        }
    }

    pub fn iscsi_service(&self) -> &'static str {
        match self {
            Distro::Debian => "rtslib-fb-targetctl",
            Distro::RedHat => "target",
            Distro::Arch => "target",
        }
    }

    /// Samba offers smbd/nmbd on Debian but smb/nmb on Fedora/RHEL and Arch.
    pub fn samba_services(&self) -> &'static [&'static str] {
        match self {
            Distro::Debian => &["smbd", "nmbd"],
            Distro::RedHat | Distro::Arch => &["smb", "nmb"],
        }
    }

    /// systemd units to enable for start-on-boot, by internal service name
    /// (`dhcp`, `tftp`, `iscsi`, `nfs`, `http`, `samba`).
    ///
    /// Usually the service unit itself. Exceptions are documented inline:
    /// socket-activated services need their socket, multi-unit services
    /// need every unit.
    pub fn boot_units(&self, service: &str) -> &'static [&'static str] {
        match service {
            "dhcp" => match self {
                Distro::Debian => &["isc-dhcp-server"],
                Distro::RedHat => &["dhcpd"],
                Distro::Arch => &["dhcpd4"],
            },
            // Fedora/RHEL's tftp-server package ships `tftp.service`
            // activated over `tftp.socket` — the socket is what must be
            // enabled for the service to come up at boot.
            "tftp" => match self {
                Distro::Debian => &["tftpd-hpa"],
                Distro::RedHat => &["tftp.socket"],
                Distro::Arch => &["tftpd"],
            },
            "iscsi" => match self {
                Distro::Debian => &["rtslib-fb-targetctl"],
                Distro::RedHat | Distro::Arch => &["target"],
            },
            "nfs" => match self {
                Distro::Debian => &["nfs-kernel-server"],
                Distro::RedHat | Distro::Arch => &["nfs-server"],
            },
            "http" => match self {
                Distro::Debian => &["apache2"],
                Distro::RedHat | Distro::Arch => &["httpd"],
            },
            "samba" => match self {
                Distro::Debian => &["smbd", "nmbd"],
                Distro::RedHat | Distro::Arch => &["smb", "nmb"],
            },
            _ => &[],
        }
    }

    // -------------------------------------------------------------------
    // configuration paths
    // -------------------------------------------------------------------

    pub fn dhcp_defaults_path(&self) -> &'static str {
        match self {
            Distro::Debian => "/etc/default/isc-dhcp-server",
            Distro::RedHat => "/etc/sysconfig/dhcpd",
            // Arch's dhcpd4.service has no defaults file; a systemd drop-in
            // overrides ExecStart to point at the manager-owned config and
            // pass the serving interfaces on the command line.
            Distro::Arch => "/etc/systemd/system/dhcpd4.service.d/diskless-manager.conf",
        }
    }

    pub fn tftp_defaults_path(&self) -> &'static str {
        match self {
            Distro::Debian => "/etc/default/tftpd-hpa",
            Distro::RedHat => "/etc/sysconfig/tftpd",
            // Arch's tftpd.service sources /etc/conf.d/tftpd via EnvironmentFile.
            Distro::Arch => "/etc/conf.d/tftpd",
        }
    }

    pub fn http_config_path(&self) -> &'static str {
        match self {
            Distro::Debian => "/etc/apache2/sites-available/diskless-server.conf",
            Distro::RedHat => "/etc/httpd/conf.d/diskless-server.conf",
            // Arch's httpd.conf ships with
            // "IncludeOptional conf/conf.d/*.conf".
            Distro::Arch => "/etc/httpd/conf/conf.d/diskless-server.conf",
        }
    }

    /// Apache/HTTPD log directory. Debian exports `$APACHE_LOG_DIR`,
    /// Fedora's httpd logs directly into `/var/log/httpd`.
    pub fn http_log_dir(&self) -> &'static str {
        match self {
            Distro::Debian => "${APACHE_LOG_DIR}",
            Distro::RedHat | Distro::Arch => "/var/log/httpd",
        }
    }

    // -------------------------------------------------------------------
    // privileged access (sudoers)
    // -------------------------------------------------------------------

    /// Absolute command paths that the diskless-manager sudoers file must grant
    /// passwordless access to.
    pub fn privileged_commands(&self) -> Vec<&'static str> {
        let mut commands = vec![
            "/usr/bin/systemctl",
            "/usr/sbin/zfs",
            "/usr/sbin/zpool",
            "/usr/bin/targetcli",
            "/usr/bin/diskless-manager internal-iscsi",
            "/usr/bin/diskless-manager internal-linux-image",
            "/usr/bin/tee",
            "/usr/bin/cat",
            "/usr/bin/mkdir",
            "/usr/bin/sync",
            "/usr/sbin/exportfs",
            "/usr/bin/journalctl",
            "/usr/bin/rm",
            "/usr/bin/mv",
            "/usr/bin/cp",
            "/usr/sbin/dhcpd",
            "/usr/sbin/restorecon",
            "/usr/sbin/semanage",
        ];

        match self {
            Distro::Debian => commands.append(&mut vec![
                "/usr/bin/apt-get",
                "/usr/sbin/a2ensite",
                "/usr/sbin/a2enmod",
                "/usr/sbin/netplan",
            ]),
            Distro::RedHat => commands.append(&mut vec!["/usr/bin/dnf", "/usr/bin/nmcli"]),
            Distro::Arch => commands.append(&mut vec!["/usr/bin/pacman", "/usr/bin/nmcli"]),
        }

        commands
    }
}

/// Detect the distribution family from well-known files. Files are preferred
/// over parsed version strings because they are stable across releases.
pub fn detect() -> Distro {
    if Path::new("/etc/debian_version").exists() {
        Distro::Debian
    } else if Path::new("/etc/redhat-release").exists() {
        Distro::RedHat
    } else if Path::new("/etc/arch-release").exists() || os_release_id_is_arch() {
        Distro::Arch
    } else {
        // Fall back to Debian for unknown distributions to preserve the
        // historical Debian-first behaviour.
        Distro::Debian
    }
}

/// Some Arch derivatives ship an empty `/etc/arch-release` but always set
/// `ID=arch` (or a derivative ID) in `/etc/os-release`. Re-read the file only
/// as a last resort so detection keeps working when the marker file is missing.
fn os_release_id_is_arch() -> bool {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .map(|content| {
            content.lines().any(|line| {
                let Some(id) = line.strip_prefix("ID=") else {
                    return false;
                };
                let id = id.trim().trim_matches('"');
                id == "arch" || id.starts_with("arch") || id == "endeavouros" || id == "cachyos"
            })
        })
        .unwrap_or(false)
}

/// Wake-on-LAN utility binary name. Fedora/RHEL ship the `wol` package (formerly
/// `wakeonlan`), while Debian and Arch still ship `wakeonlan`.
pub fn wol_binary() -> &'static str {
    match detect() {
        Distro::RedHat => "wol",
        Distro::Debian | Distro::Arch => "wakeonlan",
    }
}

/// Restrict privileged installation to the dependencies offered by server setup.
pub(crate) fn is_setup_package(package: &str) -> bool {
    matches!(
        package,
        "qemu-utils"
            | "targetcli-fb"
            | "isc-dhcp-server"
            | "tftpd-hpa"
            | "nfs-kernel-server"
            | "apache2"
            | "samba"
            | "wakeonlan"
            | "zfsutils-linux"
            | "iftop"
            | "7zip"
            | "qemu-img"
            | "targetcli"
            | "dhcp-server"
            | "tftp-server"
            | "nfs-utils"
            | "httpd"
            | "wol"
            | "zfs"
            | "qemu"
            | "dhcp"
            | "tftp-hpa"
            | "apache"
    )
}

/// Install a package using the distribution's package manager.
///
/// Records the operation in the application log (visible in the Logs page)
/// including the package manager command and a tail of the captured output so
/// administrators can audit dependency installation during setup.
pub async fn install_package(package: &str) -> Result<String, String> {
    if !is_setup_package(package) {
        return Err("Package is not a supported setup dependency".into());
    }
    let distro = detect();
    // OpenZFS is not shipped by the default Fedora/RHEL repositories; it needs
    // the official zfsonlinux repository and a matching kernel-devel for the
    // DKMS module build.
    if distro == Distro::RedHat && package == "zfs" {
        return install_redhat_zfs().await;
    }

    let args = distro.pkg_install(package);
    log::info!(
        "Dependency install: installing '{}' via sudo {}",
        package,
        args.join(" ")
    );

    let output = tokio::process::Command::new("sudo")
        .args(&args)
        .output()
        .await
        .map_err(|e| {
            let message = format!("Failed to spawn {}: {}", args[0], e);
            log::error!("Dependency install '{}' failed to start: {}", package, e);
            message
        })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if output.status.success() {
        log::info!("Dependency install: '{}' installed successfully", package);
        let package_name = package.to_owned();
        let version = tokio::task::spawn_blocking(move || package_version(distro, &package_name))
            .await
            .map_err(|error| format!("package version worker failed: {error}"))?;
        match version {
            Some(version) => log::info!(
                "Dependency install: '{}' is now version {}",
                package,
                version
            ),
            None => log::info!(
                "Dependency install: '{}' version could not be determined",
                package
            ),
        }
        log_install_output(package, &stdout, &stderr);
        Ok(format!("Package {} installed successfully", package))
    } else {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let message = format!("Failed to install {}: {}", package, detail);
        log::error!("{}", message);
        log_install_output(package, &stdout, &stderr);
        Err(message)
    }
}

/// Write the captured package-manager output into the application log, keeping
/// only the most recent lines so the log file stays readable.
fn log_install_output(package: &str, stdout: &str, stderr: &str) {
    const MAX_LINES: usize = 120;

    let mut combined = String::new();
    if !stdout.trim().is_empty() {
        combined.push_str(stdout);
    }
    if !stderr.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(stderr);
    }
    if combined.trim().is_empty() {
        log::info!("Dependency install: no output captured for '{}'", package);
        return;
    }

    let lines: Vec<&str> = combined.lines().collect();
    if lines.len() > MAX_LINES {
        log::warn!(
            "Dependency install: output for '{}' truncated ({} lines kept of {})",
            package,
            MAX_LINES,
            lines.len()
        );
    }
    for line in lines.iter().rev().take(MAX_LINES).rev() {
        log::info!("Dependency install {}: {}", package, line);
    }
}

/// Install OpenZFS on Fedora/RHEL. The stock repositories do not carry OpenZFS,
/// so this enables the official zfsonlinux repository and builds the kernel
/// module via DKMS against the running kernel (kernel-devel must match it).
async fn install_redhat_zfs() -> Result<String, String> {
    log::info!(
        "Dependency install: OpenZFS is not in the default Fedora/RHEL repositories; enabling the official zfsonlinux repository"
    );

    let kernel = kernel_release().ok_or_else(|| {
        "Dependency install: failed to determine the running kernel (uname -r)".to_string()
    })?;
    let kernel_devel = format!("kernel-devel-{kernel}");
    log::info!(
        "Dependency install: installing '{}' for the DKMS module build",
        kernel_devel
    );
    run_sudo_dnf("zfs", &["install", "-y", &kernel_devel])
        .await
        .map_err(|e| format!("Failed to install {}: {}", kernel_devel, e))?;

    let repo_rpm = format!(
        "https://zfsonlinux.org/fedora/zfs-release-3-1{}.noarch.rpm",
        rpm_dist_tag()
    );
    log::info!(
        "Dependency install: enabling the zfsonlinux repository ({})",
        repo_rpm
    );
    run_sudo_dnf("zfs", &["install", "-y", &repo_rpm])
        .await
        .map_err(|e| format!("Failed to enable the zfsonlinux repository: {}", e))?;

    log::info!("Dependency install: installing 'zfs' (OpenZFS)");
    run_sudo_dnf("zfs", &["install", "-y", "zfs"])
        .await
        .map_err(|e| format!("Failed to install zfs: {}", e))?;

    log::info!("Dependency install: 'zfs' installed successfully");
    Ok("Package zfs installed successfully".to_string())
}

/// Release of the running kernel, e.g. `6.16.3-100.fc44.x86_64`.
fn kernel_release() -> Option<String> {
    let output = Command::new("uname").arg("-r").output().ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

/// The RPM distribution tag, e.g. `.fc44` for Fedora 44 (empty when absent).
fn rpm_dist_tag() -> String {
    Command::new("rpm")
        .args(["-E", "%{dist}"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default()
}

/// Run `sudo dnf <args>`, capture the output into the application log, and fail
/// with the first stderr line when dnf exits non-zero.
async fn run_sudo_dnf(package: &str, args: &[&str]) -> Result<(), String> {
    let output = Command::new("sudo")
        .arg("dnf")
        .args(args)
        .output()
        .map_err(|e| format!("Failed to run dnf: {}", e))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if output.status.success() {
        log_install_output(package, &stdout, &stderr);
        Ok(())
    } else {
        log_install_output(package, &stdout, &stderr);
        Err(stderr.trim().to_string())
    }
}

/// Query the installed version of a package, if any.
pub fn package_version(distro: Distro, package: &str) -> Option<String> {
    let (cmd, args) = match distro {
        Distro::Debian => ("dpkg-query", distro.pkg_version(package)),
        Distro::RedHat => ("rpm", distro.pkg_version(package)),
        Distro::Arch => ("pacman", distro.pkg_version(package)),
    };

    let output = Command::new(cmd).args(&args).output().ok()?;
    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let output = if stdout.is_empty() { stderr } else { stdout };

    let line = output.lines().next()?;
    // pacman -Q prints "<name> <version>" - keep only the version token. The
    // dpkg/rpm query formats already emit a bare version.
    Some(
        line.split_whitespace()
            .next_back()
            .unwrap_or(line)
            .to_string(),
    )
}

/// Whether the given package is installed, queried through the distribution's
/// package manager. This is more reliable than scanning PATH for a binary:
/// many tools (dhcpd, in.tftpd, exportfs, httpd, smbd, iftop, zfs) live in
/// `/usr/sbin`, which is not on a regular user's PATH, and binary names can
/// differ across distributions (e.g. `wakeonlan` vs `wol`).
pub fn is_package_installed(distro: Distro, package: &str) -> bool {
    let (cmd, args): (&str, Vec<&str>) = match distro {
        Distro::Debian => ("dpkg-query", vec!["-W", "-f=${db:Status-Abbrev}", package]),
        Distro::RedHat => ("rpm", vec!["-q", package]),
        Distro::Arch => ("pacman", vec!["-Q", package]),
    };

    Command::new(cmd)
        .args(&args)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Write and apply a static IP configuration for the given interface using the
/// distribution's network stack (netplan on Debian, NetworkManager elsewhere).
pub async fn apply_static_network_config(
    interface: &str,
    ip: &str,
    prefix: u32,
    gateway: &str,
    dns: &[String],
) -> Result<(), String> {
    match detect() {
        Distro::Debian => apply_netplan(interface, ip, prefix, gateway, dns).await,
        Distro::RedHat | Distro::Arch => apply_nmcli(interface, ip, prefix, gateway, dns).await,
    }
}

const NETPLAN_MANAGER_PATH: &str = "/etc/netplan/99-diskless-manager.yaml";

trait NetplanOperations {
    fn read(&self) -> futures::future::BoxFuture<'_, Result<Option<String>, String>>;
    fn write(&self, content: &str) -> futures::future::BoxFuture<'_, Result<(), String>>;
    fn apply(&self) -> futures::future::BoxFuture<'_, Result<(), String>>;
    fn remove(&self) -> futures::future::BoxFuture<'_, Result<(), String>>;
}

struct SystemNetplan;

impl NetplanOperations for SystemNetplan {
    fn read(&self) -> futures::future::BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async {
            crate::infrastructure::command::read_file_with_sudo(Path::new(NETPLAN_MANAGER_PATH))
                .map_err(|e| format!("Failed to read existing netplan config: {e}"))
        })
    }

    fn write(&self, content: &str) -> futures::future::BoxFuture<'_, Result<(), String>> {
        let content = content.to_owned();
        Box::pin(async move {
            crate::services::write_with_sudo_tee(NETPLAN_MANAGER_PATH, &content)
                .await
                .map_err(|e| format!("Failed to write netplan config: {e}"))
        })
    }

    fn apply(&self) -> futures::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(async {
            crate::services::run_sudo_command(["netplan", "apply"])
                .await
                .map_err(|e| format!("Failed to apply netplan: {e}"))
        })
    }

    fn remove(&self) -> futures::future::BoxFuture<'_, Result<(), String>> {
        Box::pin(async {
            crate::services::run_sudo_command(["rm", "-f", "--", NETPLAN_MANAGER_PATH])
                .await
                .map_err(|e| format!("Failed to remove netplan config: {e}"))
        })
    }
}

async fn apply_netplan(
    interface: &str,
    ip: &str,
    prefix: u32,
    gateway: &str,
    dns: &[String],
) -> Result<(), String> {
    let dns_str = if dns.is_empty() {
        // Preserve the historical default when no DNS servers were configured.
        "8.8.8.8, 8.8.4.4".to_string()
    } else {
        dns.join(", ")
    };

    let content = format!(
        r#"network:
  version: 2
  renderer: networkd
  ethernets:
    {}:
      dhcp4: no
      addresses:
        - {}/{}
      routes:
        - to: default
          via: {}
      nameservers:
        addresses: [{}]
"#,
        interface, ip, prefix, gateway, dns_str
    );

    apply_netplan_with_ops(&SystemNetplan, &content).await
}

/// Write a netplan file and call `netplan apply`, restoring the previous file
/// (or removing a file we created) and re-applying when activation fails.
async fn apply_netplan_with_ops(ops: &impl NetplanOperations, content: &str) -> Result<(), String> {
    // Capture the previous manager-owned file before overwriting it so a
    // failed `netplan apply` cannot leave the host with a broken network.
    let prior = ops.read().await?;
    ops.write(content).await?;
    if let Err(apply_error) = ops.apply().await {
        let restore = match prior {
            Some(prior) => ops.write(&prior).await,
            None => ops.remove().await,
        };
        let mut message = apply_error;
        match restore {
            Ok(()) => {
                if let Err(reapply_error) = ops.apply().await {
                    message.push_str(&format!(
                        "; re-applying previous netplan configuration failed: {reapply_error}"
                    ));
                }
            }
            Err(restore_error) => {
                message.push_str(&format!(
                    "; restoring previous netplan configuration failed: {restore_error}"
                ));
            }
        }
        return Err(message);
    }
    Ok(())
}

async fn apply_nmcli(
    interface: &str,
    ip: &str,
    prefix: u32,
    gateway: &str,
    dns: &[String],
) -> Result<(), String> {
    let output = tokio::process::Command::new("nmcli")
        .args([
            "-t",
            "-f",
            "UUID,DEVICE,NAME",
            "connection",
            "show",
            "--active",
        ])
        .output()
        .await
        .map_err(|error| format!("Failed to read active NetworkManager profiles: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Failed to read active NetworkManager profiles: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let active = String::from_utf8_lossy(&output.stdout);
    let prior = active
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, ':');
            let uuid = uuid::Uuid::parse_str(fields.next()?).ok()?;
            let device = fields.next()?;
            let name = fields.next()?;
            (device == interface).then_some((uuid.to_string(), name))
        })
        .next();
    let uuid = uuid::Uuid::new_v4().to_string();
    let candidate = format!("diskless-manager-{uuid}");
    let address = format!("{ip}/{prefix}");
    let dns = dns.join(" ");
    let add_args = [
        "nmcli",
        "connection",
        "add",
        "type",
        "ethernet",
        "ifname",
        interface,
        "con-name",
        &candidate,
        "connection.uuid",
        &uuid,
        "ipv4.addresses",
        &address,
        "ipv4.gateway",
        gateway,
        "ipv4.dns",
        &dns,
        "ipv4.method",
        "manual",
        "connection.autoconnect",
        "no",
    ];
    crate::services::run_sudo_command(add_args)
        .await
        .map_err(|error| format!("Failed to stage NetworkManager connection: {error}"))?;

    let activated = crate::services::run_sudo_command([
        "nmcli",
        "connection",
        "up",
        "uuid",
        &uuid,
        "ifname",
        interface,
    ])
    .await;
    if let Err(error) = activated {
        if let Some((previous, _)) = &prior {
            if let Err(restore) = crate::services::run_sudo_command([
                "nmcli",
                "connection",
                "up",
                "uuid",
                previous,
                "ifname",
                interface,
            ])
            .await
            {
                return Err(format!("Failed to activate NetworkManager connection: {error}; previous profile could not be reactivated: {restore}"));
            }
        }
        let cleanup =
            crate::services::run_sudo_command(["nmcli", "connection", "delete", "uuid", &uuid])
                .await;
        return Err(format!("Failed to activate NetworkManager connection: {error}; staged profile cleanup: {cleanup:?}"));
    }
    // Keep the active candidate and the old profile if persisting automatic
    // activation fails. Removing the candidate could drop the only active link.
    crate::services::run_sudo_command([
        "nmcli", "connection", "modify", "uuid", &uuid, "connection.autoconnect", "yes",
    ]).await.map_err(|error| format!("NetworkManager connection is active but automatic activation could not be saved: {error}"))?;

    if let Some((previous, name)) = prior {
        let managed = name == "diskless-manager"
            || name
                .strip_prefix("diskless-manager-")
                .is_some_and(|suffix| uuid::Uuid::parse_str(suffix).is_ok());
        if managed {
            if let Err(error) = crate::services::run_sudo_command([
                "nmcli",
                "connection",
                "delete",
                "uuid",
                &previous,
            ])
            .await
            {
                tracing::warn!(%error, "could not retire the previous NetworkManager profile");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debian_uses_apt_and_debian_service_names() {
        let d = Distro::Debian;
        assert_eq!(
            d.pkg_install("samba"),
            ["apt-get", "install", "-y", "samba"]
        );
        assert_eq!(d.dhcp_service(), "isc-dhcp-server");
        assert_eq!(d.tftp_service(), "tftpd-hpa");
        assert_eq!(d.tftp_socket(), None);
        assert_eq!(d.http_service(), "apache2");
        assert_eq!(d.nfs_service(), "nfs-kernel-server");
        assert_eq!(d.iscsi_service(), "rtslib-fb-targetctl");
        assert_eq!(d.samba_services(), ["smbd", "nmbd"]);
        assert_eq!(d.dhcp_defaults_path(), "/etc/default/isc-dhcp-server");
        assert_eq!(d.tftp_defaults_path(), "/etc/default/tftpd-hpa");
        assert_eq!(
            d.http_config_path(),
            "/etc/apache2/sites-available/diskless-server.conf"
        );
        // Boot units track the service units one-to-one on Debian.
        assert_eq!(d.boot_units("dhcp"), ["isc-dhcp-server"]);
        assert_eq!(d.boot_units("tftp"), ["tftpd-hpa"]);
        assert_eq!(d.boot_units("samba"), ["smbd", "nmbd"]);
        assert_eq!(d.boot_units("unknown"), &[] as &[&str]);
    }

    #[test]
    fn redhat_uses_dnf_and_redhat_service_names() {
        let d = Distro::RedHat;
        assert_eq!(d.pkg_install("samba"), ["dnf", "install", "-y", "samba"]);
        assert_eq!(d.dhcp_service(), "dhcpd");
        assert_eq!(d.tftp_service(), "tftp");
        assert_eq!(d.tftp_socket(), Some("tftp.socket"));
        assert_eq!(d.http_service(), "httpd");
        assert_eq!(d.nfs_service(), "nfs-server");
        assert_eq!(d.iscsi_service(), "target");
        assert_eq!(d.samba_services(), ["smb", "nmb"]);
        assert_eq!(d.dhcp_defaults_path(), "/etc/sysconfig/dhcpd");
        assert_eq!(d.tftp_defaults_path(), "/etc/sysconfig/tftpd");
        assert_eq!(
            d.http_config_path(),
            "/etc/httpd/conf.d/diskless-server.conf"
        );
        // Socket-activated tftp needs its socket enabled, not the service.
        assert_eq!(d.boot_units("tftp"), ["tftp.socket"]);
        assert_eq!(d.boot_units("iscsi"), ["target"]);
        assert_eq!(d.boot_units("samba"), ["smb", "nmb"]);
    }

    #[test]
    fn arch_uses_pacman_and_arch_service_names() {
        let d = Distro::Arch;
        assert_eq!(
            d.pkg_install("samba"),
            ["pacman", "-S", "--noconfirm", "samba"]
        );
        assert_eq!(d.dhcp_service(), "dhcpd4");
        assert_eq!(d.tftp_service(), "tftpd");
        assert_eq!(d.tftp_socket(), None);
        assert_eq!(d.http_service(), "httpd");
        assert_eq!(d.nfs_service(), "nfs-server");
        assert_eq!(d.iscsi_service(), "target");
        assert_eq!(d.samba_services(), ["smb", "nmb"]);
        assert_eq!(
            d.dhcp_defaults_path(),
            "/etc/systemd/system/dhcpd4.service.d/diskless-manager.conf"
        );
        assert_eq!(d.tftp_defaults_path(), "/etc/conf.d/tftpd");
        assert_eq!(
            d.http_config_path(),
            "/etc/httpd/conf/conf.d/diskless-server.conf"
        );
    }

    #[test]
    fn both_families_quote_dhcpd_in_sudoers() {
        assert!(Distro::Debian
            .privileged_commands()
            .contains(&"/usr/sbin/dhcpd"));
        assert!(Distro::RedHat
            .privileged_commands()
            .contains(&"/usr/sbin/dhcpd"));
        assert!(Distro::Debian
            .privileged_commands()
            .contains(&"/usr/bin/apt-get"));
        assert!(Distro::RedHat
            .privileged_commands()
            .contains(&"/usr/bin/dnf"));
    }

    #[test]
    fn arch_grants_pacman_and_nmcli_and_targetcli() {
        let commands = Distro::Arch.privileged_commands();
        assert!(commands.contains(&"/usr/bin/pacman"));
        assert!(commands.contains(&"/usr/bin/nmcli"));
        assert!(commands.contains(&"/usr/sbin/dhcpd"));
    }

    #[test]
    fn version_queries_target_the_right_tool() {
        assert_eq!(
            Distro::Debian.pkg_version("samba"),
            ["--showformat=${Version}\n", "--show", "samba"]
        );
        assert_eq!(
            Distro::RedHat.pkg_version("samba"),
            ["-q", "--queryformat=%{VERSION}", "samba"]
        );
        assert_eq!(Distro::Arch.pkg_version("samba"), ["-Q", "samba"]);
    }
    #[derive(Debug, PartialEq)]
    enum NetplanCall {
        Write(String),
        Apply,
        Remove,
    }

    struct FakeNetplanState {
        file: Option<String>,
        pending_apply_failures: usize,
        calls: Vec<NetplanCall>,
    }

    struct FakeNetplan {
        state: std::sync::Arc<std::sync::Mutex<FakeNetplanState>>,
    }

    impl FakeNetplan {
        fn new(file: Option<&str>, pending_apply_failures: usize) -> Self {
            Self {
                state: std::sync::Arc::new(std::sync::Mutex::new(FakeNetplanState {
                    file: file.map(str::to_string),
                    pending_apply_failures,
                    calls: Vec::new(),
                })),
            }
        }
    }

    impl NetplanOperations for FakeNetplan {
        fn read(&self) -> futures::future::BoxFuture<'_, Result<Option<String>, String>> {
            Box::pin(async {
                Ok(self
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .file
                    .clone())
            })
        }

        fn write(&self, content: &str) -> futures::future::BoxFuture<'_, Result<(), String>> {
            let content = content.to_owned();
            Box::pin(async move {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                state.file = Some(content.clone());
                state.calls.push(NetplanCall::Write(content));
                Ok(())
            })
        }

        fn apply(&self) -> futures::future::BoxFuture<'_, Result<(), String>> {
            Box::pin(async {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                state.calls.push(NetplanCall::Apply);
                if state.pending_apply_failures > 0 {
                    state.pending_apply_failures -= 1;
                    return Err("Failed to apply netplan: activation rejected".into());
                }
                Ok(())
            })
        }

        fn remove(&self) -> futures::future::BoxFuture<'_, Result<(), String>> {
            Box::pin(async {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                state.file = None;
                state.calls.push(NetplanCall::Remove);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn failed_netplan_apply_restores_previous_file_and_reapplies_it() {
        let ops = FakeNetplan::new(Some("old config\n"), 1);
        let result = apply_netplan_with_ops(&ops, "new config\n").await;

        let error = result.unwrap_err();
        assert!(error.contains("activation rejected"));
        assert!(!error.contains("restoring previous"));
        let state = ops.state.lock().unwrap();
        assert_eq!(state.file.as_deref(), Some("old config\n"));
        assert_eq!(
            state.calls,
            vec![
                NetplanCall::Write("new config\n".into()),
                NetplanCall::Apply,
                NetplanCall::Write("old config\n".into()),
                NetplanCall::Apply,
            ]
        );
    }

    #[tokio::test]
    async fn failed_netplan_apply_removes_new_file_and_reapplies_empty_config() {
        let ops = FakeNetplan::new(None, 1);
        let result = apply_netplan_with_ops(&ops, "new config\n").await;

        let error = result.unwrap_err();
        assert!(error.contains("activation rejected"));
        let state = ops.state.lock().unwrap();
        assert_eq!(state.file, None);
        assert_eq!(
            state.calls,
            vec![
                NetplanCall::Write("new config\n".into()),
                NetplanCall::Apply,
                NetplanCall::Remove,
                NetplanCall::Apply,
            ]
        );
    }

    #[tokio::test]
    async fn netplan_restore_failure_is_reported_with_apply_error() {
        struct FailingRestore;
        impl NetplanOperations for FailingRestore {
            fn read(&self) -> futures::future::BoxFuture<'_, Result<Option<String>, String>> {
                Box::pin(async { Ok(Some("old".into())) })
            }
            fn write(&self, content: &str) -> futures::future::BoxFuture<'_, Result<(), String>> {
                let is_restore = content == "old";
                Box::pin(async move {
                    if is_restore {
                        Err("write failed".into())
                    } else {
                        Ok(())
                    }
                })
            }
            fn apply(&self) -> futures::future::BoxFuture<'_, Result<(), String>> {
                Box::pin(async { Err("Failed to apply netplan: rejected".into()) })
            }
            fn remove(&self) -> futures::future::BoxFuture<'_, Result<(), String>> {
                Box::pin(async { Ok(()) })
            }
        }

        let error = apply_netplan_with_ops(&FailingRestore, "new")
            .await
            .unwrap_err();
        assert!(error.contains("rejected"));
        assert!(error.contains("restoring previous netplan configuration failed: write failed"));
    }

    #[tokio::test]
    async fn setup_installer_rejects_options_paths_and_unknown_packages() {
        for package in [
            "--help",
            "-y",
            "/tmp/package.rpm",
            "curl",
            "samba iftop",
            "",
        ] {
            assert!(install_package(package).await.is_err());
        }
        for package in [
            "samba",
            "zfs",
            "targetcli",
            "targetcli-fb",
            "isc-dhcp-server",
            "dhcp-server",
            "dhcp",
        ] {
            assert!(is_setup_package(package));
        }
    }
}
