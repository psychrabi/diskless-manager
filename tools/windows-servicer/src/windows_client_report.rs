//! Managed-client driver reporting.
//!
//! `report-client` runs inside a working managed Windows client. It determines
//! the Boot NIC, exports that adapter's third-party driver package with
//! `pnputil /export-driver`, and POSTs the report contract to the server's
//! public report endpoint. Trust comes from the client's live iSCSI session,
//! so the per-client configuration carries only the server URL and client ID:
//! no shared credential is embedded in the common image, and archive contents
//! are never logged.

use crate::windows_boot_arming::BootNicDriverFlags;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// Retry budget shared by the boot-time service and the `--retry` CLI flag:
/// an iSCSI session or the network may not be settled immediately after boot.
pub const REPORT_ATTEMPTS: usize = 6;
pub const REPORT_RETRY_DELAY: Duration = Duration::from_secs(10);
const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// Identity and inventory posted to `/api/pxe/network-drivers/reports`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub target_iqn: String,
    pub windows_version: String,
    pub architecture: String,
    pub boot_nic_ids: Vec<String>,
    /// Exact Plug and Play instance of the adapter carrying the system disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_nic_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_nic_driver: Option<BootNicDriverFlags>,
    /// Exact candidate image revision under test. Set only on a designated
    /// test client via the reporter configuration; otherwise absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_revision: Option<String>,
    /// Boot NIC hardware ID observed for this boot, sent with a test claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_nic_id: Option<String>,
}

impl ClientReport {
    pub fn validate(&self) -> Result<()> {
        if self
            .client_id
            .as_deref()
            .is_some_and(|client_id| client_id.trim().is_empty())
            || self.target_iqn.trim().is_empty()
            || self.windows_version.trim().is_empty()
            || self.architecture.trim().is_empty()
        {
            bail!("target_iqn, windows_version, and architecture are required");
        }
        if self.boot_nic_ids.is_empty() {
            bail!("at least one Boot NIC hardware ID is required");
        }
        Ok(())
    }
}

/// Per-client reporter configuration. Protected by file ACLs (SYSTEM +
/// Administrators); contains no secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReporterConfig {
    pub server_url: String,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub export_package: bool,
    /// Candidate revision this client is designated to test. Only set on the
    /// disposable test client; the server promotes the revision solely when
    /// this claim matches the open candidate and the iSCSI session is live.
    #[serde(default)]
    pub image_revision: Option<String>,
    #[serde(default)]
    pub installation_verification: bool,
}

fn verification_response(status: u16, body: &str) -> Result<bool> {
    match status {
        204 => Ok(false),
        200 => {
            let response: serde_json::Value =
                serde_json::from_str(body).context("invalid installation verification response")?;
            anyhow::ensure!(
                response["status"] == "verified",
                "verification was not accepted"
            );
            Ok(true)
        }
        _ => bail!("installation verification returned HTTP {status}"),
    }
}

impl ReporterConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read reporter config {}", path.display()))?;
        let config: Self =
            serde_json::from_str(&content).context("invalid reporter configuration JSON")?;
        if config.server_url.trim().is_empty()
            || config
                .client_id
                .as_deref()
                .is_some_and(|client_id| client_id.trim().is_empty())
        {
            bail!("reporter configuration requires server_url and a non-empty optional client_id");
        }
        Ok(config)
    }

    pub fn report_endpoint(&self) -> Result<String> {
        let base = self.server_url.trim();
        anyhow::ensure!(
            !base.chars().any(char::is_whitespace)
                && !base.chars().any(char::is_control)
                && !base.contains('?')
                && !base.contains('#'),
            "reporter server_url must not contain whitespace, query parameters, or a fragment"
        );
        let rest = base
            .strip_prefix("http://")
            .or_else(|| base.strip_prefix("https://"))
            .context("reporter server_url must use http or https")?;
        let authority = rest.split('/').next().unwrap_or_default();
        anyhow::ensure!(!authority.is_empty(), "reporter server_url has no host");
        anyhow::ensure!(
            !authority.contains('@'),
            "reporter server_url must not contain credentials"
        );
        let base = base.trim_end_matches('/');
        if base.is_empty() {
            bail!("reporter configuration requires server_url");
        }
        Ok(format!("{base}/api/pxe/network-drivers/reports"))
    }
}

/// The diagnostic log path for a workspace directory. Shared with the GUI so
/// failures can point at the same file the operation wrote.
pub fn log_path(base: &Path) -> PathBuf {
    base.join("logs").join("client.log")
}

/// Best-effort diagnostic log for client-side operations. Entries append to
/// `logs\client.log` beside the reporter configuration (or beside a driver
/// root's parent for local installs) and rotate to `client.log.1` once the
/// file grows past `MAX_LOG_BYTES`. A failed log write is discarded: a missing
/// log must never block a report or a driver installation.
pub struct ClientLog {
    path: PathBuf,
}

impl ClientLog {
    /// Log for the workspace that contains `base` (a configuration file's
    /// directory or a driver root's parent).
    pub fn for_directory(base: &Path) -> Self {
        Self {
            path: log_path(base),
        }
    }

    /// Log beside the reporter configuration file.
    pub fn for_config(config_path: &Path) -> Self {
        Self::for_directory(config_path.parent().unwrap_or_else(|| Path::new(".")))
    }

    pub fn write(&self, message: &str) {
        let _ = self.append(message);
    }

    fn append(&self, message: &str) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if self.path.exists() && std::fs::metadata(&self.path)?.len() > MAX_LOG_BYTES {
            let rotated = self.path.with_extension("log.1");
            let _ = std::fs::remove_file(&rotated);
            std::fs::rename(&self.path, rotated)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(file, "{} {}", format_utc(unix_seconds_now()), message)
    }
}

fn unix_seconds_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Render a Unix timestamp as UTC ISO 8601 without a time-zone database: the
/// days-since-epoch to civil-date conversion follows Howard Hinnant's algorithm.
pub(crate) fn format_utc(timestamp: u64) -> String {
    let (year, month, day) = civil_from_days((timestamp / 86_400) as i64);
    let second_of_day = timestamp % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        second_of_day / 3600,
        (second_of_day % 3600) / 60,
        second_of_day % 60
    )
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

