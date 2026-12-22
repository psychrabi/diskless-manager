use crate::ssh_executor::{SshConfig, SshExecutor};
use crate::utils::network::InterfaceInfo;
use serde::{Deserialize, Serialize};
use std::process::Command;

#[derive(Debug, Clone, Serialize)]
pub struct SystemInfo {
    /// Server package version (`CARGO_PKG_VERSION`) and its compile-time build
    /// stamp, so the web UI can show what is running.
    pub app_version: String,
    pub build_date: String,
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub uptime: String,
    pub cpu_count: usize,
    pub memory_total: String,
    pub memory_available: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub initialized: bool,
    pub iscsi_backend: crate::core::config::IscsiBackend,
    pub services_running: u32,
    pub services_total: u32,
    pub clients_count: u32,
    pub images_count: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct DependencyStatus {
    pub name: String,
    pub installed: bool,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetworkDetection {
    pub interfaces: Vec<InterfaceInfo>,
    pub primary_interface: Option<String>,
    pub primary_ip: Option<String>,
    pub primary_mask: Option<String>,
    pub gateway: Option<String>,
    pub dns: Vec<String>,
    pub hostname: String,
    pub domain: String,
}

/// Compile-time build stamp emitted by `build.rs`, rendered as UTC ISO 8601.
fn build_date() -> String {
    let unix_seconds = env!("DISKLESS_BUILD_UNIX").parse::<i64>().unwrap_or(0);
    chrono::DateTime::from_timestamp(unix_seconds, 0)
        .map(|stamp| stamp.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

pub async fn get_system_info() -> Result<SystemInfo, String> {
    // uname/uptime subprocesses and /proc reads are blocking; keep them off
    // the async request workers.
    tokio::task::spawn_blocking(collect_system_info)
        .await
        .map_err(|error| format!("system info task failed: {error}"))
}

fn collect_system_info() -> SystemInfo {
    let hostname = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    let os = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|content| {
            content
                .lines()
                .find(|l| l.starts_with("PRETTY_NAME="))
                .map(|l| {
                    l.trim_start_matches("PRETTY_NAME=")
                        .trim_matches('"')
                        .to_string()
                })
        })
        .unwrap_or_else(|| "Linux".to_string());

    let kernel = Command::new("uname")
        .arg("-r")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let uptime = Command::new("uptime")
        .arg("-p")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let cpu_count = std::thread::available_parallelism()
        .map(|cores| cores.get())
        .unwrap_or(1);

    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let memory_total = parse_meminfo(&meminfo, "MemTotal:");
    let memory_available = parse_meminfo(&meminfo, "MemAvailable:");

    SystemInfo {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        build_date: build_date(),
        hostname,
        os,
        kernel,
        uptime,
        cpu_count,
        memory_total,
        memory_available,
    }
}

fn parse_meminfo(content: &str, key: &str) -> String {
    content
        .lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1))
        .map(|kb| {
            let kb: u64 = kb.parse().unwrap_or(0);
            format_bytes(kb * 1024)
        })
        .unwrap_or_else(|| "unknown".to_string())
}

fn format_bytes(bytes: u64) -> String {
    const GB: u64 = 1024 * 1024 * 1024;
    const MB: u64 = 1024 * 1024;

    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else {
        format!("{:.0} MB", bytes as f64 / MB as f64)
    }
}

pub async fn check_dependencies() -> Result<Vec<DependencyStatus>, String> {
    let distro = crate::platform::detect();

    // Binary name -> package name, varying per distribution family.
    let dependencies: Vec<(&str, &str)> = match distro {
        crate::platform::Distro::Debian => vec![
            ("qemu-img", "qemu-utils"),
            ("targetcli", "targetcli-fb"),
            ("dhcpd", "isc-dhcp-server"),
            ("in.tftpd", "tftpd-hpa"),
            ("exportfs", "nfs-kernel-server"),
            ("apache2", "apache2"),
            ("smbd", "samba"),
            ("wakeonlan", "wakeonlan"),
            ("zfs", "zfsutils-linux"),
            ("wlfreerdp3", "freerdp3-wayland"),
            ("xfreerdp3", "freerdp3-x11"),
            ("iftop", "iftop"),
        ],
        crate::platform::Distro::RedHat => vec![
            ("qemu-img", "qemu-img"),
            ("targetcli", "targetcli"),
            ("dhcpd", "dhcp-server"),
            ("in.tftpd", "tftp-server"),
            ("exportfs", "nfs-utils"),
            ("httpd", "httpd"),
            ("smbd", "samba"),
            ("wol", "wol"),
            ("zfs", "zfs"),
            ("wlfreerdp", "freerdp"),
            ("xfreerdp", "freerdp"),
            ("iftop", "iftop"),
        ],
        crate::platform::Distro::Arch => vec![
            ("qemu-img", "qemu"),
            ("targetcli", "targetcli-fb"),
            ("dhcpd", "dhcp"),
            ("in.tftpd", "tftp-hpa"),
            ("exportfs", "nfs-utils"),
            ("httpd", "apache"),
            ("smbd", "samba"),
            ("wakeonlan", "wakeonlan"),
            ("zfs", "zfs"),
            ("wlfreerdp", "freerdp"),
            ("xfreerdp", "freerdp"),
            ("iftop", "iftop"),
        ],
    };

    let mut handles = Vec::new();

    for (cmd, name) in dependencies {
        let cmd = cmd.to_string();
        let name = name.to_string();
        // `which`, package-manager probes, and process spawning are blocking;
        // a blocking pool keeps them from starving the async workers.
        handles.push(tokio::task::spawn_blocking(move || {
            let output = Command::new("which").arg(&cmd).output();
            let binary_found = output.map(|o| o.status.success()).unwrap_or(false);
            let installed = crate::platform::is_package_installed(distro, &name) || binary_found;

            let version = crate::platform::package_version(distro, &name);

            DependencyStatus {
                name,
                installed,
                version,
            }
        }));
    }

    let mut statuses = Vec::new();
    for handle in handles {
        match handle.await {
            Ok(status) => statuses.push(status),
            Err(e) => return Err(format!("Task join error: {}", e)),
        }
    }

    Ok(statuses)
}

// Both desktop and terminal setup install the same validated rule. Positional
// arguments keep account names and command lists out of shell source code.
const AUTHORIZATION_SCRIPT: &str = r#"set -eu
umask 077
mkdir -p /etc/sudoers.d
rule=$(mktemp /etc/sudoers.d/.diskless-manager.XXXXXX)
trap 'rm -f "$rule"' EXIT
printf '%s ALL=(ALL) NOPASSWD: %s\n' "$1" "$2" > "$rule"
visudo -cf "$rule"
chmod 0440 "$rule"
mv -f "$rule" /etc/sudoers.d/diskless-manager
"#;

fn authorization_arguments() -> Result<(String, String), String> {
    let output = Command::new("/usr/bin/id")
        .arg("-un")
        .output()
        .map_err(|error| format!("Could not determine the server account: {error}"))?;
    if !output.status.success() {
        return Err("Could not determine the server account".to_string());
    }
    let user = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !valid_authorization_user(&user) {
        return Err("The server account name is not safe for a sudoers rule".to_string());
    }
    Ok((
        user,
        crate::platform::detect().privileged_commands().join(", "),
    ))
}

fn valid_authorization_user(user: &str) -> bool {
    let name = user.strip_suffix('$').unwrap_or(user);
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Command to run in a terminal on the server when a desktop prompt is unavailable.
pub fn terminal_authorization_command() -> String {
    let executable = std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "diskless-manager".to_string());
    format!("'{}' authorize", executable.replace('\'', "'\\''"))
}

fn authorization_failure(reason: &str) -> String {
    format!(
        "Application authorization failed: {}. Approval must happen on the server computer. Run {} in a terminal on that server, enter your sudo password there, then retry authorization.",
        reason.trim().trim_end_matches('.'), terminal_authorization_command()
    )
}

pub async fn setup_privileged_access() -> Result<String, String> {
    let configured = tokio::task::spawn_blocking(is_privileged_access_configured)
        .await
        .map_err(|error| authorization_failure(&error.to_string()))?;
    if configured {
        return Ok("Privileged access is already configured".to_string());
    }
    let (user, commands) =
        authorization_arguments().map_err(|error| authorization_failure(&error))?;
    let mut command = tokio::process::Command::new("pkexec");
    command
        // Without a desktop agent, fail with recovery instructions rather than
        // attempting to read a password from the web server's stdin.
        .args([
            "--disable-internal-agent",
            "sh",
            "-c",
            AUTHORIZATION_SCRIPT,
            "diskless-authorize",
            &user,
            &commands,
        ])
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(90), command.output())
        .await
        .map_err(|_| authorization_failure("The server's authorization prompt timed out"))?
        .map_err(|error| authorization_failure(&format!("Could not start Polkit: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = if stderr.trim().is_empty() {
            format!("Polkit exited with {}", output.status)
        } else {
            stderr.trim().to_string()
        };
        return Err(authorization_failure(&reason));
    }
    if !is_privileged_access_configured() {
        return Err(authorization_failure(
            "The installed rule did not grant the required access",
        ));
    }
    Ok("Privileged access configured successfully".to_string())
}

/// Authorize from a server terminal; sudo reads its password directly from the TTY.
pub fn authorize_from_terminal() -> Result<(), String> {
    let (user, commands) = authorization_arguments()?;
    println!("Granting {user} passwordless access to the application's administrative commands.");
    let status = Command::new("sudo")
        .args([
            "sh",
            "-c",
            AUTHORIZATION_SCRIPT,
            "diskless-authorize",
            &user,
            &commands,
        ])
        .status()
        .map_err(|error| format!("Could not start sudo: {error}"))?;
    if !status.success() {
        return Err(format!("Authorization failed ({status}); the existing rule was not replaced unless validation succeeded"));
    }
    println!("Privileged access configured. Retry authorization in your browser.");
    Ok(())
}

/// Whether privileged access has already been granted. The sudoers rule lives
/// in a root-only mode-0440 file that the app process (a regular user) cannot
/// read, so probe the grant indirectly: `sudo -n` with one of the exact
/// passwordless-command paths only succeeds when the diskless-manager rule
/// exists. `-n` prevents prompts; `-k` excludes cached password credentials.
pub fn is_privileged_access_configured() -> bool {
    [
        ["-n", "-k", "/usr/bin/systemctl", "--version"].as_slice(),
        [
            "-n",
            "-k",
            "/usr/bin/diskless-manager",
            "internal-linux-image",
            "--authorization-check",
        ]
        .as_slice(),
    ]
    .into_iter()
    .all(|arguments| {
        let Ok(output) = std::process::Command::new("sudo").args(arguments).output() else {
            return false;
        };
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        output.status.success() && !stderr.contains("password is required")
    })
}

pub async fn get_network_interfaces() -> Result<Vec<String>, String> {
    Ok(crate::utils::network::list_interfaces())
}

pub async fn get_interface_ip(interface: String) -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(move || crate::utils::network::get_interface_ip(&interface))
        .await
        .map_err(|error| format!("interface address task failed: {error}"))
}

