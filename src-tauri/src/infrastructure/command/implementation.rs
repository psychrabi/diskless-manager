use crate::error::AppError;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::process::{Command, Output, Stdio};

#[derive(thiserror::Error, Debug)]
pub enum CommandError {
    #[error("Failed to execute command {cmd}: {source}")]
    Execution { cmd: String, source: std::io::Error },
    #[error("Command {cmd} failed with status {status}: {stderr}")]
    Failure {
        cmd: String,
        status: i32,
        stderr: String,
    },
}

// Macro for timing function execution
#[macro_export]
macro_rules! timed_execution {
    ($name:expr, $block:expr) => {{
        use std::time::Instant;
        let start = Instant::now();
        let result = $block;
        let duration = start.elapsed();
        debug!("{} took {:?}", $name, duration);
        result
    }};
}

// Generic command runner with sudo -n
fn exec_sudo_cmd<II>(args: II) -> Result<Output, CommandError>
where
    II: IntoIterator,
    II::Item: AsRef<std::ffi::OsStr>,
{
    let args_vec: Vec<_> = args.into_iter().collect();
    let cmd_str = args_vec
        .iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let output = Command::new("sudo")
        .arg("-n")
        .args(args_vec.iter())
        .stdin(Stdio::null()) // Avoid hanging on input
        .output()
        .map_err(|e| CommandError::Execution {
            cmd: cmd_str.clone(),
            source: e,
        })?;
    if !output.status.success() {
        let status = output.status.code().unwrap_or(-1);
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        return Err(CommandError::Failure {
            cmd: cmd_str,
            status,
            stderr,
        });
    }
    Ok(output)
}

// Async command runner for better performance using async-process
pub async fn run_command_async<II>(args: II) -> Result<(), AppError>
where
    II: IntoIterator,
    II::Item: AsRef<std::ffi::OsStr> + std::fmt::Debug,
{
    let args_vec: Vec<_> = args.into_iter().collect();
    let cmd_str = args_vec
        .iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");

    // tokio (already a dependency) covers async command execution.
    let child = tokio::process::Command::new("sudo")
        .arg("-n")
        .args(&args_vec)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AppError::Command(format!("Failed to spawn command: {}", e)))?;

    let output = child
        .wait_with_output()
        .await
        .map_err(|e| AppError::Command(format!("Failed to wait for command: {}", e)))?;

    if !output.status.success() {
        let stderr_output = String::from_utf8_lossy(&output.stderr);
        return Err(AppError::Command(format!(
            "Command failed with status {}: {} (stderr: {})",
            output.status.code().unwrap_or(-1),
            cmd_str,
            stderr_output
        )));
    }

    Ok(())
}

pub fn run_command<II>(args: II) -> Result<(), AppError>
where
    II: IntoIterator,
    II::Item: AsRef<std::ffi::OsStr>,
{
    let args_vec: Vec<_> = args.into_iter().collect();
    let cmd_str = args_vec
        .iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    // Only print in debug mode to improve performance
    #[cfg(debug_assertions)]
    log::debug!("Executing command: sudo {}", cmd_str);

    match exec_sudo_cmd(args_vec.iter()) {
        Ok(_) => Ok(()),
        Err(e) => {
            let stderr = match &e {
                CommandError::Failure { stderr, .. } => stderr.clone(),
                _ => String::new(),
            };
            log::error!("Command failed: sudo {}", cmd_str);
            log::error!("Error: {}", e);
            if !stderr.is_empty() {
                log::error!("Stderr: {}", stderr);
            }

            Err(AppError::Command(format!("{} (stderr: {})", e, stderr)))
        }
    }
}

pub fn run_command_input_redacted<II>(args: II, input: &str) -> Result<(), AppError>
where
    II: IntoIterator,
    II::Item: AsRef<std::ffi::OsStr>,
{
    let mut child = Command::new("sudo")
        .arg("-n")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| {
            AppError::Command(format!("failed to execute redacted command: {error}"))
        })?;
    child
        .stdin
        .take()
        .ok_or_else(|| AppError::Command("failed to open command stdin".to_string()))?
        .write_all(input.as_bytes())
        .map_err(|error| AppError::Command(format!("failed to write command stdin: {error}")))?;
    let status = child
        .wait()
        .map_err(|error| AppError::Command(format!("failed to wait for command: {error}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(AppError::Command(format!(
            "redacted command failed with status {}",
            status.code().unwrap_or(-1)
        )))
    }
}