/// A physical network adapter as reported by PowerShell.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct NetAdapter {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "MacAddress")]
    pub mac_address: String,
    #[serde(rename = "InterfaceDescription")]
    pub description: String,
    #[serde(rename = "Status")]
    pub status: String,
    #[serde(rename = "ServiceName", default)]
    pub service_name: String,
    #[serde(rename = "BootNicDriver", default)]
    pub boot_nic_driver: Option<BootNicDriverFlags>,
    #[serde(rename = "PnPDeviceID")]
    pub pnp_device_id: String,
    #[serde(rename = "HardwareIds", default)]
    pub hardware_ids: Vec<String>,
    #[serde(rename = "PublishedInf", default)]
    pub published_inf: String,
    #[serde(rename = "TargetIqn")]
    pub target_iqn: String,
}

pub(crate) fn run_bounded(program: &str, args: &[&str]) -> Result<String> {
    run_with_timeout(program, args, COMMAND_TIMEOUT)
}

/// Run a bounded command that may also exit with one of `accepted` codes.
pub(crate) fn run_accepting(program: &str, args: &[&str], accepted: &[i32]) -> Result<()> {
    run_with_timeout_accepting(program, args, COMMAND_TIMEOUT, accepted).map(drop)
}

fn run_with_timeout(program: &str, args: &[&str], timeout: Duration) -> Result<String> {
    run_with_timeout_accepting(program, args, timeout, &[0]).map(|(stdout, _)| stdout)
}

fn run_with_timeout_accepting(
    program: &str,
    args: &[&str],
    timeout: Duration,
    accepted_exit_codes: &[i32],
) -> Result<(String, i32)> {
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to execute {program}"))?;
    let mut stdout = child.stdout.take().context("child stdout unavailable")?;
    let mut stderr = child.stderr.take().context("child stderr unavailable")?;
    let stdout_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).map(|_| bytes)
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .context("failed waiting for child process")?
        {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{program} exceeded the {timeout:?} timeout");
        }
        thread::sleep(Duration::from_millis(50));
    };
    let stdout = stdout_reader
        .join()
        .map_err(|_| anyhow::anyhow!("{program} stdout reader panicked"))??;
    let stderr = stderr_reader
        .join()
        .map_err(|_| anyhow::anyhow!("{program} stderr reader panicked"))??;
    let exit_code = status
        .code()
        .context("child process terminated without an exit code")?;
    if !accepted_exit_codes.contains(&exit_code) {
        bail!(
            "{program} failed with exit code {exit_code}: {}",
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    Ok((String::from_utf8_lossy(&stdout).into_owned(), exit_code))
}

/// Parse `Get-NetAdapter ... | ConvertTo-Json` output.
pub fn parse_net_adapters(json: &str) -> Result<Vec<NetAdapter>> {
    let trimmed = json.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        Ok(serde_json::from_str(trimmed).context("invalid adapter inventory JSON")?)
    } else {
        Ok(vec![
            serde_json::from_str(trimmed).context("invalid adapter inventory JSON")?
        ])
    }
}

/// Normalize a raw architecture token to the catalog spelling.
pub fn normalize_architecture(token: &str) -> String {
    match token.trim().to_ascii_lowercase().as_str() {
        "amd64" | "x86_64" | "x64" | "64-bit" => "x64".to_string(),
        "i386" | "i686" | "x86" | "32-bit" => "x86".to_string(),
        "aarch64" | "arm64" => "arm64".to_string(),
        other => other.to_string(),
    }
}

fn is_exportable_published_inf(inf_name: &str) -> bool {
    let inf_name = inf_name.to_ascii_lowercase();
    let Some(number) = inf_name
        .strip_prefix("oem")
        .and_then(|name| name.strip_suffix(".inf"))
    else {
        return false;
    };
    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
}

/// Invoke the client reporting flow. Windows-only; every step runs as a
/// bounded subprocess so a hung tool cannot block boot.
pub fn run_report_client(config_path: &Path) -> Result<()> {
    anyhow::ensure!(
        cfg!(windows),
        "client reporting runs on a managed Windows client"
    );
    let log = ClientLog::for_config(config_path);
    let result =
        ReporterConfig::load(config_path).and_then(|config| report_flow(config, &log, false));
    match &result {
        Ok(()) => log.write("client report finished"),
        Err(error) => log.write(&format!("client report failed: {error:#}")),
    }
    result
}

/// Collect the live boot flag without exporting drivers or claiming a boot test.
pub fn run_boot_nic_check(config_path: &Path) -> Result<()> {
    anyhow::ensure!(
        cfg!(windows),
        "the Boot NIC check runs on a managed Windows client"
    );
    let mut config = ReporterConfig::load(config_path)?;
    config.export_package = false;
    config.image_revision = None;
    config.installation_verification = false;
    report_flow(config, &ClientLog::for_config(config_path), true)
}

/// Run the reporting flow with the bounded retry budget shared by the
/// boot-time service and the `--retry` CLI flag.
pub fn run_report_client_with_retry(
    config_path: &Path,
    attempts: usize,
    delay: Duration,
) -> Result<()> {
    anyhow::ensure!(
        cfg!(windows),
        "client reporting runs on a managed Windows client"
    );
    retry_report(attempts, delay, || run_report_client(config_path))
}

/// Verify the server is reachable with a HEAD request. Any HTTP status counts
/// as success: the report endpoint answers POSTs, so even 405 proves the
/// service is up. Backs the GUI's "Test server connection" operation.
#[cfg(all(windows, feature = "gui"))]
pub fn test_server_connection(config_path: &Path) -> Result<()> {
    anyhow::ensure!(
        cfg!(windows),
        "server connectivity tests run on a managed Windows client"
    );
    let log = ClientLog::for_config(config_path);
    let result = ReporterConfig::load(config_path)
        .and_then(|config| test_server_connection_with_log(&config, &log));
    match &result {
        Ok(()) => log.write("server connection test succeeded"),
        Err(error) => log.write(&format!("server connection test failed: {error:#}")),
    }
    result
}

#[cfg(all(windows, feature = "gui"))]
fn test_server_connection_with_log(config: &ReporterConfig, log: &ClientLog) -> Result<()> {
    let endpoint = config.report_endpoint()?;
    log.write(&format!("testing server connection to {endpoint}"));
    let (status, _) = report_http(&endpoint, None, false)?;
    log.write(&format!("server responded with HTTP {status}"));
    Ok(())
}

