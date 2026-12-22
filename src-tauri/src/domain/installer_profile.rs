//! Bounded installer profile shared by the unattended Linux recipes.
//!
//! These values are rendered into installer answer files, so every field is
//! validated here instead of being escaped ad hoc at each call site. Free-form
//! shell text is limited to single-line post-install commands; whole-file
//! overrides are deliberately not supported because they could bypass the
//! disk gate that scopes the installer to the session's iSCSI LUN.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

/// Maximum number of extra packages one profile may request.
pub const MAX_PACKAGES: usize = 32;
/// Maximum number of post-install commands one profile may run.
pub const MAX_POST_INSTALL_COMMANDS: usize = 16;
/// Maximum length of one post-install command.
pub const MAX_COMMAND_LEN: usize = 512;

/// Optional answer-file fields for Ubuntu autoinstall and RHEL kickstart.
///
/// Empty values keep the historical generated payload unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallerProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_authorized_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_install_commands: Vec<String>,
}

impl InstallerProfile {
    /// Reject anything that cannot be safely embedded in an answer file.
    pub fn validate(&self) -> Result<()> {
        if let Some(value) = &self.hostname {
            validate_hostname(value)?;
        }
        if let Some(value) = &self.timezone {
            validate_timezone(value)?;
        }
        if let Some(value) = &self.locale {
            validate_locale(value)?;
        }
        if let Some(value) = &self.keyboard {
            validate_keyboard(value)?;
        }
        if let Some(value) = &self.ssh_authorized_key {
            validate_ssh_key(value)?;
        }
        ensure!(
            self.packages.len() <= MAX_PACKAGES,
            "an installer profile accepts at most {MAX_PACKAGES} packages"
        );
        for package in &self.packages {
            validate_package(package)?;
        }
        ensure!(
            self.post_install_commands.len() <= MAX_POST_INSTALL_COMMANDS,
            "an installer profile accepts at most {MAX_POST_INSTALL_COMMANDS} post-install commands"
        );
        for command in &self.post_install_commands {
            validate_command(command)?;
        }
        Ok(())
    }

    /// The hostname written to the installer, with the historical default.
    pub fn hostname_or_default(&self) -> &str {
        self.hostname.as_deref().unwrap_or("diskless-client")
    }
}

fn validate_hostname(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= 253,
        "hostname must contain 1 to 253 characters"
    );
    for label in value.split('.') {
        ensure!(
            !label.is_empty() && label.len() <= 63,
            "every hostname label must contain 1 to 63 characters"
        );
        ensure!(
            label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "hostname must use lowercase letters, digits, dots, or hyphens"
        );
        ensure!(
            label
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric),
            "hostname labels must start and end with a letter or digit"
        );
    }
    Ok(())
}

fn validate_timezone(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= 64,
        "timezone must contain 1 to 64 characters"
    );
    ensure!(
        value.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-'))
        }),
        "timezone must be a zone name such as UTC or Europe/Berlin"
    );
    Ok(())
}

fn validate_locale(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= 32,
        "locale must contain 1 to 32 characters"
    );
    let (language, rest) = value
        .split_once('_')
        .ok_or_else(|| anyhow::anyhow!("locale must look like en_US.UTF-8"))?;
    ensure!(
        (2..=3).contains(&language.len()) && language.bytes().all(|b| b.is_ascii_alphabetic()),
        "locale language must be two or three letters"
    );
    let (region, encoding) = rest.split_once('.').unwrap_or((rest, "UTF-8"));
    ensure!(
        region.len() == 2 && region.bytes().all(|b| b.is_ascii_alphabetic()),
        "locale region must be two letters"
    );
    ensure!(
        !encoding.is_empty()
            && encoding.len() <= 16
            && encoding
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "locale encoding is invalid"
    );
    Ok(())
}

fn validate_keyboard(value: &str) -> Result<()> {
    ensure!(
        (2..=16).contains(&value.len())
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "keyboard layout must use lowercase letters, digits, or hyphens"
    );
    Ok(())
}

fn validate_ssh_key(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= 2048 && !value.chars().any(char::is_control),
        "SSH public key must contain 1 to 2048 printable characters"
    );
    ensure!(
        ["ssh-", "ecdsa-sha2-", "sk-ssh-", "sk-ecdsa-"]
            .iter()
            .any(|prefix| value.starts_with(prefix)),
        "SSH public key must start with a supported key type"
    );
    ensure!(
        value.split_whitespace().count() >= 2,
        "SSH public key is incomplete"
    );
    ensure!(
        value.chars().all(|c| !matches!(c, '"' | '\'' | '\\')),
        "SSH public key contains unsupported quote characters"
    );
    Ok(())
}

