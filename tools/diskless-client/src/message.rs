//! Shows messages from the administrator on a Linux desktop.
//!
//! The text is one argument of a fixed command, and desktops get it with their
//! markup escaped, so nothing in it is run or interpreted.

use crate::details::{self, Session};
use crate::received::{deliver, Outcome, TITLE};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the desktop may take to accept a message.
const DESKTOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Show `text` to everybody whose desktop is on a monitor now.
pub fn show(text: &str) -> Outcome {
    deliver(text, &desktop_users(&details::sessions()), notify)
}

/// Users whose desktop is on a monitor now.
fn desktop_users(sessions: &[Session]) -> Vec<u32> {
    let mut users: Vec<u32> = sessions
        .iter()
        .filter(|session| session.active && session.desktop.is_some())
        .filter_map(|session| session.uid)
        .collect();
    users.sort_unstable();
    users.dedup();
    users
}

fn notify(uid: u32, text: &str) -> Outcome {
    let runtime = format!("/run/user/{uid}");
    let Ok(owner) = std::fs::metadata(&runtime) else {
        return Outcome::Refused;
    };
    let started = Instant::now();
    // Only the user may use the user's own message bus. Setting the user also
    // drops root's supplementary groups. The output is discarded, because an
    // error can repeat the text.
    let status = Command::new("busctl")
        .args(arguments(text))
        .uid(uid)
        .gid(owner.gid())
        .current_dir("/")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime}/bus"),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match status {
        Ok(status) if status.success() => Outcome::Shown,
        // Without an answer in time, the desktop may still show it.
        Ok(_) if started.elapsed() >= DESKTOP_TIMEOUT => Outcome::Unconfirmed,
        _ => Outcome::Refused,
    }
}

/// A call to the desktop's notification service. `notify-send` is not always
/// installed, and it interprets backslashes in the text.
fn arguments(text: &str) -> Vec<String> {
    [
        "--user",
        &format!("--timeout={}", DESKTOP_TIMEOUT.as_secs()),
        "--",
        "call",
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
        "Notify",
        "susssasa{sv}i",
        "Diskless Client",
        "0",
        "",
        TITLE,
        &escape_markup(text),
        // No buttons.
        "0",
        // Critical urgency: it stays until the user closes it.
        "1",
        "urgency",
        "y",
        "2",
        "0",
    ]
    .map(str::to_owned)
    .into()
}

/// Desktops read the text of a notification as simple markup.
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_is_a_single_argument_without_markup() {
        let plain = arguments("x");
        let hostile = arguments("--help; $(reboot) `id` \\x3c\n<b>&</b>");
        assert_eq!(plain.len(), hostile.len());
        let changed: Vec<usize> = (0..plain.len())
            .filter(|&index| plain[index] != hostile[index])
            .collect();
        assert_eq!(changed.len(), 1);
        let options_end = hostile.iter().position(|value| value == "--").unwrap();
        assert!(changed[0] > options_end);
        assert_eq!(
            hostile[changed[0]],
            "--help; $(reboot) `id` \\x3c\n&lt;b&gt;&amp;&lt;/b&gt;"
        );
    }

    #[test]
    fn only_desktops_on_a_monitor_get_messages() {
        let session = |uid, active, desktop: Option<&str>| Session {
            user: "sam".into(),
            uid: Some(uid),
            active,
            desktop: desktop.map(Into::into),
        };
        let sessions = [
            session(1000, true, Some("KDE (wayland)")),
            session(1000, true, Some("x11")),
            session(1001, false, Some("x11")),
            session(1002, true, None),
        ];
        assert_eq!(desktop_users(&sessions), [1000]);
    }
}