/// Reboot the client so freshly installed drivers take effect. The restart is
/// scheduled 5 seconds out so pending output can flush. Requires elevation or
/// the shutdown privilege.
#[cfg(all(windows, feature = "gui"))]
pub fn restart_client() -> Result<()> {
    anyhow::ensure!(cfg!(windows), "client restarts run on Windows");
    run_bounded("shutdown.exe", &["/r", "/t", "5", "/f"])?;
    Ok(())
}

/// Relaunch this application with administrator rights through UAC. On
/// success the elevated copy takes over and this process exits with 0; a
/// cancelled UAC prompt surfaces as an error instead.
#[cfg(all(windows, feature = "gui"))]
pub fn restart_elevated() -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    anyhow::ensure!(
        !crate::is_elevated(),
        "this application is already elevated"
    );
    let exe = std::env::current_exe().context("failed to resolve this executable")?;
    let exe: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let verb: Vec<u16> = "runas".encode_utf16().chain([0]).collect();
    // Both strings are NUL-terminated and live through the synchronous launch call.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            exe.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    anyhow::ensure!(
        result as isize > 32,
        "elevated relaunch failed (ShellExecuteW returned {})",
        result as isize
    );
    std::process::exit(0);
}

/// Collect and upload all third-party NIC packages installed on this client.
/// This is the explicit equivalent of a CCBoot "Collect Local NIC" operation.
pub fn run_collect_nic(config_path: &Path) -> Result<()> {
    anyhow::ensure!(
        cfg!(windows),
        "NIC collection runs on a managed Windows client"
    );
    let log = ClientLog::for_config(config_path);
    let result = ReporterConfig::load(config_path).and_then(|mut config| {
        config.export_package = true;
        report_flow(config, &log, false)
    });
    match &result {
        Ok(()) => log.write("NIC collection finished"),
        Err(error) => log.write(&format!("NIC collection failed: {error:#}")),
    }
    result
}

fn report_flow(config: ReporterConfig, log: &ClientLog, boot_nic_check: bool) -> Result<()> {
    let endpoint = config.report_endpoint()?;
    log.write(&format!("report endpoint {endpoint}"));
    let inventory_json = run_bounded(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            include_str!("../assets/report-inventory.ps1"),
        ],
    )?;
    let mut adapters = parse_net_adapters(&inventory_json)?;
    anyhow::ensure!(
        adapters.len() == 1,
        "iSCSI boot adapter inventory is ambiguous"
    );
    let boot = adapters
        .pop()
        .context("iSCSI boot adapter was not reported")?;
    let boot_nic_driver = if boot_nic_check {
        Some(
            boot.boot_nic_driver
                .context("could not read BootFlags for the Boot NIC driver")?,
        )
    } else {
        None
    };
    anyhow::ensure!(
        !boot.hardware_ids.is_empty(),
        "Boot NIC has no PnP hardware IDs"
    );
    log.write(&format!(
        "boot adapter {} ({}) exposes {} hardware id(s)",
        boot.name,
        boot.pnp_device_id,
        boot.hardware_ids.len()
    ));
    let os = run_bounded(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$os = Get-ComputerInfo -Property OsName,OsArchitecture,WindowsVersion | ConvertTo-Json -Compress; $os",
        ],
    )?;
    let (windows_version, architecture) = parse_os_info(&os)?;

    if let Some(driver) = &boot_nic_driver {
        log.write(&format!(
            "boot NIC driver {}: network boot flag {}",
            driver.service,
            if driver.network_boot_enabled() {
                "set"
            } else {
                "missing"
            }
        ));
    }
    let report = ClientReport {
        client_id: config.client_id.clone(),
        target_iqn: boot.target_iqn.clone(),
        windows_version,
        architecture,
        boot_nic_ids: boot.hardware_ids.clone(),
        boot_nic_instance_id: Some(boot.pnp_device_id.clone()),
        boot_nic_driver,
        image_revision: config
            .image_revision
            .clone()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()),
        boot_nic_id: boot.hardware_ids.first().cloned(),
    };
    report.validate()?;

    if config.installation_verification {
        log.write("installation verification requested");
        if post_verification(&config, &report, &boot.mac_address)? {
            log.write("installation verified; shutting down");
            run_bounded("shutdown.exe", &["/s", "/t", "0", "/f"])
                .context("verified installation could not be shut down")?;
            return Ok(());
        }
        log.write(
            "installation verification was not published; continuing with the standard report",
        );
        let mut config = config;
        config.installation_verification = false;
        return report_flow(config, log, false);
    }

    // The console is optional: a failure is logged and never blocks the report.
    if let Err(error) = crate::windows_remote_console::ensure(
        &config.server_url,
        config.client_id.as_deref(),
        &boot.target_iqn,
        &|message| log.write(message),
    ) {
        log.write(&format!("remote console unavailable: {error:#}"));
    }

    let exported = if config.export_package {
        let infs = collect_published_nic_infs()?;
        log.write(&format!(
            "exporting {} published NIC package(s)",
            infs.len()
        ));
        Some(export_driver_packages(&infs)?)
    } else {
        None
    };
    post_report(
        &endpoint,
        &report,
        exported.as_ref().map(|(_, path)| path.as_path()),
    )?;
    Ok(())
}

fn post_verification(config: &ReporterConfig, report: &ClientReport, mac: &str) -> Result<bool> {
    config.report_endpoint()?;
    let endpoint = format!(
        "{}/api/pxe/installation-verifications",
        config.server_url.trim_end_matches('/')
    );
    let attempt = report
        .target_iqn
        .rsplit('.')
        .next()
        .context("verification target omitted the attempt number")?
        .parse::<i64>()
        .context("verification target has an invalid attempt number")?;
    let temp = tempfile::tempdir().context("failed to stage verification report")?;
    let body_path = temp.path().join("verification.json");
    std::fs::write(
        &body_path,
        serde_json::to_vec(&serde_json::json!({
            "target_iqn": &report.target_iqn,
            "attempt": attempt,
            "os_family": "windows",
            "os_version": &report.windows_version,
            "architecture": &report.architecture,
            "boot_nic_ids": &report.boot_nic_ids,
            "boot_nic_mac": mac,
        }))?,
    )?;
    let (status, body) = report_http(&endpoint, Some(("application/json", &body_path)), true)?;
    verification_response(status, &body)
}