pub async fn detect_server_network() -> Result<NetworkDetection, String> {
    // Enumerates interfaces through `ip`/`hostname` subprocesses; run it on the
    // blocking pool instead of an async worker.
    tokio::task::spawn_blocking(collect_server_network)
        .await
        .map_err(|error| format!("network detection task failed: {error}"))
}

fn collect_server_network() -> NetworkDetection {
    let interfaces_names = crate::utils::network::list_interfaces();
    let mut interfaces = Vec::new();
    let mut primary_interface = None;
    let mut primary_ip = None;
    let mut primary_mask = None;

    for name in interfaces_names {
        let (ip, mask) = crate::utils::network::get_interface_ip_and_mask(&name);

        if primary_interface.is_none() && ip.is_some() {
            primary_interface = Some(name.clone());
            primary_ip = ip.clone();
            primary_mask = mask.clone();
        }
        interfaces.push(InterfaceInfo {
            name: name.clone(),
            ip,
            mask,
        });
    }

    let hostname = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    let domain = crate::utils::network::get_domain();
    let gateway = crate::utils::network::get_gateway();
    let dns = crate::utils::network::get_dns();

    NetworkDetection {
        interfaces,
        primary_interface,
        primary_ip,
        primary_mask,
        gateway,
        dns,
        hostname,
        domain,
    }
}

