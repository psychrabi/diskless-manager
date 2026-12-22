//! UltraVNC console for a booted Windows client.
//!
//! At each boot the reporter installs or updates the server's pinned UltraVNC
//! files, generates a fresh console password, registers it with the server over
//! the client's own iSCSI session, and runs UltraVNC as the `uvnc_service`
//! service. The console accepts connections only from the address the server
//! returns, both in UltraVNC's `AuthHosts` and in a Windows Firewall rule.
//! The password never leaves the client except in that registration.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub const SERVICE_NAME: &str = "uvnc_service";
const FIREWALL_RULE: &str = "Diskless Manager UltraVNC";
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const PASSWORD_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
/// Classic VNC DES key `{23,82,107,6,35,78,88,7}` with each byte's bits
/// reversed, as VNC's d3des applies it.
const VNC_DES_KEY: [u8; 8] = [232, 74, 214, 96, 196, 114, 26, 224];

/// Set once this process has started the console. Starting it again would
/// change the password and drop an administrator who is already connected.
static STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Deserialize)]
pub struct UltraVncFile {
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UltraVncManifest {
    pub version: String,
    pub files: Vec<UltraVncFile>,
}

#[derive(Serialize)]
struct Registration<'a> {
    client_id: Option<&'a str>,
    target_iqn: &'a str,
    password: &'a str,
}

#[derive(Deserialize)]
struct RegistrationResponse {
    allowed_host: String,
}

/// A fresh eight-character console password from the OS random source.
pub fn generate_password() -> Result<String> {
    let mut password = String::with_capacity(8);
    while password.len() < 8 {
        let mut byte = [0u8; 1];
        getrandom::getrandom(&mut byte)
            .map_err(|error| anyhow::anyhow!("OS random source is unavailable: {error}"))?;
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

/// Encode a password for `ultravnc.ini`'s `passwd` value.
///
/// UltraVNC stores the classic VNC DES block and reads it back with
/// `GetPrivateProfileStruct`, which expects a trailing checksum byte: the low
/// byte of the sum of the data bytes. A wrong checksum reads as "no password".
pub fn encode_password(password: &str) -> Result<String> {
    use des::cipher::{BlockEncrypt, KeyInit};
    ensure!(
        !password.is_empty() && password.len() <= 8 && password.is_ascii(),
        "VNC passwords are one to eight ASCII characters"
    );
    let mut block = [0u8; 8];
    block[..password.len()].copy_from_slice(password.as_bytes());
    let cipher = des::Des::new_from_slice(&VNC_DES_KEY).context("invalid VNC DES key")?;
    let mut data = des::cipher::generic_array::GenericArray::from(block);
    cipher.encrypt_block(&mut data);
    let checksum = data.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    Ok(data
        .iter()
        .chain(std::iter::once(&checksum))
        .map(|byte| format!("{byte:02X}"))
        .collect())
}

/// Service-mode UltraVNC configuration that admits only `allowed_host`.
pub fn render_ini(encoded_password: &str, allowed_host: std::net::Ipv4Addr) -> String {
    format!(
        "[ultravnc]\r\npasswd={encoded_password}\r\n[admin]\r\nUseRegistry=0\r\nAuthRequired=1\r\nMSLogonRequired=0\r\nNewMSLogon=0\r\nSocketConnect=1\r\nAutoPortSelect=0\r\nPortNumber=5900\r\nHTTPConnect=0\r\nLoopbackOnly=0\r\nAllowLoopback=0\r\nFileTransferEnabled=0\r\nInputsEnabled=1\r\nAuthHosts=-:+{allowed_host}:\r\nQuerySetting=2\r\nQueryTimeout=10\r\nQueryAccept=0\r\nAllowProperties=0\r\nAllowShutdown=0\r\nAllowEditClients=0\r\nDisableTrayIcon=1\r\nrdpmode=0\r\n[poll]\r\nPollFullScreen=1\r\nEnableDriver=0\r\n"
    )
}

/// A manifest file name the client will write: one plain file name.
fn checked_name(name: &str) -> Result<&str> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
            && !name.starts_with('.'),
        "UltraVNC manifest lists an unsafe file name"
    );
    Ok(name)
}

fn file_matches(path: &Path, expected: &UltraVncFile) -> bool {
    std::fs::read(path).is_ok_and(|bytes| {
        bytes.len() as u64 == expected.size
            && format!("{:x}", Sha256::digest(&bytes)) == expected.sha256
    })
}

fn install_dir() -> Result<PathBuf> {
    let program_files = std::env::var_os("ProgramFiles").context("ProgramFiles is not set")?;
    Ok(PathBuf::from(program_files)
        .join("Diskless Manager")
        .join("UltraVNC"))
}

