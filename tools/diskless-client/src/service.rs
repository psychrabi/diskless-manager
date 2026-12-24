//! The service: a short check-in with the server every few seconds.
//!
//! The server recognises this computer by the network disk it runs from, which
//! only it can have connected. Each check-in reports the computer's details and
//! brings back what the server wants: SSH on or off, the screen shared or not,
//! and at most one power action.

use crate::control::{self, PowerRequest, SshState};
use crate::details::{self, Details};
use crate::install::CONFIG;
use crate::screen;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_INTERVAL: u64 = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait before repeating a change that failed.
const RETRY: Duration = Duration::from_secs(60);
const PASSWORD_LENGTH: usize = 8;

#[derive(Deserialize)]
struct Config {
    server_url: String,
}

#[derive(Serialize)]
struct CheckIn<'a> {
    target_iqn: &'a str,
    version: &'static str,
    details: Details,
    problems: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Instructions {
    #[serde(default)]
    interval_seconds: Option<u64>,
    /// Absent while the server leaves SSH as the image has it.
    #[serde(default)]
    ssh: Option<bool>,
    #[serde(default)]
    remote_access: bool,
    /// False when the server has no password for this computer's address, for
    /// example after its address changed: sharing must then start again.
    #[serde(default)]
    screen_registered: bool,
    #[serde(default)]
    power: Option<PowerRequest>,
}

#[derive(Serialize)]
struct RegisterScreen<'a> {
    target_iqn: &'a str,
    password: &'a str,
}

#[derive(Deserialize)]
struct ScreenRegistration {
    allowed_host: String,
    port: u16,
}

pub fn run() -> Result<()> {
    let config: Config = serde_json::from_slice(
        &fs::read(CONFIG).with_context(|| format!("could not read {CONFIG}"))?,
    )
    .with_context(|| format!("{CONFIG} is invalid"))?;
    let target = target_iqn()?;
    println!("reporting to {} as {target}", config.server_url);
    let mut service = Service::new(config.server_url, target);
    loop {
        let interval = service.check_in();
        thread::sleep(Duration::from_secs(interval));
    }
}

/// The network disk this computer started from.
fn target_iqn() -> Result<String> {
    let _ = Command::new("modprobe").arg("iscsi_ibft").output();
    let firmware = fs::read_to_string("/sys/firmware/ibft/target0/target-name").ok();
    let session = || {
        let sessions = fs::read_dir("/sys/class/iscsi_session").ok()?;
        sessions
            .flatten()
            .find_map(|session| fs::read_to_string(session.path().join("targetname")).ok())
    };
    firmware
        .or_else(session)
        .map(|name| name.trim_matches(['\0', '\n', ' ']).to_owned())
        .filter(|name| !name.is_empty())
        .context("this computer did not start from a Diskless Manager network disk")
}

/// A change the server asked for, remembered so a failure is reported and
/// repeated at a slow pace instead of on every check-in.
#[derive(Default)]
struct Change {
    problem: Option<String>,
    failed_at: Option<Instant>,
}

impl Change {
    fn attempt(&mut self, change: impl FnOnce() -> Result<()>) {
        if self.failed_at.is_some_and(|at| at.elapsed() < RETRY) {
            return;
        }
        *self = Self::default();
        if let Err(error) = change() {
            let problem = format!("{error:#}");
            eprintln!("{problem}");
            self.problem = Some(problem);
            self.failed_at = Some(Instant::now());
        }
    }
}

struct Service {
    server: String,
    target: String,
    http: ureq::Agent,
    screen: Option<Child>,
    ssh_change: Change,
    /// What `ssh_change` tried, so a new choice is applied at once.
    ssh_wanted: Option<bool>,
    screen_change: Change,
    power_problem: Option<String>,
    offline: bool,
}

impl Service {
    fn new(server: String, target: String) -> Self {
        let http = ureq::Agent::config_builder()
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .into();
        Self {
            server,
            target,
            http,
            screen: None,
            ssh_change: Change::default(),
            ssh_wanted: None,
            screen_change: Change::default(),
            power_problem: None,
            offline: false,
        }
    }

    /// Report, apply the answer, and return the seconds until the next report.
    fn check_in(&mut self) -> u64 {
        let details = details::collect();
        let ssh = details.ssh;
        let problems = [
            &self.power_problem,
            &self.ssh_change.problem,
            &self.screen_change.problem,
        ];
        let report = CheckIn {
            target_iqn: &self.target,
            version: env!("CARGO_PKG_VERSION"),
            details,
            problems: problems.into_iter().flatten().cloned().collect(),
        };
        match self.post::<Instructions>("/api/pxe/diskless-client/check-in", &report) {
            Ok(instructions) => {
                if std::mem::take(&mut self.offline) {
                    println!("the server answers again");
                }
                self.apply(&instructions, ssh);
                instructions
                    .interval_seconds
                    .unwrap_or(DEFAULT_INTERVAL)
                    .clamp(1, 60)
            }
            Err(error) => {
                if !std::mem::replace(&mut self.offline, true) {
                    eprintln!("could not report to the server: {error:#}");
                }
                DEFAULT_INTERVAL
            }
        }
    }