/// Test SSH connectivity to a remote host
pub async fn test_ssh_connection(request: SshTestRequest) -> Result<SshTestResult, String> {
    let start_time = std::time::Instant::now();

    // Create SSH config for Windows
    let config = SshConfig {
        connection_timeout: 10,
        command_timeout: 30,
        port: request.port.unwrap_or(22),
        username: request.username,
        password: request.password,
        disable_host_key_verification: false,
        max_retries: 1,
    };

    let executor = SshExecutor::with_config(config);

    // Test basic connectivity first
    match executor.check_connectivity(&request.host).await {
        Ok(true) => {
            // Try a simple command to verify it works
            match executor
                .execute_command(&request.host, "echo 'SSH connection successful'")
                .await
            {
                Ok(result) => {
                    let duration_ms = start_time.elapsed().as_millis() as u64;
                    Ok(SshTestResult {
                        success: true,
                        message: "SSH connection and command execution successful".to_string(),
                        duration_ms,
                        command_output: Some(result.stdout),
                    })
                }
                Err(e) => {
                    let duration_ms = start_time.elapsed().as_millis() as u64;
                    Ok(SshTestResult {
                        success: false,
                        message: format!("SSH connected but command failed: {}", e),
                        duration_ms,
                        command_output: None,
                    })
                }
            }
        }
        Ok(false) => {
            let duration_ms = start_time.elapsed().as_millis() as u64;
            Ok(SshTestResult {
                success: false,
                message: "SSH connection failed - check host, port, and credentials".to_string(),
                duration_ms,
                command_output: None,
            })
        }
        Err(e) => {
            let duration_ms = start_time.elapsed().as_millis() as u64;
            Ok(SshTestResult {
                success: false,
                message: format!("SSH connection error: {}", e),
                duration_ms,
                command_output: None,
            })
        }
    }
}