pub fn run_command_check<II>(args: II) -> i32
where
    II: IntoIterator,
    II::Item: AsRef<std::ffi::OsStr>,
{
    let args_vec: Vec<_> = args.into_iter().collect();
    #[cfg(debug_assertions)]
    let cmd_str = args_vec
        .iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    #[cfg(debug_assertions)]
    log::info!("Executing command: sudo {}", cmd_str);
    match exec_sudo_cmd(args_vec.iter()) {
        Ok(o) => o.status.code().unwrap_or(-1),
        Err(_) => -1,
    }
}

pub fn run_command_output<II>(args: II) -> Result<String, AppError>
where
    II: IntoIterator,
    II::Item: AsRef<std::ffi::OsStr>,
{
    let args_vec: Vec<_> = args.into_iter().collect();
    #[cfg(debug_assertions)]
    let cmd_str = args_vec
        .iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    #[cfg(debug_assertions)]
    log::info!("Executing command: sudo {}", cmd_str);
    let output = exec_sudo_cmd(args_vec.iter()).map_err(|e| AppError::Command(e.to_string()))?;
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Read a configuration file that may be root-only readable (Fedora/RHEL keep
/// `/etc/dhcp` mode-0700). Direct reads succeed for the world-readable files
/// used on Debian; on a permission error the file is read with `sudo -n cat`,
/// which the setup grants in the diskless-manager sudoers rule. A missing file
/// yields `Ok(None)` so callers can treat it like an absent optional config.
/// Whether SELinux is currently enforcing on this host.
pub fn selinux_enforcing() -> bool {
    std::fs::read_to_string("/sys/fs/selinux/enforce")
        .map(|value| value.trim() == "1")
        .unwrap_or(false)
}

/// Restore SELinux contexts on daemon-read paths after staged installs.
///
/// Files moved in from temp staging dirs keep `tmp_t`-family labels that
/// confined daemons (e.g. `dhcpd_t`) are denied from opening — surfacing
/// later as cryptic "Permission denied" service failures. No-op without
/// an enforcing policy. Fails loudly when enforcing and relabeling fails.
pub fn restorecon_paths(paths: &[&str]) -> Result<(), AppError> {
    if !selinux_enforcing() {
        return Ok(());
    }
    let mut args = vec!["restorecon", "-R"];
    args.extend_from_slice(paths);
    run_command(args)
}

pub fn read_file_with_sudo(path: &std::path::Path) -> Result<Option<String>, AppError> {
    use std::ffi::OsStr;
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let args = [
                OsStr::new("/usr/bin/cat"),
                OsStr::new("--"),
                path.as_os_str(),
            ];
            match exec_sudo_cmd(args.iter()) {
                Ok(output) => Ok(Some(String::from_utf8_lossy(&output.stdout).to_string())),
                Err(CommandError::Failure { stderr, .. })
                    if stderr.to_lowercase().contains("no such file") =>
                {
                    Ok(None)
                }
                Err(error) => Err(AppError::Command(format!(
                    "Failed to read {} via sudo: {}",
                    path.display(),
                    error
                ))),
            }
        }
        Err(error) => Err(AppError::Io(error)),
    }
}

