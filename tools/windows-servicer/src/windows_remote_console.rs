//! Remote console of a booted Windows client.
//!
//! At each boot the reporter registers and starts [`SERVICE_NAME`], which shows
//! the screen to the boot server for as long as Windows runs. That service makes
//! up a password at every start, registers it over the client's own iSCSI
//! session, and accepts connections only from the address the server returns.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

pub const SERVICE_NAME: &str = "DisklessClientScreen";
const DISPLAY_NAME: &str = "Diskless Client Screen";
const FIREWALL_RULE: &str = "Diskless Client Screen";
const PASSWORD_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Earlier versions installed UltraVNC under these names.
const ULTRAVNC_SERVICE: &str = "uvnc_service";
const ULTRAVNC_RULE: &str = "Diskless Manager UltraVNC";

#[derive(Serialize)]
struct Registration<'a> {
    client_id: Option<&'a str>,
    target_iqn: &'a str,
    password: &'a str,
}

/// The only address that may connect, and the port the server will use.
#[derive(Debug, Deserialize)]
pub struct Registered {
    pub allowed_host: Ipv4Addr,
    pub port: u16,
}

/// A fresh eight-character console password from the OS random source.
pub fn generate_password() -> Result<String> {
    let mut password = String::with_capacity(8);
    while password.len() < 8 {
        let mut byte = [0u8; 1];
        getrandom::getrandom(&mut byte)
            .map_err(|error| anyhow::anyhow!("the OS random source failed: {error}"))?;
        // Reject the tail of the byte range so every character is equally likely.
        let limit = 256 - 256 % PASSWORD_ALPHABET.len();
        if usize::from(byte[0]) < limit {
            password.push(char::from(
                PASSWORD_ALPHABET[usize::from(byte[0]) % PASSWORD_ALPHABET.len()],
            ));
        }
    }
    Ok(password)
}

/// Tell the server this start's password.
pub fn register(
    server_url: &str,
    client_id: Option<&str>,
    target_iqn: &str,
    password: &str,
) -> Result<Registered> {
    let base = server_url.trim().trim_end_matches('/');
    let body = serde_json::to_vec(&Registration {
        client_id,
        target_iqn,
        password,
    })?;
    let response = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(20))
        .build()?
        .post(format!("{base}/api/pxe/remote-console/register"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .context("failed to register the console")?
        .error_for_status()
        .context("the server refused the console registration")?
        .text()
        .context("failed to read the console registration response")?;
    serde_json::from_str(&response).context("invalid console registration response")
}

/// Start the screen service unless it runs already.
///
/// `target_iqn` is the client's own boot target, which the server uses to bind
/// the registration.
pub fn ensure(config_path: &Path, target_iqn: &str, log: &dyn Fn(&str)) -> Result<()> {
    if service_state(SERVICE_NAME).is_some_and(|state| state.contains("RUNNING")) {
        return Ok(());
    }
    let executable = std::env::current_exe().context("failed to locate this program")?;
    check_location(&executable)?;
    let command = service_command(&executable, config_path, target_iqn)?;
    if let Err(error) = remove_ultravnc() {
        // Until it is gone it may hold the port; the service keeps trying.
        log(&format!("UltraVNC was not removed: {error:#}"));
    }
    // Windows must not start it on its own: a boot that only verifies an
    // installation has no console.
    let verb = match service_state(SERVICE_NAME) {
        Some(_) => "config",
        None => "create",
    };
    run(
        "sc.exe",
        &[
            verb,
            SERVICE_NAME,
            "binPath=",
            &command,
            "start=",
            "demand",
            "DisplayName=",
            DISPLAY_NAME,
        ],
    )
    .context("failed to register the screen service")?;
    run(
        "sc.exe",
        &[
            "failure",
            SERVICE_NAME,
            "reset=",
            "3600",
            "actions=",
            "restart/5000",
        ],
    )
    .context("failed to set the screen service's recovery")?;
    // 1056: another start won the race.
    crate::windows_client_report::run_accepting("sc.exe", &["start", SERVICE_NAME], &[0, 1056])
        .context("failed to start the screen service")?;
    log("screen service started");
    Ok(())
}

/// The service runs as SYSTEM, so ordinary users must not be able to replace
/// its program.
fn check_location(executable: &Path) -> Result<()> {
    let program_files = std::env::var_os("ProgramFiles").context("ProgramFiles is not set")?;
    ensure!(
        executable.starts_with(&program_files),
        "Diskless Client must be installed under {} to share the screen",
        PathBuf::from(program_files).display()
    );
    Ok(())
}

fn service_command(executable: &Path, config_path: &Path, target_iqn: &str) -> Result<String> {
    ensure!(
        !target_iqn.is_empty()
            && target_iqn
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".:-_".contains(&byte)),
        "the boot target has an unexpected name"
    );
    Ok(format!(
        "\"{}\" screen-service \"{}\" {target_iqn}",
        executable.display(),
        config_path.display()
    ))
}