/// Execute a custom SSH command on a remote host
pub async fn execute_ssh_command(
    host: String,
    username: String,
    password: Option<String>,
    command: String,
) -> Result<SshTestResult, String> {
    let start_time = std::time::Instant::now();

    // Create SSH config for Windows
    let config = SshConfig {
        connection_timeout: 10,
        command_timeout: 60, // Longer timeout for custom commands
        port: 22,
        username,
        password,
        disable_host_key_verification: false,
        max_retries: 1,
    };

    let executor = SshExecutor::with_config(config);

    match executor.execute_command(&host, &command).await {
        Ok(result) => {
            let duration_ms = start_time.elapsed().as_millis() as u64;
            Ok(SshTestResult {
                success: result.exit_code == 0,
                message: if result.exit_code == 0 {
                    "Command executed successfully".to_string()
                } else {
                    format!("Command failed with exit code {}", result.exit_code)
                },
                duration_ms,
                command_output: Some(format!(
                    "STDOUT:\n{}\nSTDERR:\n{}",
                    result.stdout, result.stderr
                )),
            })
        }
        Err(e) => {
            let duration_ms = start_time.elapsed().as_millis() as u64;
            Ok(SshTestResult {
                success: false,
                message: format!("SSH execution error: {}", e),
                duration_ms,
                command_output: None,
            })
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WindowsSystemInfo {
    pub computer_name: String,
    pub os_version: String,
    pub architecture: String,
    pub total_memory: String,
    pub available_memory: String,
    pub cpu_info: String,
}

/// Get system information from a Windows machine via SSH
pub async fn get_windows_system_info(
    host: String,
    username: String,
    password: Option<String>,
) -> Result<WindowsSystemInfo, String> {
    let config = SshConfig {
        connection_timeout: 10,
        command_timeout: 30,
        port: 22,
        username,
        password,
        disable_host_key_verification: false,
        max_retries: 1,
    };

    let executor = SshExecutor::with_config(config);

    // PowerShell command to get system info
    let ps_command = r#"
        $info = Get-ComputerInfo
        Write-Output "COMPUTER_NAME:$($env:COMPUTERNAME)"
        Write-Output "OS_VERSION:$($info.WindowsProductName) $($info.WindowsVersion)"
        Write-Output "ARCHITECTURE:$($info.CsProcessors[0].Architecture)"
        Write-Output "TOTAL_MEMORY:$([math]::Round($info.TotalPhysicalMemory/1GB, 2)) GB"
        Write-Output "AVAILABLE_MEMORY:$([math]::Round($info.AvailablePhysicalMemory/1GB, 2)) GB"
        Write-Output "CPU_INFO:$($info.CsProcessors[0].Name)"
    "#;

    let command = format!("powershell.exe -Command \"{}\"", ps_command);

    match executor.execute_command(&host, &command).await {
        Ok(result) if result.exit_code == 0 => {
            let mut info = WindowsSystemInfo {
                computer_name: "Unknown".to_string(),
                os_version: "Unknown".to_string(),
                architecture: "Unknown".to_string(),
                total_memory: "Unknown".to_string(),
                available_memory: "Unknown".to_string(),
                cpu_info: "Unknown".to_string(),
            };

            // Parse the output
            for line in result.stdout.lines() {
                if let Some((key, value)) = line.split_once(':') {
                    match key {
                        "COMPUTER_NAME" => info.computer_name = value.to_string(),
                        "OS_VERSION" => info.os_version = value.to_string(),
                        "ARCHITECTURE" => info.architecture = value.to_string(),
                        "TOTAL_MEMORY" => info.total_memory = value.to_string(),
                        "AVAILABLE_MEMORY" => info.available_memory = value.to_string(),
                        "CPU_INFO" => info.cpu_info = value.to_string(),
                        _ => {}
                    }
                }
            }

            Ok(info)
        }
        Ok(result) => Err(format!(
            "Command failed with exit code {}: {}",
            result.exit_code, result.stderr
        )),
        Err(e) => Err(format!("SSH execution failed: {}", e)),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshTestRequest {
    pub host: String,
    pub username: String,
    pub port: Option<u16>,
    pub password: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SshTestResult {
    pub success: bool,
    pub message: String,
    pub duration_ms: u64,
    pub command_output: Option<String>,
}

pub async fn install_package(service: String) -> Result<String, String> {
    crate::platform::install_package(&service).await
}

#[cfg(test)]
mod authorization_tests {
    use super::valid_authorization_user;

    #[test]
    fn sudoers_account_names_reject_shell_and_rule_injection() {
        for name in ["rabistha", "diskless-manager", "_service", "machine$"] {
            assert!(valid_authorization_user(name), "{name}");
        }
        for name in [
            "",
            "-root",
            "root ALL=(ALL)",
            "root\nALL",
            "x'; id",
            "a$b",
            "$(id)",
        ] {
            assert!(!valid_authorization_user(name), "{name}");
        }
    }
}