fn retry_report<F>(attempts: usize, delay: Duration, mut report: F) -> Result<()>
where
    F: FnMut() -> Result<()>,
{
    anyhow::ensure!(attempts > 0, "at least one report attempt is required");
    let mut last_error = None;
    for attempt in 0..attempts {
        match report() {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts {
            thread::sleep(delay);
        }
    }
    Err(last_error.expect("one attempt always records an error"))
}

/// Parse `Get-ComputerInfo` JSON into `(windows_version, architecture)`.
pub fn parse_os_info(json: &str) -> Result<(String, String)> {
    #[derive(Deserialize)]
    struct OsInfo {
        #[serde(rename = "OsName", default)]
        os_name: String,
        #[serde(rename = "OsArchitecture", default)]
        architecture: String,
        #[serde(rename = "WindowsVersion", default)]
        version: String,
    }
    let info: OsInfo = serde_json::from_str(json.trim()).context("invalid OS inventory JSON")?;
    if info.os_name.trim().is_empty() {
        bail!("OS inventory has no OS name");
    }
    let version = if info.version.trim().is_empty() {
        info.os_name.trim().to_string()
    } else {
        format!("{} {}", info.os_name.trim(), info.version.trim())
    };
    Ok((version, normalize_architecture(&info.architecture)))
}

fn collect_published_nic_infs() -> Result<Vec<String>> {
    let json = run_bounded(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ids = @(Get-NetAdapter -Physical | ForEach-Object { $d = Get-PnpDevice -InstanceId $_.PnPDeviceID -ErrorAction SilentlyContinue; if ($d) { @(Get-CimInstance Win32_PnPSignedDriver | Where-Object { $_.DeviceID -eq $d.InstanceId } | Select-Object -ExpandProperty InfName) } } | Where-Object { $_ -match '^oem\\d+\\.inf$' } | Sort-Object -Unique); $ids | ConvertTo-Json -Compress",
        ],
    )?;
    let mut infs: Vec<String> = if json.trim_start().starts_with('[') {
        serde_json::from_str(&json).context("invalid NIC INF inventory JSON")?
    } else if json.trim().is_empty() || json.trim() == "null" {
        Vec::new()
    } else {
        vec![serde_json::from_str(json.trim()).context("invalid NIC INF inventory JSON")?]
    };
    infs.retain(|inf| is_exportable_published_inf(inf));
    anyhow::ensure!(
        !infs.is_empty(),
        "no exportable third-party NIC driver packages were found"
    );
    Ok(infs)
}

/// Outcome of one `pnputil /add-driver <inf> /install` attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NicDriverInstallOutcome {
    /// The package installed for a present device.
    Installed,
    /// The package installed; the device uses it after the next reboot.
    InstalledRebootRequired,
    /// pnputil exit 259: the package joined the driver store but no present
    /// device matched it (or a better driver is already bound). Benign; the
    /// package still serves future devices. Matches `assets/auto-adapt.ps1`.
    NoMatchingDevice,
}

impl std::fmt::Display for NicDriverInstallOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Installed => "installed",
            Self::InstalledRebootRequired => "installed; reboot required",
            Self::NoMatchingDevice => "no matching device",
        })
    }
}

/// One installed INF package and what happened to it.
#[derive(Debug, Clone, Serialize)]
pub struct NicDriverPackageResult {
    pub inf: String,
    pub outcome: NicDriverInstallOutcome,
}

#[derive(Debug, Clone, Serialize)]
pub struct NicDriverInstallResult {
    pub inf_count: usize,
    pub packages: Vec<NicDriverPackageResult>,
}

impl NicDriverInstallResult {
    /// Packages that installed for a present device (exit 0 or 3010).
    pub fn installed_count(&self) -> usize {
        self.packages
            .iter()
            .filter(|package| package.outcome != NicDriverInstallOutcome::NoMatchingDevice)
            .count()
    }

    pub fn no_matching_device_count(&self) -> usize {
        self.packages
            .iter()
            .filter(|package| package.outcome == NicDriverInstallOutcome::NoMatchingDevice)
            .count()
    }

    pub fn reboot_required(&self) -> bool {
        self.packages
            .iter()
            .any(|package| package.outcome == NicDriverInstallOutcome::InstalledRebootRequired)
    }
}

fn pnputil_install_outcome(exit_code: i32) -> Result<NicDriverInstallOutcome> {
    match exit_code {
        0 => Ok(NicDriverInstallOutcome::Installed),
        3010 => Ok(NicDriverInstallOutcome::InstalledRebootRequired),
        259 => Ok(NicDriverInstallOutcome::NoMatchingDevice),
        _ => bail!("pnputil failed with exit code {exit_code}"),
    }
}

/// Install collected or administrator-approved NIC packages into the local OS.
/// Exit 0 installs for a present device, 3010 installs with a reboot pending,
/// and 259 records a package that matched no present device (benign).
pub fn install_nic_drivers(root: &Path) -> Result<NicDriverInstallResult> {
    let log = ClientLog::for_directory(root.parent().unwrap_or(root));
    log.write(&format!(
        "NIC driver installation started from {}",
        root.display()
    ));
    let result = install_nic_drivers_with_log(root, &log);
    match &result {
        Ok(summary) => log.write(&format!(
            "NIC driver installation finished: {} package(s), {} installed, {} without a matching device, reboot required: {}",
            summary.inf_count,
            summary.installed_count(),
            summary.no_matching_device_count(),
            summary.reboot_required()
        )),
        Err(error) => log.write(&format!("NIC driver installation failed: {error:#}")),
    }
    result
}

fn install_nic_drivers_with_log(root: &Path, log: &ClientLog) -> Result<NicDriverInstallResult> {
    anyhow::ensure!(cfg!(windows), "NIC driver installation runs on Windows");
    anyhow::ensure!(
        crate::is_elevated(),
        "Run as administrator to install NIC drivers"
    );
    let infs = network_driver_infs(root)?;
    let mut packages = Vec::new();
    for inf in &infs {
        let (_, exit_code) = run_with_timeout_accepting(
            "pnputil",
            &[
                "/add-driver",
                inf.to_str()
                    .context("NIC driver path is not valid Unicode")?,
                "/install",
            ],
            COMMAND_TIMEOUT,
            &[0, 3010, 259],
        )
        .with_context(|| {
            format!(
                "failed to install NIC driver {}; earlier packages may already be installed",
                inf.display()
            )
        })?;
        let outcome = pnputil_install_outcome(exit_code)?;
        log.write(&format!("{}: {outcome}", inf.display()));
        packages.push(NicDriverPackageResult {
            inf: inf.display().to_string(),
            outcome,
        });
    }
    Ok(NicDriverInstallResult {
        inf_count: infs.len(),
        packages,
    })
}