fn validate_package(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= 64,
        "package names must contain 1 to 64 characters"
    );
    ensure!(
        value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'_' | b'-')),
        "invalid package name"
    );
    Ok(())
}

fn validate_command(value: &str) -> Result<()> {
    let trimmed = value.trim();
    ensure!(
        !trimmed.is_empty() && value.len() <= MAX_COMMAND_LEN,
        "post-install commands must contain 1 to {MAX_COMMAND_LEN} characters"
    );
    ensure!(
        !value
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')),
        "post-install commands must be single-line printable text"
    );
    ensure!(
        !trimmed.starts_with('%'),
        "post-install commands must not start with '%'"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid() -> InstallerProfile {
        InstallerProfile {
            hostname: Some("lab-pc".into()),
            timezone: Some("Europe/Berlin".into()),
            locale: Some("en_US.UTF-8".into()),
            keyboard: Some("us".into()),
            ssh_authorized_key: Some(
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITest operator@example".into(),
            ),
            packages: vec!["htop".into(), "curl".into()],
            post_install_commands: vec!["systemctl enable --now sshd".into()],
        }
    }

    #[test]
    fn a_complete_profile_is_valid_and_defaults_are_empty() {
        valid().validate().unwrap();
        InstallerProfile::default().validate().unwrap();
        assert_eq!(
            InstallerProfile::default().hostname_or_default(),
            "diskless-client"
        );
    }

    #[test]
    fn hostnames_are_lowercase_labels_without_edge_hyphens() {
        for bad in [
            "",
            "Upper",
            "-pc",
            "pc-",
            "pc..lab",
            "a".repeat(254).as_str(),
        ] {
            let profile = InstallerProfile {
                hostname: Some(bad.into()),
                ..Default::default()
            };
            assert!(profile.validate().is_err(), "{bad:?}");
        }
        for good in ["pc", "lab-pc", "pc.lab.example"] {
            let profile = InstallerProfile {
                hostname: Some(good.into()),
                ..Default::default()
            };
            profile.validate().unwrap();
        }
    }

    #[test]
    fn timezone_locale_and_keyboard_reject_path_and_quote_injection() {
        for bad in [
            "",
            "../etc/passwd",
            "/UTC",
            "UTC/",
            "Europe//Berlin",
            "UTC;reboot",
        ] {
            let profile = InstallerProfile {
                timezone: Some(bad.into()),
                ..Default::default()
            };
            assert!(profile.validate().is_err(), "{bad:?}");
        }
        for bad in ["", "en", "e_US", "en_US.UTF 8", "en_US.UTF-8\n"] {
            let profile = InstallerProfile {
                locale: Some(bad.into()),
                ..Default::default()
            };
            assert!(profile.validate().is_err(), "{bad:?}");
        }
        for bad in ["", "u", "US", "us;reboot"] {
            let profile = InstallerProfile {
                keyboard: Some(bad.into()),
                ..Default::default()
            };
            assert!(profile.validate().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn packages_are_bounded_names_and_commands_are_single_line() {
        let mut profile = valid();
        profile.packages.push("bad package".into());
        assert!(profile.validate().is_err());
        profile.packages = vec!["ok".into(); MAX_PACKAGES + 1];
        assert!(profile.validate().is_err());
        for command in ["echo ok\nreboot", "%end", "%post --nochroot"] {
            let profile = InstallerProfile {
                post_install_commands: vec![command.into()],
                ..Default::default()
            };
            assert!(profile.validate().is_err(), "{command:?}");
        }
        let profile = InstallerProfile {
            post_install_commands: vec!["x".repeat(MAX_COMMAND_LEN + 1)],
            ..Default::default()
        };
        assert!(profile.validate().is_err());
    }

    #[test]
    fn ssh_keys_require_a_known_type_and_reject_shell_quotes() {
        for bad in [
            "",
            "not-a-key",
            "ssh-ed25519",
            "ssh-ed25519 AAAA operator\"@example",
            "ssh-rsa AAAA'operator",
        ] {
            let profile = InstallerProfile {
                ssh_authorized_key: Some(bad.into()),
                ..Default::default()
            };
            assert!(profile.validate().is_err(), "{bad:?}");
        }
    }
}
