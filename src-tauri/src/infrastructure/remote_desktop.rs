//! FreeRDP viewer launch on the management server's own desktop.
//!
//! Finds the active local Wayland or X11 session through logind and the
//! runtime directory, then starts the matching FreeRDP build inside it.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path as StdPath, PathBuf};
use std::process::Stdio;
use std::time::SystemTime;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command as RdpCommand};
use tracing::{error, info};

fn rdp_arguments(ip: &str, port: u16, username: &str, os: &str) -> Vec<String> {
    let endpoint = if ip.contains(':') {
        format!("[{ip}]:{port}")
    } else {
        format!("{ip}:{port}")
    };
    let mut args = vec![
        format!("/v:{endpoint}"),
        format!("/u:{username}"),
        "/d:".into(),
        "/from-stdin:force".into(),
        "/cert:tofu".into(),
        "/w:1920".into(),
        "/h:1080".into(),
        "/dynamic-resolution".into(),
        "/network:lan".into(),
        "/timeout:20000".into(),
    ];
    if os == "windows" {
        args.push("/sec:nla".into());
    }
    args
}

fn configure_rdp_process(cmd: &mut RdpCommand) {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
}

fn build_rdp_command(program: &str, ip: &str, port: u16, username: &str, os: &str) -> RdpCommand {
    let mut cmd = RdpCommand::new(program);
    cmd.args(rdp_arguments(ip, port, username, os));
    configure_rdp_process(&mut cmd);
    cmd
}