    fn post<T: serde::de::DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T> {
        let mut response = self
            .http
            .post(format!("{}{path}", self.server))
            .send_json(body)?;
        Ok(response.body_mut().read_json()?)
    }

    fn apply(&mut self, instructions: &Instructions, ssh: Option<SshState>) {
        if let Some(power) = instructions.power {
            println!("the server asked for {power:?}");
            self.power_problem = control::power(power)
                .err()
                .map(|error| format!("{error:#}"));
        }
        if self.ssh_wanted != instructions.ssh {
            self.ssh_wanted = instructions.ssh;
            self.ssh_change = Change::default();
        }
        match instructions.ssh {
            Some(wanted) if (ssh == Some(SshState::Running)) != wanted => {
                self.ssh_change.attempt(|| control::set_ssh(wanted));
            }
            _ => self.ssh_change = Change::default(),
        }
        self.share_screen(instructions.remote_access, instructions.screen_registered);
    }

    fn share_screen(&mut self, wanted: bool, registered: bool) {
        if !wanted {
            self.stop_screen();
            self.screen_change = Change::default();
            return;
        }
        if let Some(child) = &mut self.screen {
            if registered && matches!(child.try_wait(), Ok(None)) {
                return;
            }
            eprintln!("starting screen sharing again");
            self.stop_screen();
        }
        let mut started = None;
        let mut change = std::mem::take(&mut self.screen_change);
        change.attempt(|| {
            started = Some(self.start_screen().context("the screen is not shared")?);
            Ok(())
        });
        self.screen_change = change;
        self.screen = started;
    }

    fn stop_screen(&mut self) {
        if let Some(mut child) = self.screen.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Start sharing with a new password, and tell the server that password.
    /// The server's answer names the only address that may connect, so it is
    /// asked first; connections are refused until the screen is ready.
    fn start_screen(&self) -> Result<Child> {
        screen::cards()?;
        let password = new_password()?;
        let registration: ScreenRegistration = self.post(
            "/api/pxe/remote-console/register",
            &RegisterScreen {
                target_iqn: &self.target,
                password: &password,
            },
        )?;
        allow_through_firewall(&registration);
        let mut child = Command::new(std::env::current_exe()?)
            .args(["screen", &registration.allowed_host])
            .arg(registration.port.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let ready = (|| {
            let mut input = child.stdin.take().context("no input pipe")?;
            writeln!(input, "{password}")?;
            drop(input);
            let mut line = String::new();
            BufReader::new(child.stdout.take().context("no output pipe")?).read_line(&mut line)?;
            ensure!(
                line.trim() == "ready",
                "it could not start; see journalctl -u diskless-client"
            );
            Ok(())
        })();
        if let Err(error) = ready {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        Ok(child)
    }
}

/// Eight letters or digits, the most that VNC's password check uses.
fn new_password() -> Result<String> {
    const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut password = String::new();
    while password.len() < PASSWORD_LENGTH {
        let mut byte = [0];
        getrandom::getrandom(&mut byte).context("no random numbers available")?;
        // Skipping the few values left over keeps every character as likely.
        if usize::from(byte[0]) < 256 / ALPHABET.len() * ALPHABET.len() {
            password.push(ALPHABET[usize::from(byte[0]) % ALPHABET.len()].into());
        }
    }
    Ok(password)
}

/// Fedora and Red Hat block the port by default. The rule admits only the
/// server and lasts until the firewall or the computer restarts.
fn allow_through_firewall(registration: &ScreenRegistration) {
    if !Path::new("/run/firewalld").exists() && !Path::new("/usr/bin/firewall-cmd").exists() {
        return;
    }
    let rule = format!(
        "rule family=ipv4 source address={} port port={} protocol=tcp accept",
        registration.allowed_host, registration.port
    );
    let _ = Command::new("firewall-cmd")
        .args(["--quiet", "--add-rich-rule", &rule])
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_may_leave_everything_out() {
        let instructions: Instructions = serde_json::from_str("{}").unwrap();
        assert!(instructions.ssh.is_none());
        assert!(!instructions.remote_access);
        assert!(instructions.power.is_none());
    }

    #[test]
    fn passwords_have_the_form_the_server_accepts() {
        let password = new_password().unwrap();
        assert_eq!(password.len(), PASSWORD_LENGTH);
        assert!(password.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        assert_ne!(password, new_password().unwrap());
    }

    #[test]
    fn a_failed_change_is_reported_but_not_repeated_at_once() {
        let mut change = Change::default();
        change.attempt(|| anyhow::bail!("broken"));
        assert_eq!(change.problem.as_deref(), Some("broken"));
        change.attempt(|| panic!("must wait before trying again"));
        change.failed_at = None;
        change.attempt(|| Ok(()));
        assert_eq!(change.problem, None);
    }
}