fn http() -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(120))
        .build()?)
}

/// Install, configure, register and start the client console, once per process.
///
/// `server_url` is the reporter's configured server; `target_iqn` is the
/// client's own boot target, which the server uses to bind the registration.
pub fn ensure(
    server_url: &str,
    client_id: Option<&str>,
    target_iqn: &str,
    log: &dyn Fn(&str),
) -> Result<()> {
    if STARTED.load(Ordering::Relaxed) {
        return Ok(());
    }
    let base = server_url.trim().trim_end_matches('/');
    let client = http()?;
    let manifest: UltraVncManifest = serde_json::from_str(
        &client
            .get(format!("{base}/api/pxe/remote-console/ultravnc"))
            .send()
            .context("failed to request the UltraVNC manifest")?
            .error_for_status()
            .context("the server has no UltraVNC release")?
            .text()
            .context("failed to read the UltraVNC manifest")?,
    )
    .context("invalid UltraVNC manifest")?;
    ensure!(
        manifest.files.iter().any(|file| file.name == "winvnc.exe"),
        "UltraVNC manifest has no winvnc.exe"
    );
    let directory = install_dir()?;
    std::fs::create_dir_all(&directory).context("failed to create the UltraVNC directory")?;

    let stale = manifest
        .files
        .iter()
        .filter(|file| !file_matches(&directory.join(&file.name), file))
        .collect::<Vec<_>>();
    // The password changes every boot, so the service restarts either way.
    stop_service()?;
    for file in &stale {
        let name = checked_name(&file.name)?;
        ensure!(
            file.size <= MAX_FILE_BYTES,
            "UltraVNC file {name} is implausibly large"
        );
        let bytes = client
            .get(format!("{base}/api/pxe/remote-console/ultravnc/{name}"))
            .send()
            .with_context(|| format!("failed to download UltraVNC file {name}"))?
            .error_for_status()
            .with_context(|| format!("server refused UltraVNC file {name}"))?
            .bytes()
            .with_context(|| format!("failed to read UltraVNC file {name}"))?;
        ensure!(
            bytes.len() as u64 == file.size
                && format!("{:x}", Sha256::digest(&bytes)) == file.sha256,
            "UltraVNC file {name} does not match the server manifest"
        );
        let partial = directory.join(format!("{name}.partial"));
        std::fs::write(&partial, &bytes)
            .with_context(|| format!("failed to write UltraVNC file {name}"))?;
        std::fs::rename(&partial, directory.join(name))
            .with_context(|| format!("failed to install UltraVNC file {name}"))?;
    }
    if !stale.is_empty() {
        log(&format!(
            "installed {} UltraVNC {} file(s)",
            stale.len(),
            manifest.version
        ));
    }

    let password = generate_password()?;
    let body = serde_json::to_vec(&Registration {
        client_id,
        target_iqn,
        password: &password,
    })?;
    let response: RegistrationResponse = serde_json::from_str(
        &client
            .post(format!("{base}/api/pxe/remote-console/register"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .context("failed to register the console")?
            .error_for_status()
            .context("the server refused the console registration")?
            .text()
            .context("failed to read the console registration response")?,
    )
    .context("invalid console registration response")?;
    let allowed_host: std::net::Ipv4Addr = response
        .allowed_host
        .parse()
        .context("the server returned an invalid console address")?;

    write_config(&render_ini(&encode_password(&password)?, allowed_host))?;
    configure_firewall(&directory.join("winvnc.exe"), allowed_host)?;
    install_service(&directory.join("winvnc.exe"))?;
    run("sc.exe", &["start", SERVICE_NAME]).context("failed to start the UltraVNC service")?;
    STARTED.store(true, Ordering::Relaxed);
    log(&format!(
        "console registered; accepting {allowed_host} only"
    ));
    Ok(())
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    crate::windows_client_report::run_bounded(program, args)
}

fn service_installed() -> bool {
    run("sc.exe", &["query", SERVICE_NAME]).is_ok()
}

fn stop_service() -> Result<()> {
    if !service_installed() {
        return Ok(());
    }
    // 1062: the service is not running.
    crate::windows_client_report::run_accepting("sc.exe", &["stop", SERVICE_NAME], &[0, 1062])
        .context("failed to stop the UltraVNC service")?;
    for _ in 0..40 {
        let state = run("sc.exe", &["query", SERVICE_NAME])?;
        if state.contains("STOPPED") {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    bail!("the UltraVNC service did not stop")
}

/// Register the service for the reporter to start. Windows must not start it on
/// its own: it would run with the previous boot's password.
fn install_service(executable: &Path) -> Result<()> {
    let image_path = format!("\"{}\" -service", executable.display());
    if service_installed() {
        run(
            "sc.exe",
            &[
                "config",
                SERVICE_NAME,
                "binPath=",
                &image_path,
                "start=",
                "demand",
            ],
        )
        .context("failed to update the UltraVNC service")?;
    } else {
        run(
            "sc.exe",
            &[
                "create",
                SERVICE_NAME,
                "binPath=",
                &image_path,
                "start=",
                "demand",
                "DisplayName=",
                "Diskless Manager UltraVNC",
            ],
        )
        .context("failed to create the UltraVNC service")?;
    }
    Ok(())
}

/// Write the configuration UltraVNC runs with.
///
/// The service reads `%ProgramData%\UltraVNC\ultravnc.ini`. It copies the file
/// beside `winvnc.exe` there only when none exists, so on a disk that survives
/// a reboot that copy would keep the previous boot's password.
fn write_config(ini: &str) -> Result<()> {
    let program_data = std::env::var_os("ProgramData").context("ProgramData is not set")?;
    let directory = PathBuf::from(program_data).join("UltraVNC");
    std::fs::create_dir_all(&directory)
        .context("failed to create the UltraVNC configuration directory")?;
    // Any user can create folders here, so do not trust an existing one.
    ensure!(
        !std::fs::symlink_metadata(&directory)?
            .file_type()
            .is_symlink(),
        "the UltraVNC configuration directory is a link"
    );
    restrict_to_administrators(&directory)?;
    let path = directory.join("ultravnc.ini");
    // Replace the file, which may still carry another owner's permissions.
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).context("failed to replace ultravnc.ini")
        }
        _ => {}
    }
    std::fs::write(&path, ini).context("failed to write ultravnc.ini")
}

/// Let only SYSTEM and administrators open a directory and its new files, so
/// the obfuscated password stays private.
fn restrict_to_administrators(directory: &Path) -> Result<()> {
    let path = directory.display().to_string();
    run("icacls.exe", &[&path, "/setowner", "*S-1-5-32-544"])
        .context("failed to take ownership of the UltraVNC configuration directory")?;
    // Drop permissions someone else may have set, then the inherited ones.
    run("icacls.exe", &[&path, "/reset"])
        .context("failed to reset the UltraVNC configuration directory")?;
    run(
        "icacls.exe",
        &[
            &path,
            "/inheritance:r",
            "/grant:r",
            "*S-1-5-18:(OI)(CI)F",
            "/grant:r",
            "*S-1-5-32-544:(OI)(CI)F",
        ],
    )
    .context("failed to restrict the UltraVNC configuration directory")?;
    Ok(())
}

fn configure_firewall(executable: &Path, allowed_host: std::net::Ipv4Addr) -> Result<()> {
    let name = format!("name={FIREWALL_RULE}");
    // 1: no rule matched, which is expected on the first boot.
    crate::windows_client_report::run_accepting(
        "netsh.exe",
        &["advfirewall", "firewall", "delete", "rule", &name],
        &[0, 1],
    )
    .context("failed to replace the UltraVNC firewall rule")?;
    run(
        "netsh.exe",
        &[
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &name,
            "dir=in",
            "action=allow",
            "protocol=TCP",
            "localport=5900",
            &format!("remoteip={allowed_host}"),
            &format!("program={}", executable.display()),
            "profile=any",
        ],
    )
    .context("failed to add the UltraVNC firewall rule")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_matches_the_classic_vnc_encoding_with_its_checksum() {
        // DES-ECB of "Abcd1234" under the bit-reversed VNC key is
        // 47E1F4380C5A7C1D; the bytes sum to 0x353, so the checksum is 53.
        assert_eq!(encode_password("Abcd1234").unwrap(), "47E1F4380C5A7C1D53");
        assert!(encode_password("").is_err());
        assert!(encode_password("toolong12").is_err());
    }

    #[test]
    fn generated_passwords_are_eight_letters_or_digits() {
        let first = generate_password().unwrap();
        assert_eq!(first.len(), 8);
        assert!(first.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        assert_ne!(first, generate_password().unwrap());
    }

    #[test]
    fn configuration_admits_only_the_server_address() {
        let ini = render_ini("00", "192.0.2.1".parse().unwrap());
        assert!(ini.contains("AuthHosts=-:+192.0.2.1:\r\n"));
        assert!(ini.contains("AuthRequired=1\r\n"));
        assert!(ini.contains("UseRegistry=0\r\n"));
        assert!(ini.contains("FileTransferEnabled=0\r\n"));
    }

    #[test]
    fn manifest_names_cannot_escape_the_install_directory() {
        assert!(checked_name("winvnc.exe").is_ok());
        for name in ["", "../winvnc.exe", "dir\\file.dll", ".hidden", "a b.dll"] {
            assert!(checked_name(name).is_err(), "{name}");
        }
    }
}