/// Remove the console that earlier versions installed. An UltraVNC that someone
/// installed separately stays.
fn remove_ultravnc() -> Result<()> {
    let program_files = std::env::var_os("ProgramFiles").context("ProgramFiles is not set")?;
    let directory = PathBuf::from(program_files)
        .join("Diskless Manager")
        .join("UltraVNC");
    let ours = directory.join("winvnc.exe").display().to_string();
    let registered = run("sc.exe", &["qc", ULTRAVNC_SERVICE])
        .is_ok_and(|config| config.to_lowercase().contains(&ours.to_lowercase()));
    if registered {
        // 1062: it is not running.
        crate::windows_client_report::run_accepting(
            "sc.exe",
            &["stop", ULTRAVNC_SERVICE],
            &[0, 1062],
        )?;
        for _ in 0..40 {
            if service_state(ULTRAVNC_SERVICE).is_none_or(|state| state.contains("STOPPED")) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        run("sc.exe", &["delete", ULTRAVNC_SERVICE])?;
        delete_firewall_rule(ULTRAVNC_RULE)?;
        // This file held the earlier console's password.
        let data = std::env::var_os("ProgramData").context("ProgramData is not set")?;
        ignore_missing(std::fs::remove_file(
            PathBuf::from(data).join("UltraVNC").join("ultravnc.ini"),
        ))?;
    }
    ignore_missing(std::fs::remove_dir_all(directory))
}

fn ignore_missing(result: std::io::Result<()>) -> Result<()> {
    match result {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    crate::windows_client_report::run_bounded(program, args)
}

/// `sc query` output, or `None` when the service is not installed.
fn service_state(name: &str) -> Option<String> {
    run("sc.exe", &["query", name]).ok()
}

fn delete_firewall_rule(name: &str) -> Result<()> {
    // 1: no rule matched, which is expected on the first boot.
    crate::windows_client_report::run_accepting(
        "netsh.exe",
        &[
            "advfirewall",
            "firewall",
            "delete",
            "rule",
            &format!("name={name}"),
        ],
        &[0, 1],
    )
}

/// Admit the boot server, and nothing else, through Windows Firewall.
pub fn configure_firewall(executable: &Path, registered: &Registered) -> Result<()> {
    delete_firewall_rule(FIREWALL_RULE).context("failed to replace the firewall rule")?;
    run(
        "netsh.exe",
        &[
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &format!("name={FIREWALL_RULE}"),
            "dir=in",
            "action=allow",
            "protocol=TCP",
            &format!("localport={}", registered.port),
            &format!("remoteip={}", registered.allowed_host),
            &format!("program={}", executable.display()),
            "profile=any",
        ],
    )
    .context("failed to add the firewall rule")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_passwords_are_eight_letters_or_digits() {
        let first = generate_password().unwrap();
        assert_eq!(first.len(), 8);
        assert!(first.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        assert_ne!(first, generate_password().unwrap());
    }

    #[test]
    fn the_service_command_quotes_paths_and_refuses_odd_targets() {
        let command = |target| {
            service_command(
                Path::new("C:/Program Files/a.exe"),
                Path::new("C:/Data Dir/c.json"),
                target,
            )
        };
        assert_eq!(
            command("iqn.2026-01.test:pc_1").unwrap(),
            r#""C:/Program Files/a.exe" screen-service "C:/Data Dir/c.json" iqn.2026-01.test:pc_1"#
        );
        for target in ["", "iqn.test extra", "iqn\"", "iqn&calc"] {
            assert!(command(target).is_err(), "{target}");
        }
    }

    #[test]
    fn the_server_names_a_numeric_address() {
        let parse = |text| serde_json::from_str::<Registered>(text);
        assert!(parse(r#"{"allowed_host":"192.0.2.1","port":5900}"#).is_ok());
        assert!(parse(r#"{"allowed_host":"any","port":5900}"#).is_err());
    }
}