/// Detect failures that stop the viewer before it can open a window.
async fn check_rdp_startup(process: &mut Child) -> Result<(), String> {
    match tokio::time::timeout(std::time::Duration::from_secs(1), process.wait()).await {
        Ok(Ok(status)) => Err(format!("FreeRDP exited during startup ({status})")),
        Ok(Err(error)) => Err(format!("Could not check FreeRDP startup: {error}")),
        Err(_) => Ok(()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RdpDisplay {
    Wayland {
        runtime_dir: PathBuf,
        display: String,
        x11_display: Option<String>,
        x11_authority: Option<PathBuf>,
    },
    X11 {
        display: String,
        x11_authority: Option<PathBuf>,
    },
}

impl RdpDisplay {
    fn label(&self) -> &'static str {
        match self {
            RdpDisplay::Wayland { .. } => "Wayland",
            RdpDisplay::X11 { .. } => "X11",
        }
    }

    fn programs(&self) -> &'static [&'static str] {
        match self {
            RdpDisplay::Wayland {
                x11_display: Some(_),
                ..
            } => &["wlfreerdp3", "wlfreerdp", "xfreerdp3", "xfreerdp"],
            RdpDisplay::Wayland { .. } => &["wlfreerdp3", "wlfreerdp"],
            RdpDisplay::X11 { .. } => &["xfreerdp3", "xfreerdp"],
        }
    }

    fn environment(&self) -> Vec<(&'static str, String)> {
        match self {
            RdpDisplay::Wayland {
                runtime_dir,
                display,
                x11_display,
                x11_authority,
            } => {
                let mut environment = vec![
                    (
                        "XDG_RUNTIME_DIR",
                        runtime_dir.to_string_lossy().into_owned(),
                    ),
                    ("WAYLAND_DISPLAY", display.clone()),
                ];
                if let Some(x11_display) = x11_display {
                    environment.push(("DISPLAY", x11_display.clone()));
                    if let Some(x11_authority) = x11_authority {
                        environment
                            .push(("XAUTHORITY", x11_authority.to_string_lossy().into_owned()));
                    }
                }
                environment
            }
            RdpDisplay::X11 {
                display,
                x11_authority,
            } => {
                let mut environment = vec![("DISPLAY", display.clone())];
                if let Some(x11_authority) = x11_authority {
                    environment.push(("XAUTHORITY", x11_authority.to_string_lossy().into_owned()));
                }
                environment
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RdpSession {
    user: Option<String>,
    uid: u32,
    display: RdpDisplay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LogindSession {
    id: String,
    user: String,
    uid: u32,
    kind: String,
    display: String,
    active: bool,
    remote: bool,
    class: String,
    state: String,
}

fn parse_logind_properties(output: &str) -> HashMap<String, String> {
    output
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

fn logind_session(id: String, properties: &HashMap<String, String>) -> Option<LogindSession> {
    Some(LogindSession {
        id,
        user: properties.get("Name")?.clone(),
        uid: properties.get("User")?.parse().ok()?,
        kind: properties.get("Type")?.clone(),
        display: properties.get("Display").cloned().unwrap_or_default(),
        active: properties.get("Active").is_some_and(|value| value == "yes"),
        remote: properties.get("Remote").is_some_and(|value| value == "yes"),
        class: properties.get("Class")?.clone(),
        state: properties.get("State").cloned().unwrap_or_default(),
    })
}

fn graphical_sessions(sessions: Vec<LogindSession>) -> Vec<LogindSession> {
    let mut sessions: Vec<_> = sessions
        .into_iter()
        .filter(|session| {
            session.active
                && !session.remote
                && session.class == "user"
                && session.state == "active"
                && matches!(session.kind.as_str(), "wayland" | "x11")
        })
        .collect();
    sessions.sort_by_key(|session| session.kind != "wayland");
    sessions
}

#[cfg(test)]
fn select_graphical_session(sessions: Vec<LogindSession>) -> Option<LogindSession> {
    graphical_sessions(sessions).into_iter().next()
}

fn effective_uid() -> Option<u32> {
    std::fs::metadata("/proc/self")
        .ok()
        .map(|metadata| metadata.uid())
}

fn wayland_socket_available(display: &StdPath, runtime_dir: Option<&StdPath>) -> bool {
    let socket = if display.is_absolute() {
        display.to_owned()
    } else if let Some(runtime_dir) = runtime_dir.filter(|path| path.is_absolute()) {
        runtime_dir.join(display)
    } else {
        return false;
    };
    std::fs::metadata(socket).is_ok_and(|metadata| metadata.file_type().is_socket())
}

fn preferred_wayland_socket(runtime_dir: &StdPath, preferred: Option<&str>) -> Option<String> {
    if let Some(preferred) = preferred {
        if wayland_socket_available(StdPath::new(preferred), Some(runtime_dir)) {
            return Some(preferred.to_owned());
        }
    }
    let mut sockets: Vec<(SystemTime, String)> = std::fs::read_dir(runtime_dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.starts_with("wayland-") || name.ends_with(".lock") {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            if !metadata.file_type().is_socket() {
                return None;
            }
            Some((metadata.modified().ok()?, name))
        })
        .collect();
    sockets.sort_by_key(|entry| Reverse(entry.0));
    sockets.into_iter().next().map(|(_, name)| name)
}

fn newest_xauth(runtime_dir: &StdPath) -> Option<PathBuf> {
    let mut files: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(runtime_dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.starts_with("xauth_") {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            Some((metadata.modified().ok()?, entry.path()))
        })
        .collect();
    files.sort_by_key(|entry| Reverse(entry.0));
    files.into_iter().next().map(|(_, path)| path)
}

fn x11_authority(runtime_dir: &StdPath, home: Option<&StdPath>) -> Option<PathBuf> {
    if let Some(home) = home {
        let path = home.join(".Xauthority");
        if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0) {
            return Some(path);
        }
    }
    let gdm = runtime_dir.join("gdm").join("Xauthority");
    if gdm.is_file() {
        return Some(gdm);
    }
    newest_xauth(runtime_dir)
}

fn x11_display_from_sockets() -> Option<String> {
    let mut sockets: Vec<(SystemTime, u32)> = std::fs::read_dir("/tmp/.X11-unix")
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let number = name.strip_prefix('X')?.parse::<u32>().ok()?;
            let metadata = entry.metadata().ok()?;
            if !metadata.file_type().is_socket() {
                return None;
            }
            Some((metadata.modified().ok()?, number))
        })
        .collect();
    sockets.sort_by_key(|entry| Reverse(entry.0));
    sockets
        .into_iter()
        .next()
        .map(|(_, number)| format!(":{number}"))
}

fn current_rdp_display() -> Option<RdpDisplay> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let wayland_display = std::env::var_os("WAYLAND_DISPLAY").map(PathBuf::from);
    let x11_display = std::env::var("DISPLAY")
        .ok()
        .filter(|display| !display.is_empty());
    let x11_authority = std::env::var_os("XAUTHORITY").map(PathBuf::from);

    if let Some(wayland_display) = wayland_display.as_deref() {
        if wayland_socket_available(wayland_display, runtime_dir.as_deref()) {
            let runtime_dir = if wayland_display.is_absolute() {
                wayland_display.parent()?.to_path_buf()
            } else {
                runtime_dir?
            };
            let display = wayland_display.file_name()?.to_string_lossy().into_owned();
            return Some(RdpDisplay::Wayland {
                runtime_dir,
                display,
                x11_display,
                x11_authority,
            });
        }
    }

    x11_display.map(|display| RdpDisplay::X11 {
        display,
        x11_authority,
    })
}

async fn logind_graphical_sessions() -> Vec<LogindSession> {
    let output = match RdpCommand::new("loginctl")
        .args(["list-sessions", "--no-legend"])
        .output()
        .await
    {
        Ok(output) if output.status.success() => output,
        _ => return Vec::new(),
    };
    let ids: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect();
    let mut sessions = Vec::new();
    for id in ids {
        let output = match RdpCommand::new("loginctl")
            .args(["show-session", &id])
            .output()
            .await
        {
            Ok(output) if output.status.success() => output,
            _ => continue,
        };
        let properties = parse_logind_properties(&String::from_utf8_lossy(&output.stdout));
        if let Some(session) = logind_session(id, &properties) {
            sessions.push(session);
        }
    }
    sessions
}

async fn detected_rdp_session() -> Option<RdpSession> {
    if let Some(display) = current_rdp_display() {
        return Some(RdpSession {
            user: None,
            uid: effective_uid().unwrap_or(0),
            display,
        });
    }

    for session in graphical_sessions(logind_graphical_sessions().await) {
        let runtime_dir = PathBuf::from(format!("/run/user/{}", session.uid));
        let home = user_home(session.uid);
        let x11_authority = x11_authority(&runtime_dir, home.as_deref());
        let display = match session.kind.as_str() {
            "wayland" => {
                let Some(display) = preferred_wayland_socket(
                    &runtime_dir,
                    std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
                ) else {
                    continue;
                };
                RdpDisplay::Wayland {
                    runtime_dir,
                    display,
                    x11_display: x11_display_from_sockets(),
                    x11_authority,
                }
            }
            "x11" => {
                let display = if session.display.is_empty() {
                    let Some(display) = x11_display_from_sockets() else {
                        continue;
                    };
                    display
                } else {
                    session.display.clone()
                };
                RdpDisplay::X11 {
                    display,
                    x11_authority,
                }
            }
            _ => continue,
        };
        info!(
            session = %session.id,
            kind = %session.kind,
            user = %session.user,
            "Using desktop session for FreeRDP"
        );
        return Some(RdpSession {
            user: Some(session.user),
            uid: session.uid,
            display,
        });
    }
    None
}

fn user_home(uid: u32) -> Option<PathBuf> {
    std::fs::read_to_string("/etc/passwd")
        .ok()?
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            let _name = fields.next()?;
            let _password = fields.next()?;
            let id = fields.next()?.parse::<u32>().ok()?;
            let _gid = fields.next()?;
            let _gecos = fields.next()?;
            let home = fields.next()?;
            (id == uid).then(|| PathBuf::from(home))
        })
}

fn program_available(program: &str) -> bool {
    let mut directories: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect())
        .unwrap_or_default();
    directories
        .extend(["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));
    directories
        .iter()
        .any(|directory| directory.join(program).is_file())
}

fn build_rdp_session_command(
    program: &str,
    session: &RdpSession,
    ip: &str,
    port: u16,
    username: &str,
    os: &str,
) -> RdpCommand {
    let run_as_user = match (session.user.as_deref(), effective_uid()) {
        (Some(user), Some(0)) if session.uid != 0 => Some(user),
        _ => None,
    };
    let cmd = if let Some(user) = run_as_user {
        let mut cmd = RdpCommand::new("runuser");
        cmd.arg("-u").arg(user).arg("--").arg("env");
        if let Some(home) = user_home(session.uid) {
            cmd.arg(format!("HOME={}", home.to_string_lossy()));
            cmd.arg(format!(
                "XDG_CONFIG_HOME={}",
                home.join(".config").to_string_lossy()
            ));
        }
        for (key, value) in session.display.environment() {
            cmd.arg(format!("{key}={value}"));
        }
        cmd.arg(program);
        cmd.args(rdp_arguments(ip, port, username, os));
        configure_rdp_process(&mut cmd);
        cmd
    } else {
        let mut cmd = build_rdp_command(program, ip, port, username, os);
        for (key, value) in session.display.environment() {
            cmd.env(key, value);
        }
        cmd
    };
    cmd
}

/// Open a FreeRDP viewer for `ip:port` in the server's active graphical
/// session and return a label naming the viewer and display server.
///
/// The password is written to the viewer's stdin, never its arguments. When
/// the service runs as root, the viewer runs as the session owner via
/// `runuser`. Returns a user-facing message when no session or viewer is
/// available or the viewer exits during startup.
pub async fn launch_rdp_viewer(
    ip: &str,
    port: u16,
    username: &str,
    password: &str,
    os: &str,
) -> Result<String, String> {
    let session = detected_rdp_session().await.ok_or_else(|| {
        "Diskless Manager could not find an active Wayland or X11 desktop session on the server. Log in to the server desktop and try again.".to_string()
    })?;
    if session.user.is_some() && !program_available("runuser") {
        return Err(
            "The Diskless Manager service needs runuser to open FreeRDP in the desktop session."
                .into(),
        );
    }
    let programs = session.display.programs();
    for &program in programs {
        if !program_available(program) {
            continue;
        }
        let mut process =
            match build_rdp_session_command(program, &session, ip, port, username, os).spawn() {
                Ok(process) => process,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("Could not start FreeRDP: {error}")),
            };
        let mut stdin = process
            .stdin
            .take()
            .ok_or("FreeRDP password pipe unavailable")?;
        stdin
            .write_all(format!("{password}\n").as_bytes())
            .await
            .map_err(|_| "FreeRDP closed the password pipe during startup")?;
        drop(stdin);

        check_rdp_startup(&mut process).await?;
        tokio::spawn(async move {
            match process.wait().await {
                Ok(status) if !status.success() => error!(%status, "FreeRDP viewer exited"),
                Err(error) => error!(%error, "Failed to wait for FreeRDP viewer"),
                _ => {}
            }
        });
        return Ok(format!("{program} on {}", session.display.label()));
    }
    Err(format!(
        "No FreeRDP viewer for the server's {} session is installed. Tried {}.",
        session.display.label(),
        programs.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rdp_viewer_prefers_native_wayland_and_only_uses_available_display_types() {
        let wayland = RdpDisplay::Wayland {
            runtime_dir: PathBuf::from("/run/user/1000"),
            display: "wayland-1".into(),
            x11_display: None,
            x11_authority: None,
        };
        assert_eq!(wayland.programs(), ["wlfreerdp3", "wlfreerdp"]);

        let wayland_with_xwayland = RdpDisplay::Wayland {
            runtime_dir: PathBuf::from("/run/user/1000"),
            display: "wayland-1".into(),
            x11_display: Some(":0".into()),
            x11_authority: None,
        };
        assert_eq!(
            wayland_with_xwayland.programs(),
            ["wlfreerdp3", "wlfreerdp", "xfreerdp3", "xfreerdp"]
        );

        let x11 = RdpDisplay::X11 {
            display: ":0".into(),
            x11_authority: None,
        };
        assert_eq!(x11.programs(), ["xfreerdp3", "xfreerdp"]);
    }

    #[test]
    fn x11_authority_prefers_the_user_cookie_then_gdm_then_runtime_files() {
        let runtime_dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        assert_eq!(x11_authority(runtime_dir.path(), Some(home.path())), None);

        let gdm = runtime_dir.path().join("gdm");
        std::fs::create_dir(&gdm).unwrap();
        std::fs::write(gdm.join("Xauthority"), b"cookie").unwrap();
        assert_eq!(
            x11_authority(runtime_dir.path(), Some(home.path())),
            Some(gdm.join("Xauthority"))
        );

        std::fs::write(home.path().join(".Xauthority"), b"cookie").unwrap();
        assert_eq!(
            x11_authority(runtime_dir.path(), Some(home.path())),
            Some(home.path().join(".Xauthority"))
        );

        let fallback_dir = tempfile::tempdir().unwrap();
        std::fs::write(fallback_dir.path().join("xauth_test"), b"cookie").unwrap();
        assert_eq!(
            x11_authority(fallback_dir.path(), None),
            Some(fallback_dir.path().join("xauth_test"))
        );
    }

    #[test]
    fn wayland_socket_selection_prefers_the_requested_socket_and_ignores_files() {
        let runtime_dir = tempfile::tempdir().unwrap();
        let first = runtime_dir.path().join("wayland-0");
        let second = runtime_dir.path().join("wayland-1");
        let _first = std::os::unix::net::UnixListener::bind(&first).unwrap();
        let _second = std::os::unix::net::UnixListener::bind(&second).unwrap();
        std::fs::write(runtime_dir.path().join("wayland-9.lock"), b"").unwrap();
        std::fs::write(runtime_dir.path().join("wayland-file"), b"").unwrap();

        assert_eq!(
            preferred_wayland_socket(runtime_dir.path(), Some("wayland-0")).as_deref(),
            Some("wayland-0")
        );
        let selected = preferred_wayland_socket(runtime_dir.path(), Some("wayland-9")).unwrap();
        assert!(selected == "wayland-0" || selected == "wayland-1");
        assert_eq!(
            preferred_wayland_socket(runtime_dir.path(), None).as_deref(),
            Some(selected.as_str())
        );
    }

    #[test]
    fn viewer_environment_matches_the_detected_display_server() {
        let wayland = RdpDisplay::Wayland {
            runtime_dir: PathBuf::from("/run/user/1000"),
            display: "wayland-1".into(),
            x11_display: Some(":0".into()),
            x11_authority: Some(PathBuf::from("/run/user/1000/xauth_test")),
        };
        assert_eq!(
            wayland.environment(),
            [
                ("XDG_RUNTIME_DIR", "/run/user/1000".into()),
                ("WAYLAND_DISPLAY", "wayland-1".into()),
                ("DISPLAY", ":0".into()),
                ("XAUTHORITY", "/run/user/1000/xauth_test".into()),
            ]
        );

        let x11 = RdpDisplay::X11 {
            display: ":0".into(),
            x11_authority: Some(PathBuf::from("/home/alice/.Xauthority")),
        };
        assert_eq!(
            x11.environment(),
            [
                ("DISPLAY", ":0".into()),
                ("XAUTHORITY", "/home/alice/.Xauthority".into()),
            ]
        );
    }

    #[test]
    fn logind_selection_prefers_active_local_wayland_sessions() {
        let session =
            |id: &str, kind: &str, class: &str, active: bool, remote: bool| LogindSession {
                id: id.into(),
                user: "alice".into(),
                uid: 1000,
                kind: kind.into(),
                display: if kind == "x11" {
                    ":0".into()
                } else {
                    String::new()
                },
                active,
                remote,
                class: class.into(),
                state: if active {
                    "active".into()
                } else {
                    "online".into()
                },
            };
        let selected = select_graphical_session(vec![
            session("1", "tty", "manager", true, false),
            session("2", "x11", "user", true, false),
            session("3", "wayland", "user", true, false),
            session("4", "wayland", "user", true, true),
            session("5", "wayland", "user", false, false),
        ])
        .unwrap();
        assert_eq!(selected.id, "3");
        assert_eq!(
            select_graphical_session(vec![
                session("6", "tty", "user", true, false),
                session("7", "x11", "user", true, false),
            ])
            .unwrap()
            .id,
            "7"
        );
        assert!(select_graphical_session(vec![session("8", "tty", "user", true, false)]).is_none());
    }

    #[test]
    fn logind_properties_keep_empty_display_values() {
        let properties = parse_logind_properties("Id=3\nType=wayland\nDisplay=\nActive=yes\n");
        assert_eq!(properties.get("Type").map(String::as_str), Some("wayland"));
        assert_eq!(properties.get("Display").map(String::as_str), Some(""));
    }

    #[test]
    fn wayland_display_requires_a_socket() {
        let runtime_dir = tempfile::tempdir().unwrap();
        let path = runtime_dir.path().join("wayland-test");
        assert!(!wayland_socket_available(
            StdPath::new("wayland-test"),
            Some(runtime_dir.path())
        ));
        let _display = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(wayland_socket_available(
            StdPath::new("wayland-test"),
            Some(runtime_dir.path())
        ));
        assert!(wayland_socket_available(&path, None));
        assert!(!wayland_socket_available(
            StdPath::new("wayland-test"),
            None
        ));
    }

    #[tokio::test]
    async fn immediate_viewer_exit_is_a_startup_failure() {
        let mut process = RdpCommand::new("sh")
            .args(["-c", "exit 24"])
            .spawn()
            .unwrap();
        let error = check_rdp_startup(&mut process).await.unwrap_err();
        assert!(error.contains("exited during startup"));
        assert!(error.contains("24"));
    }

    #[test]
    fn linux_rdp_negotiates_security_and_keeps_password_out_of_args() {
        let cmd = build_rdp_command("xfreerdp", "192.168.1.101", 3390, "diskless", "linux");
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert!(args.contains(&"/from-stdin:force"));
        assert!(args.contains(&"/v:192.168.1.101:3390"));
        assert!(!args
            .iter()
            .any(|a| a.starts_with("/p:") || *a == "/sec:nla"));
        assert!(build_rdp_command(
            "xfreerdp",
            "192.168.1.102",
            3389,
            "Administrator",
            "windows"
        )
        .as_std()
        .get_args()
        .any(|a| a == "/sec:nla"));
    }
}