fn network_driver_infs(root: &Path) -> Result<Vec<PathBuf>> {
    anyhow::ensure!(
        root.is_dir(),
        "NIC driver directory does not exist: {}",
        root.display()
    );
    let mut infs = Vec::new();
    collect_inf_files(root, &mut infs)?;
    infs.sort();
    infs.dedup();
    // An empty staging directory is a valid no-op: there is nothing to install.
    // A directory holding only non-network INFs is still an error below.
    if infs.is_empty() {
        return Ok(Vec::new());
    }
    let mut network_infs = Vec::new();
    for inf in infs {
        if crate::windows_inf::inspect_inf_file(&inf)?.is_network_class {
            network_infs.push(inf);
        }
    }
    anyhow::ensure!(
        !network_infs.is_empty(),
        "no network-class INF packages found under {}",
        root.display()
    );
    Ok(network_infs)
}

fn collect_inf_files(root: &Path, output: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        anyhow::ensure!(
            !entry.file_type()?.is_symlink(),
            "driver directory must not contain symbolic links"
        );
        let path = entry.path();
        if path.is_dir() {
            collect_inf_files(&path, output)?;
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("inf"))
        {
            output.push(path);
        }
    }
    Ok(())
}

/// Export every third-party driver package in this OS's driver store into
/// `dest` with `pnputil /export-driver *`. This is the local "capture all
/// drivers" operation: the server's NIC catalog only accepts NIC packages,
/// so a full capture stays on disk for an administrator to stage or archive.
/// Returns the number of INF packages written under `dest`.
pub fn collect_all_drivers(dest: &Path) -> Result<usize> {
    anyhow::ensure!(cfg!(windows), "driver capture runs on Windows");
    anyhow::ensure!(
        !dest.as_os_str().is_empty(),
        "a destination directory is required"
    );
    std::fs::create_dir_all(dest).with_context(|| {
        format!(
            "failed to create the driver capture directory {}",
            dest.display()
        )
    })?;
    // Log beside the capture directory so the export stays clean.
    let log = ClientLog::for_directory(dest.parent().unwrap_or(dest));
    log.write(&format!("driver capture started into {}", dest.display()));
    let result = collect_all_drivers_with_log(dest, &log);
    match &result {
        Ok(count) => log.write(&format!("driver capture finished: {count} package(s)")),
        Err(error) => log.write(&format!("driver capture failed: {error:#}")),
    }
    result
}

fn collect_all_drivers_with_log(dest: &Path, log: &ClientLog) -> Result<usize> {
    run_bounded(
        "pnputil",
        &[
            "/export-driver",
            "*",
            dest.to_str()
                .context("driver capture path is not valid Unicode")?,
        ],
    )
    .context("pnputil could not export the driver store")?;
    let mut infs = Vec::new();
    collect_inf_files(dest, &mut infs)?;
    anyhow::ensure!(
        !infs.is_empty(),
        "pnputil exported no third-party driver packages to {}",
        dest.display()
    );
    log.write(&format!("exported {} driver package(s)", infs.len()));
    Ok(infs.len())
}

/// Export the same driver bundle used by the managed-client upload.
pub fn export_nic_bundle(destination: &Path) -> Result<()> {
    anyhow::ensure!(cfg!(windows), "NIC collection runs on Windows");
    let (_staging, archive) = export_driver_packages(&collect_published_nic_infs()?)?;
    let directory = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut output = tempfile::NamedTempFile::new_in(directory)?;
    std::io::copy(&mut std::fs::File::open(archive)?, &mut output)?;
    output.as_file().sync_all()?;
    output.persist_noclobber(destination)?;
    Ok(())
}

fn write_nic_registry_manifest(
    root: &Path,
    adapters: &[crate::windows_local_boot::BootAdapter],
    flags: &std::collections::BTreeMap<String, u32>,
) -> Result<()> {
    let bindings: Vec<_> = adapters
        .iter()
        .map(|adapter| {
            serde_json::json!({
                "instance_id": adapter.id,
                "hardware_ids": adapter.hardware_ids,
                "service": adapter.service,
                "boot_flags": flags.get(&adapter.service.to_ascii_lowercase()),
            })
        })
        .collect();
    let mut manifest = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(root.join("diskless-nic-registry.json"))?;
    serde_json::to_writer_pretty(
        &mut manifest,
        &serde_json::json!({
            "schema_version": 1,
            "bindings": bindings,
        }),
    )?;
    Ok(())
}

/// Export published third-party NIC packages with pnputil. Export failure is
/// fatal: the caller must not report a successful collection with partial data.
fn export_driver_packages(inf_names: &[String]) -> Result<(tempfile::TempDir, PathBuf)> {
    anyhow::ensure!(
        !inf_names.is_empty(),
        "no NIC driver packages were selected for export"
    );
    for inf_name in inf_names {
        anyhow::ensure!(
            is_exportable_published_inf(inf_name),
            "NIC INF is not an exportable third-party package: {inf_name}"
        );
    }
    let staging = tempfile::tempdir().context("failed to create driver export directory")?;
    let target = staging.path().join("export");
    std::fs::create_dir_all(&target)?;
    for inf_name in inf_names {
        run_bounded(
            "pnputil",
            &[
                "/export-driver",
                inf_name,
                target
                    .to_str()
                    .context("driver export path is not valid Unicode")?,
            ],
        )
        .with_context(|| format!("failed to export driver package {inf_name}"))?;
    }
    // Best-effort: include NIC binding/boot registry metadata in the bundle.
    if let Ok(adapters) = crate::windows_local_boot::list_adapters() {
        let services: Vec<_> = adapters
            .iter()
            .map(|adapter| adapter.service.clone())
            .collect();
        if let Ok(armer) = crate::WindowsBootArmer::new() {
            if let Ok(inventory) = armer.inspect_running(&services) {
                let _ =
                    write_nic_registry_manifest(&target, &adapters, &inventory.driver_boot_flags);
            }
        }
    }
    let archive = staging.path().join("driver.zip");
    crate::windows_nexboot_adaptation::write_driver_bundle(&archive, &target, true)
        .context("failed to archive the exported driver package")?;
    Ok((staging, archive))
}