pub fn run_command_output_no_sudo<II>(args: II) -> Result<String, AppError>
where
    II: IntoIterator,
    II::Item: AsRef<std::ffi::OsStr>,
{
    let args_vec: Vec<_> = args.into_iter().collect();
    #[cfg(debug_assertions)]
    let cmd_str = args_vec
        .iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    #[cfg(debug_assertions)]
    log::info!("Executing command: {}", cmd_str);

    let mut cmd_iter = args_vec.iter();
    let program = cmd_iter
        .next()
        .ok_or(AppError::Command("No command provided".to_string()))?;

    let output = std::process::Command::new(program)
        .args(cmd_iter)
        .output()
        .map_err(|e| AppError::Command(e.to_string()))?;

    if !output.status.success() {
        return Err(AppError::Command(format!(
            "Command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Async variant of [`run_command_output_no_sudo`] for async callers.
///
/// Uses tokio's process driver so request workers are never blocked by the
/// child process.
pub async fn run_command_output_no_sudo_async<II>(args: II) -> Result<String, AppError>
where
    II: IntoIterator,
    II::Item: AsRef<std::ffi::OsStr>,
{
    let mut cmd_iter = args.into_iter();
    let program = cmd_iter
        .next()
        .ok_or(AppError::Command("No command provided".to_string()))?;

    let output = tokio::process::Command::new(program)
        .args(cmd_iter)
        .output()
        .await
        .map_err(|e| AppError::Command(e.to_string()))?;

    if !output.status.success() {
        return Err(AppError::Command(format!(
            "Command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub fn log_file_path() -> std::path::PathBuf {
    crate::log_file_path()
}

/// Maximum number of trailing bytes returned for the application log.
const MAX_LOG_TAIL_BYTES: u64 = 256 * 1024;

/// Prefix shared by the daily-rotated application log files.
const LOG_FILE_PREFIX: &str = "diskless-manager.log.";

fn log_directory(current: &std::path::Path) -> &std::path::Path {
    current.parent().unwrap_or(std::path::Path::new("."))
}

/// Resolve the rotated log file for `date`, accepting only `YYYY-MM-DD` so
/// the request can never name a path outside the log directory.
fn dated_log_path(
    current: &std::path::Path,
    date: Option<&str>,
) -> Result<std::path::PathBuf, AppError> {
    match date.filter(|date| !date.is_empty()) {
        None => Ok(current.to_path_buf()),
        Some(date) => {
            chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .ok()
                .filter(|parsed| parsed.format("%Y-%m-%d").to_string() == date)
                .ok_or_else(|| AppError::Validation("log date must be YYYY-MM-DD".into()))?;
            Ok(log_directory(current).join(format!("{LOG_FILE_PREFIX}{date}")))
        }
    }
}

/// Read the tail of the application log for `date` (today when omitted).
///
/// A day without a log file yields empty text; a malformed date is a
/// validation error and any other read failure is an I/O error.
pub fn read_logs_for_date(date: Option<&str>) -> Result<String, AppError> {
    read_dated_log(&log_file_path(), date)
}

fn read_dated_log(current: &std::path::Path, date: Option<&str>) -> Result<String, AppError> {
    let path = dated_log_path(current, date)?;
    match read_log_tail(&path, MAX_LOG_TAIL_BYTES) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(AppError::Io(error)),
    }
}

/// List the dates of the rotated application log files, oldest first.
pub fn list_log_dates() -> Result<Vec<String>, AppError> {
    let path = log_file_path();
    let mut dates = Vec::new();
    for entry in std::fs::read_dir(log_directory(&path))? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(date) = name.strip_prefix(LOG_FILE_PREFIX) {
            dates.push(date.to_string());
        }
    }
    dates.sort();
    Ok(dates)
}

/// Delete every rotated application log and empty today's file.
///
/// Today's file stays in place because the logger holds it open; unlinking
/// it would hide every later record until the next daily rotation.
pub fn clear_all_logs() -> Result<(), AppError> {
    clear_log_directory(&log_file_path())
}

fn clear_log_directory(current: &std::path::Path) -> Result<(), AppError> {
    let mut failures = Vec::new();
    for entry in std::fs::read_dir(log_directory(current))? {
        let path = entry?.path();
        let rotated = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(LOG_FILE_PREFIX));
        if rotated && path != current {
            if let Err(error) = std::fs::remove_file(&path) {
                failures.push(format!("{}: {error}", path.display()));
            }
        }
    }
    if let Err(error) = truncate_log(current) {
        failures.push(format!("{}: {error}", current.display()));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(AppError::Io(std::io::Error::other(format!(
            "could not clear log files: {}",
            failures.join("; ")
        ))))
    }
}

fn truncate_log(path: &std::path::Path) -> std::io::Result<()> {
    OpenOptions::new()
        .write(true)
        .truncate(true)
        .create(true)
        .open(path)
        .map(drop)
}

fn read_log_tail(path: &std::path::Path, max_bytes: u64) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(max_bytes).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    if start > 0 {
        // A tail can begin in the middle of a record. Drop that partial line.
        if let Some(newline) = text.find('\n') {
            return Ok(text[newline + 1..].to_owned());
        }
    }
    Ok(text.into_owned())
}

/// Read logs for a specific systemd unit
/// Map a UI service name to the distribution's systemd unit, or `None`
/// when the name is not one of the managed services.
pub fn log_service_unit(unit: &str) -> Option<&'static str> {
    let distro = crate::platform::detect();
    Some(match unit {
        "http" => distro.http_service(),
        "samba" => distro.samba_services()[0],
        "tftp" => distro.tftp_service(),
        "dhcp" => distro.dhcp_service(),
        "nfs" => distro.nfs_service(),
        "iscsi" => distro.iscsi_service(),
        _ => return None,
    })
}

pub fn read_service_logs(unit: &str, lines: u32) -> Result<String, AppError> {
    let service = log_service_unit(unit)
        .ok_or_else(|| AppError::Validation(format!("unknown log unit '{unit}'")))?;
    let output = std::process::Command::new("journalctl")
        .arg("-u")
        .arg(service)
        .arg("-n")
        .arg(lines.to_string())
        .arg("--no-pager")
        .output()
        .map_err(AppError::Io)?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(AppError::Command(format!(
            "journalctl failed for {service}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

/// Empty today's application log file.
pub fn clear_logs() -> Result<(), AppError> {
    truncate_log(&log_file_path()).map_err(AppError::Io)
}

#[cfg(test)]
mod tests {
    use super::{clear_log_directory, read_dated_log, read_log_tail};
    use crate::error::AppError;

    #[test]
    fn log_tail_returns_only_complete_trailing_lines() {
        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let path = directory.path().join("diskless-manager.log");
        std::fs::write(&path, "old line\nsecond line\nthird line\n")
            .expect("log fixture should be written");

        let tail = read_log_tail(&path, 20).expect("tail should be readable");
        assert_eq!(tail, "third line\n");

        let whole = read_log_tail(&path, 1024).expect("small file should be readable");
        assert!(whole.starts_with("old line\n"));
    }

    #[test]
    fn dated_log_reads_reject_anything_but_a_calendar_date() {
        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let current = directory.path().join("diskless-manager.log.2026-12-18");
        std::fs::write(&current, "today\n").expect("current log should be written");
        std::fs::write(
            directory.path().join("diskless-manager.log.2026-12-17"),
            "yesterday\n",
        )
        .expect("rotated log should be written");

        assert_eq!(read_dated_log(&current, None).unwrap(), "today\n");
        assert_eq!(read_dated_log(&current, Some("")).unwrap(), "today\n");
        assert_eq!(
            read_dated_log(&current, Some("2026-12-17")).unwrap(),
            "yesterday\n"
        );
        assert_eq!(read_dated_log(&current, Some("2026-01-01")).unwrap(), "");
        for hostile in [
            "../../etc/passwd",
            "2026-12-17/../x",
            "2026-2-1",
            "2026-12-17 ",
        ] {
            assert!(
                matches!(
                    read_dated_log(&current, Some(hostile)),
                    Err(AppError::Validation(_))
                ),
                "{hostile:?} must be rejected"
            );
        }
    }

    #[test]
    fn clearing_all_logs_keeps_the_open_file_and_unrelated_files() {
        let directory = tempfile::tempdir().expect("temporary directory should be created");
        let current = directory.path().join("diskless-manager.log.2026-12-18");
        let rotated = directory.path().join("diskless-manager.log.2026-12-17");
        let unrelated = directory.path().join("config.json");
        for path in [&current, &rotated, &unrelated] {
            std::fs::write(path, "record\n").expect("fixture should be written");
        }

        clear_log_directory(&current).expect("logs should be cleared");

        assert_eq!(std::fs::read_to_string(&current).unwrap(), "");
        assert!(!rotated.exists());
        assert_eq!(std::fs::read_to_string(&unrelated).unwrap(), "record\n");
    }
}