/// POST the multipart report. Archive bytes travel in the request body only;
/// nothing about the package or configuration is logged.
fn post_report(endpoint: &str, report: &ClientReport, archive: Option<&Path>) -> Result<()> {
    let boundary = "diskless-client-report";
    let temp = tempfile::tempdir().context("failed to create report upload staging directory")?;
    let body_path = temp.path().join("request.multipart");
    let mut body = std::fs::File::create(&body_path)?;
    write_multipart_body(&mut body, report, archive, boundary)?;
    drop(body);

    let (status, _) = report_http(
        endpoint,
        Some((
            &format!("multipart/form-data; boundary={boundary}"),
            &body_path,
        )),
        false,
    )?;
    ensure_report_accepted(status)
}

fn report_http(
    endpoint: &str,
    post: Option<(&str, &Path)>,
    read_body: bool,
) -> Result<(u16, String)> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut endpoint = reqwest::Url::parse(endpoint)?;
    let origin = endpoint.origin();
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    for _ in 0..=5 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "report request timed out");
        let request = if let Some((content_type, path)) = post {
            let file = std::fs::File::open(path)?;
            let length = file.metadata()?.len();
            client
                .post(endpoint.clone())
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .body(reqwest::blocking::Body::sized(file, length))
        } else {
            client.head(endpoint.clone())
        };
        let response = request
            .timeout(remaining)
            .send()
            .context("report request failed")?;
        let status = response.status().as_u16();
        if matches!(status, 307 | 308) || (post.is_none() && matches!(status, 301..=303)) {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .context("report redirect omitted its location")?
                .to_str()?;
            endpoint = endpoint.join(location)?;
            anyhow::ensure!(
                endpoint.origin() == origin,
                "report redirected outside the configured server origin"
            );
            continue;
        }
        let mut body = String::new();
        if read_body && status == 200 {
            response.take(64 * 1024 + 1).read_to_string(&mut body)?;
            anyhow::ensure!(
                body.len() <= 64 * 1024,
                "verification response exceeds 64 KiB"
            );
        }
        return Ok((status, body));
    }
    bail!("report exceeded the redirect limit")
}

fn ensure_report_accepted(status: u16) -> Result<()> {
    anyhow::ensure!(
        (200..300).contains(&status),
        "report rejected with HTTP {status}"
    );
    Ok(())
}

fn write_multipart_body(
    mut body: &mut impl Write,
    report: &ClientReport,
    archive: Option<&Path>,
    boundary: &str,
) -> Result<()> {
    let part = |name: &str, filename: Option<&str>, content_type: &str| {
        let mut header = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"");
        if let Some(filename) = filename {
            header.push_str(&format!("; filename=\"{filename}\""));
        }
        header.push_str(&format!("\r\nContent-Type: {content_type}\r\n\r\n"));
        header
    };
    body.write_all(part("report", None, "application/json").as_bytes())?;
    serde_json::to_writer(&mut body, report)?;
    body.write_all(b"\r\n")?;
    if let Some(archive) = archive {
        body.write_all(part("file", Some("driver.zip"), "application/zip").as_bytes())?;
        std::io::copy(&mut std::fs::File::open(archive)?, &mut body)
            .context("failed to stream the exported driver archive")?;
        body.write_all(b"\r\n")?;
    }
    write!(body, "--{boundary}--\r\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_resends_post_body_after_redirect() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/verify", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for (path, response) in [
                ("/verify", "HTTP/1.1 307 Temporary Redirect\r\nLocation: /verified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                ("/verified", "HTTP/1.1 200 OK\r\nContent-Length: 21\r\nConnection: close\r\n\r\n{\"status\":\"verified\"}"),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut input = BufReader::new(&mut stream);
                let mut request_line = String::new();
                input.read_line(&mut request_line).unwrap();
                assert_eq!(request_line, format!("POST {path} HTTP/1.1\r\n"));
                loop {
                    let mut header = String::new();
                    input.read_line(&mut header).unwrap();
                    assert!(!header.is_empty());
                    if header == "\r\n" { break; }
                }
                let mut body = [0; 2];
                input.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"{}");
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"{}").unwrap();
        let (status, body) =
            report_http(&endpoint, Some(("application/json", file.path())), true).unwrap();
        assert!(verification_response(status, &body).unwrap());
        server.join().unwrap();
    }

    #[test]
    fn report_upload_requires_http_success() {
        assert!(ensure_report_accepted(201).is_ok());
        assert!(ensure_report_accepted(302).is_err());
        assert!(ensure_report_accepted(403).is_err());
    }

    #[test]
    fn client_inventory_resolves_the_nic_from_its_selected_iscsi_session() {
        let script = include_str!("../assets/report-inventory.ps1");
        assert!(script.contains("Get-IscsiConnection -IscsiSession $targetSessions[0]"));
        // The boot session is chosen by following the Windows system disk, not by
        // assuming the client has exactly one connected iSCSI target.
        assert!(script.contains("Get-Partition -DriveLetter $env:SystemDrive"));
        assert!(script.contains("$_.Number -eq $systemDisk[0].Number"));
        assert!(!script.contains("Expected one connected iSCSI target IQN"));
    }

    #[test]
    fn verification_response_shuts_down_only_after_publication() {
        assert!(verification_response(200, r#"{"status":"verified"}"#).unwrap());
        assert!(!verification_response(204, "").unwrap());
        assert!(verification_response(200, r#"{"status":"pending"}"#).is_err());
        assert!(verification_response(503, "").is_err());
    }

    #[test]
    fn adapter_and_pnp_inventory_parse_single_and_multiple() {
        let single = r#"{"Name":"Ethernet","MacAddress":"02-00-00-00-00-01","InterfaceDescription":"Intel NIC","Status":"Up","ServiceName":"e1dexpress","PnPDeviceID":"PCI\\VEN_8086&DEV_15F3","HardwareIds":["PCI\\VEN_8086&DEV_15F3","PCI\\VEN_8086"],"PublishedInf":"oem10.inf","TargetIqn":"iqn.2026-01.example:client-1"}"#;
        assert_eq!(parse_net_adapters(single).unwrap().len(), 1);
        let array = format!("[{single},{single}]");
        assert_eq!(parse_net_adapters(&array).unwrap().len(), 2);
        assert!(parse_net_adapters("").unwrap().is_empty());
        let adapter = parse_net_adapters(single).unwrap().remove(0);
        assert_eq!(
            adapter.hardware_ids,
            ["PCI\\VEN_8086&DEV_15F3", "PCI\\VEN_8086"]
        );
        assert_eq!(adapter.published_inf, "oem10.inf");
        assert!(adapter.boot_nic_driver.is_none());
        let mut measured: serde_json::Value = serde_json::from_str(single).unwrap();
        measured["BootNicDriver"] = serde_json::json!({"service":"e1dexpress","flags":0});
        let adapter = parse_net_adapters(&measured.to_string()).unwrap().remove(0);
        assert!(!adapter.boot_nic_driver.unwrap().network_boot_enabled());
    }

    #[test]
    fn only_published_oem_inf_names_are_exportable() {
        assert!(is_exportable_published_inf("oem10.inf"));
        assert!(is_exportable_published_inf("OEM10.INF"));
        assert!(!is_exportable_published_inf("nete1.inf"));
        assert!(!is_exportable_published_inf(""));
        assert!(!is_exportable_published_inf("oem.inf"));
    }

    #[test]
    fn pnputil_install_exit_codes_map_to_outcomes() {
        assert_eq!(
            pnputil_install_outcome(0).unwrap(),
            NicDriverInstallOutcome::Installed
        );
        assert_eq!(
            pnputil_install_outcome(3010).unwrap(),
            NicDriverInstallOutcome::InstalledRebootRequired
        );
        assert_eq!(
            pnputil_install_outcome(259).unwrap(),
            NicDriverInstallOutcome::NoMatchingDevice
        );
        assert!(pnputil_install_outcome(1).is_err());
    }

    #[test]
    fn install_result_counts_and_reboot_flag_aggregate_the_packages() {
        let summary = NicDriverInstallResult {
            inf_count: 3,
            packages: vec![
                NicDriverPackageResult {
                    inf: "a.inf".to_string(),
                    outcome: NicDriverInstallOutcome::Installed,
                },
                NicDriverPackageResult {
                    inf: "b.inf".to_string(),
                    outcome: NicDriverInstallOutcome::InstalledRebootRequired,
                },
                NicDriverPackageResult {
                    inf: "c.inf".to_string(),
                    outcome: NicDriverInstallOutcome::NoMatchingDevice,
                },
            ],
        };
        assert_eq!(summary.installed_count(), 2);
        assert_eq!(summary.no_matching_device_count(), 1);
        assert!(summary.reboot_required());
        assert_eq!(
            summary.packages[1].outcome.to_string(),
            "installed; reboot required"
        );
    }

    #[test]
    fn collected_driver_directory_is_scanned_recursively() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("one.inf"), b"[Version]").unwrap();
        std::fs::write(dir.path().join("nested/two.INF"), b"[Version]").unwrap();
        std::fs::write(dir.path().join("nested/ignored.txt"), b"not a driver").unwrap();
        let mut files = Vec::new();
        collect_inf_files(dir.path(), &mut files).unwrap();
        files.sort();
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|path| path
            .extension()
            .unwrap()
            .to_string_lossy()
            .eq_ignore_ascii_case("inf")));
    }

    #[test]
    fn nic_install_preflight_excludes_other_device_classes() {
        let root = tempfile::tempdir().unwrap();
        let nic = root.path().join("nic.inf");
        std::fs::write(&nic, "[Version]\nSignature=\"$Windows NT$\"\nClass=Net\nClassGuid={4d36e972-e325-11ce-bfc1-08002be10318}\n").unwrap();
        std::fs::write(
            root.path().join("gpu.inf"),
            "[Version]\nSignature=\"$Windows NT$\"\nClass=Display\n",
        )
        .unwrap();
        assert_eq!(network_driver_infs(root.path()).unwrap(), vec![nic.clone()]);
        std::fs::remove_file(nic).unwrap();
        assert!(network_driver_infs(root.path()).is_err());
    }

    #[test]
    fn nic_install_preflight_accepts_an_empty_driver_root() {
        let root = tempfile::tempdir().unwrap();
        assert!(network_driver_infs(root.path()).unwrap().is_empty());
    }

    #[test]
    fn report_contract_round_trips_and_validates() {
        let report = ClientReport {
            target_iqn: "iqn.2026-01.example:client-1".into(),
            image_revision: Some("rev-9".into()),
            boot_nic_id: Some("PCI\\VEN_8086&DEV_15F3".into()),
            client_id: Some("client-1".into()),
            windows_version: "Windows 11 23H2".into(),
            architecture: "x64".into(),
            boot_nic_ids: vec!["PCI\\VEN_8086&DEV_15F3".into()],
            boot_nic_instance_id: Some(r"PCI\VEN_8086&DEV_15F3\3&11583659&0&FE".into()),
            boot_nic_driver: Some(BootNicDriverFlags {
                service: "e2fexpress".into(),
                flags: 4,
            }),
        };
        report.validate().unwrap();
        let json = serde_json::to_string(&report).unwrap();
        assert_eq!(serde_json::from_str::<ClientReport>(&json).unwrap(), report);
        let mut invalid = report.clone();
        invalid.boot_nic_ids.clear();
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn reporter_config_rejects_missing_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        std::fs::write(&path, r#"{"server_url":"","client_id":""}"#).unwrap();
        assert!(ReporterConfig::load(&path).is_err());
        std::fs::write(
            &path,
            r#"{"server_url":"http://192.0.2.1:8080/","client_id":"c1"}"#,
        )
        .unwrap();
        let config = ReporterConfig::load(&path).unwrap();
        assert_eq!(
            config.report_endpoint().unwrap(),
            "http://192.0.2.1:8080/api/pxe/network-drivers/reports"
        );
    }

    #[test]
    fn common_image_config_can_omit_client_id_and_keeps_report_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        std::fs::write(
            &path,
            r#"{"server_url":"https://manager.example","image_revision":"rev-9"}"#,
        )
        .unwrap();
        let config = ReporterConfig::load(&path).unwrap();
        assert_eq!(config.client_id, None);
        assert_eq!(config.image_revision.as_deref(), Some("rev-9"));
    }

    #[test]
    fn report_retry_count_is_bounded_and_stops_after_success() {
        let mut calls = 0;
        let result = retry_report(3, Duration::ZERO, || {
            calls += 1;
            if calls == 2 {
                Ok(())
            } else {
                bail!("iSCSI not ready")
            }
        });
        assert!(result.is_ok());
        assert_eq!(calls, 2);

        let mut calls = 0;
        assert!(retry_report(3, Duration::ZERO, || {
            calls += 1;
            bail!("still unavailable")
        })
        .is_err());
        assert_eq!(calls, 3);
    }

    #[test]
    fn report_json_contains_live_target_iqn_and_optional_client_id() {
        let report = ClientReport {
            client_id: None,
            target_iqn: "iqn.2026-01.example:client-1".into(),
            windows_version: "Windows 11 23H2".into(),
            architecture: "x64".into(),
            boot_nic_ids: vec!["PCI\\VEN_8086&DEV_15F3".into()],
            boot_nic_instance_id: None,
            boot_nic_driver: None,
            image_revision: Some("rev-9".into()),
            boot_nic_id: Some("PCI\\VEN_8086&DEV_15F3".into()),
        };
        let json = serde_json::to_value(report).unwrap();
        assert_eq!(json["target_iqn"], "iqn.2026-01.example:client-1");
        assert!(json.get("client_id").is_none());
        assert_eq!(json["image_revision"], "rev-9");
        assert_eq!(json["boot_nic_id"], "PCI\\VEN_8086&DEV_15F3");
    }

    #[test]
    fn reporter_rejects_credentials_and_non_base_urls() {
        let config = |server_url: &str| ReporterConfig {
            server_url: server_url.into(),
            client_id: Some("client-1".into()),
            export_package: true,
            image_revision: None,
            installation_verification: false,
        };
        assert!(config("https://user:secret@example.test")
            .report_endpoint()
            .is_err());
        assert!(config("https://example.test/?token=secret")
            .report_endpoint()
            .is_err());
        assert!(config("https://example.test/#secret")
            .report_endpoint()
            .is_err());
        assert!(config("https://example.test\n'; exit 1; '")
            .report_endpoint()
            .is_err());
    }

    #[test]
    fn multipart_upload_streams_archive_bytes_in_the_file_part() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("driver.zip");
        std::fs::write(&archive, b"zip-data").unwrap();
        let report = ClientReport {
            client_id: Some("client-1".into()),
            target_iqn: "iqn.2026-01.example:client-1".into(),
            windows_version: "Windows 11 23H2".into(),
            architecture: "x64".into(),
            boot_nic_ids: vec!["PCI\\VEN_8086&DEV_15F3".into()],
            boot_nic_instance_id: None,
            boot_nic_driver: None,
            image_revision: None,
            boot_nic_id: None,
        };
        let mut body = Vec::new();
        write_multipart_body(&mut body, &report, Some(&archive), "boundary").unwrap();
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("name=\"report\""));
        assert!(body.contains("name=\"file\"; filename=\"driver.zip\""));
        assert!(body.contains("zip-data"));
        assert!(body.ends_with("--boundary--\r\n"));
    }

    #[test]
    fn os_info_parses_and_normalizes() {
        let (version, arch) = parse_os_info(
            r#"{"OsName":"Microsoft Windows 11 Pro","OsArchitecture":"64-bit","WindowsVersion":"23H2"}"#,
        )
        .unwrap();
        assert!(version.contains("Windows 11"));
        assert_eq!(arch, "x64");
        assert_eq!(normalize_architecture("AMD64"), "x64");
        assert_eq!(normalize_architecture("ARM64"), "arm64");
        assert!(parse_os_info(r#"{"OsName":""}"#).is_err());
    }

    #[test]
    fn utc_timestamps_render_known_instants() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_000_000_000), "2001-09-09T01:46:40Z");
        assert_eq!(format_utc(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(format_utc(1_794_528_000), "2026-11-13T00:00:00Z");
    }

    #[test]
    fn client_log_lines_are_timestamped_and_rotate_when_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let log = ClientLog::for_directory(dir.path());
        let path = log_path(dir.path());
        log.write("first");
        log.write(&"x".repeat((MAX_LOG_BYTES + 1) as usize));
        log.write("second");
        let kept = std::fs::read_to_string(&path).unwrap();
        assert_eq!(kept.trim_end().split_once(' ').unwrap().0.len(), 20);
        assert!(kept.trim_end().ends_with("second"));
        let rotated = path.with_extension("log.1");
        assert!(rotated.exists());
        assert!(std::fs::read_to_string(rotated).unwrap().contains("first"));
    }

    #[cfg(unix)]
    #[test]
    fn child_process_timeout_kills_a_hung_command() {
        let started = Instant::now();
        let error = run_with_timeout("sleep", &["5"], Duration::from_millis(100)).unwrap_err();
        assert!(error.to_string().contains("timeout"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn nic_registry_manifest_records_adapter_bindings_and_boot_flags() {
        let dir = tempfile::tempdir().unwrap();
        let adapters = vec![crate::windows_local_boot::BootAdapter {
            id: r"PCI\VEN_8086&DEV_15F3\0".to_string(),
            name: "Ethernet".to_string(),
            description: "Intel".to_string(),
            mac: "AA-BB-CC-DD-EE-FF".to_string(),
            status: "Up".to_string(),
            service: "e1dexpress".to_string(),
            hardware_ids: vec!["PCI\\VEN_8086&DEV_15F3".to_string()],
        }];
        let mut flags = std::collections::BTreeMap::new();
        flags.insert("e1dexpress".to_string(), 0u32);

        write_nic_registry_manifest(dir.path(), &adapters, &flags).unwrap();

        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("diskless-nic-registry.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["schema_version"], 1);
        assert_eq!(manifest["bindings"][0]["service"], "e1dexpress");
        assert_eq!(manifest["bindings"][0]["boot_flags"], 0);
        assert_eq!(
            manifest["bindings"][0]["hardware_ids"][0],
            "PCI\\VEN_8086&DEV_15F3"
        );
    }
}
