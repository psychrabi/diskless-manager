//! First-run answers for a new Windows installation.
//!
//! Without them Windows asks for a region, keyboard and account at the PC. The
//! answer file needs the account password in a form Windows can read, so the
//! password type neither prints nor serializes its value.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Shown in previews in place of the account password.
const HIDDEN_PASSWORD: &str = "[password hidden]";

/// Built-in account and group names a new local account cannot take.
const RESERVED_NAMES: [&str; 14] = [
    "administrator",
    "administrators",
    "defaultaccount",
    "defaultuser0",
    "everyone",
    "guest",
    "guests",
    "local service",
    "localservice",
    "network service",
    "networkservice",
    "system",
    "users",
    "wdagutilityaccount",
];

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct AccountPassword(String);

impl fmt::Debug for AccountPassword {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[redacted]")
    }
}

/// Every setting is required: a missing one would bring its question back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowsProfile {
    pub username: String,
    /// Left out when the profile is serialized, for example into a session.
    #[serde(skip_serializing)]
    pub password: AccountPassword,
    /// Display language, formats and system locale, such as `en-US`.
    pub locale: String,
    /// A locale, for its default keyboard, or a `0409:00000409` layout pair.
    pub input_locale: String,
    /// Windows time zone ID, such as `W. Europe Standard Time`.
    pub timezone: String,
    #[serde(default)]
    pub autologon: bool,
    #[serde(default)]
    pub administrator: bool,
}

impl WindowsProfile {
    /// Errors never repeat a value, so a misplaced password cannot leak.
    pub fn validate(&self) -> Result<()> {
        validate_username(&self.username)?;
        let password = &self.password.0;
        ensure!(
            (1..=127).contains(&password.encode_utf16().count()),
            "the Windows password must contain 1 to 127 characters"
        );
        ensure!(
            password.trim() == password && password.chars().all(allowed_in_xml),
            "the Windows password must not start or end with a space or contain control characters"
        );
        ensure!(
            is_locale(&self.locale),
            "the Windows locale must look like en-US"
        );
        ensure!(
            is_locale(&self.input_locale) || is_layout_pair(&self.input_locale),
            "the Windows input locale must look like en-US or 0409:00000409"
        );
        let zone = &self.timezone;
        ensure!(
            zone.len() <= 64
                && zone.starts_with(|c: char| c.is_ascii_alphanumeric())
                && zone.trim() == zone
                && zone
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || " .+-()".contains(c)),
            "the Windows time zone must be a Windows time zone ID such as W. Europe Standard Time"
        );
        Ok(())
    }

    /// The answer file, including the readable account password.
    pub fn answer_file(&self) -> String {
        self.render(&self.password.0)
    }

    /// The same file with the password replaced by a placeholder.
    pub fn answer_file_preview(&self) -> String {
        self.render(HIDDEN_PASSWORD)
    }

    fn render(&self, password: &str) -> String {
        let username = xml_text(&self.username);
        let password = xml_text(password);
        let locale = xml_text(&self.locale);
        let input_locale = xml_text(&self.input_locale);
        let timezone = xml_text(&self.timezone);
        let group = if self.administrator {
            "Administrators"
        } else {
            "Users"
        };
        // Windows counts sign-ins down and then stops signing in. The cleanup
        // step in the installed system removes the limit.
        let autologon = if self.autologon {
            format!(
                r#"      <AutoLogon>
        <Password>
          <Value>{password}</Value>
          <PlainText>true</PlainText>
        </Password>
        <Enabled>true</Enabled>
        <LogonCount>99</LogonCount>
        <Username>{username}</Username>
      </AutoLogon>
"#
            )
        } else {
            String::new()
        };
        let component = |name: &str| {
            format!(
                r#"<component name="{name}" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State">"#
            )
        };
        let shell = component("Microsoft-Windows-Shell-Setup");
        let international = component("Microsoft-Windows-International-Core");
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<unattend xmlns="urn:schemas-microsoft-com:unattend">
  <settings pass="specialize">
    {shell}
      <ComputerName>*</ComputerName>
      <TimeZone>{timezone}</TimeZone>
    </component>
  </settings>
  <settings pass="oobeSystem">
    {international}
      <InputLocale>{input_locale}</InputLocale>
      <SystemLocale>{locale}</SystemLocale>
      <UILanguage>{locale}</UILanguage>
      <UserLocale>{locale}</UserLocale>
    </component>
    {shell}
{autologon}      <OOBE>
        <HideEULAPage>true</HideEULAPage>
        <HideOEMRegistrationScreen>true</HideOEMRegistrationScreen>
        <HideOnlineAccountScreens>true</HideOnlineAccountScreens>
        <HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE>
        <ProtectYourPC>3</ProtectYourPC>
      </OOBE>
      <UserAccounts>
        <LocalAccounts>
          <LocalAccount wcm:action="add">
            <Password>
              <Value>{password}</Value>
              <PlainText>true</PlainText>
            </Password>
            <DisplayName>{username}</DisplayName>
            <Group>{group}</Group>
            <Name>{username}</Name>
          </LocalAccount>
        </LocalAccounts>
      </UserAccounts>
    </component>
  </settings>
</unattend>
"#
        )
    }
}

fn validate_username(name: &str) -> Result<()> {
    ensure!(
        (1..=20).contains(&name.encode_utf16().count()),
        "the Windows account name must contain 1 to 20 characters"
    );
    ensure!(
        name.trim() == name
            && !name.ends_with('.')
            && name
                .chars()
                .all(|c| allowed_in_xml(c) && !r#""/\[]:;|=,+*?<>@%"#.contains(c)),
        "the Windows account name contains characters Windows does not accept"
    );
    ensure!(
        !RESERVED_NAMES.contains(&name.to_lowercase().as_str()),
        "the Windows account name is reserved by Windows"
    );
    Ok(())
}

fn allowed_in_xml(character: char) -> bool {
    !character.is_control() && !matches!(character, '\u{FFFE}' | '\u{FFFF}')
}

/// `language[-Script]-REGION`, such as `en-US` or `sr-Latn-RS`.
fn is_locale(value: &str) -> bool {
    let letters = |part: &str| part.bytes().all(|b| b.is_ascii_alphabetic());
    let parts = value.split('-').collect::<Vec<_>>();
    let (language, script, region) = match parts.as_slice() {
        [language, region] => (*language, None, *region),
        [language, script, region] => (*language, Some(*script), *region),
        _ => return false,
    };
    (2..=3).contains(&language.len())
        && letters(language)
        && script.map_or(true, |script| script.len() == 4 && letters(script))
        && ((region.len() == 2 && letters(region))
            || (region.len() == 3 && region.bytes().all(|b| b.is_ascii_digit())))
}

fn is_layout_pair(value: &str) -> bool {
    let hex = |part: &str, length| {
        part.len() == length && part.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    value
        .split_once(':')
        .is_some_and(|(language, layout)| hex(language, 4) && hex(layout, 8))
}

fn xml_text(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => text.push_str("&amp;"),
            '<' => text.push_str("&lt;"),
            '>' => text.push_str("&gt;"),
            '"' => text.push_str("&quot;"),
            '\'' => text.push_str("&apos;"),
            other => text.push(other),
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PASSWORD: &str = r#"p<&>"'w0rd]]>"#;

    fn profile(changes: serde_json::Value) -> WindowsProfile {
        let mut value = json!({
            "username": "Lab User", "password": PASSWORD, "locale": "en-US",
            "input_locale": "0409:00000409", "timezone": "W. Europe Standard Time",
        });
        for (key, change) in changes.as_object().unwrap() {
            value[key] = change.clone();
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn accepts_the_forms_windows_uses() {
        for changes in [
            json!({}),
            json!({"username": "O'Brien & Søn"}),
            json!({"locale": "sr-Latn-RS", "input_locale": "de-DE"}),
            json!({"timezone": "Central Standard Time (Mexico)"}),
            json!({"timezone": "UTC+13"}),
        ] {
            profile(changes.clone())
                .validate()
                .unwrap_or_else(|error| panic!("{changes}: {error}"));
        }
    }

    #[test]
    fn rejects_values_windows_setup_would_stop_on_without_repeating_them() {
        for (field, values) in [
            (
                "username",
                vec![
                    "",
                    "a/b",
                    "user@lab",
                    "name.",
                    " name",
                    "line\nbreak",
                    "Administrator",
                    "SYSTEM",
                    "abcdefghijklmnopqrstu",
                ],
            ),
            ("password", vec!["", "tab\tbed", "trailing ", "bad\u{FFFF}"]),
            (
                "locale",
                vec!["", "en", "en_US.UTF-8", "en-US<", "0409:00000409"],
            ),
            ("input_locale", vec!["", "us", "0409:0409", "0409:0000040g"]),
            (
                "timezone",
                vec!["", "Europe/Berlin", "UTC</TimeZone>", " UTC"],
            ),
        ] {
            for value in values {
                let error = profile(json!({ field: value }))
                    .validate()
                    .expect_err(&format!("{field}: {value:?}"))
                    .to_string();
                assert!(
                    value.trim().len() < 9 || !error.contains(value),
                    "{field}: {error}"
                );
            }
        }
        assert!(profile(json!({"password": "x".repeat(128)}))
            .validate()
            .is_err());
    }

    #[test]
    fn a_missing_setting_is_refused() {
        for field in ["username", "password", "locale", "input_locale", "timezone"] {
            let mut value = json!({
                "username": "user", "password": "secret", "locale": "en-US",
                "input_locale": "en-US", "timezone": "UTC",
            });
            value.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<WindowsProfile>(value).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn the_password_is_escaped_and_appears_only_in_the_answer_file() {
        let profile = profile(json!({"username": "O'Brien & Co", "autologon": true}));
        let file = profile.answer_file();
        let escaped = "<Value>p&lt;&amp;&gt;&quot;&apos;w0rd]]&gt;</Value>";
        assert_eq!(file.matches(escaped).count(), 2);
        assert!(file.contains("<Name>O&apos;Brien &amp; Co</Name>"));
        assert!(!file.contains(PASSWORD));

        let preview = profile.answer_file_preview();
        assert_eq!(preview.matches(HIDDEN_PASSWORD).count(), 2);
        let stored = serde_json::to_string(&profile).unwrap();
        for text in [preview, format!("{profile:?}"), stored] {
            assert!(!text.contains("w0rd"), "{text}");
        }
    }

    #[test]
    fn sign_in_and_administrator_rights_are_opt_in() {
        let file = profile(json!({})).answer_file();
        assert!(!file.contains("<AutoLogon>"));
        assert!(file.contains("<Group>Users</Group>"));
        let file = profile(json!({"autologon": true, "administrator": true})).answer_file();
        assert!(file.contains("<Username>Lab User</Username>"));
        assert!(file.contains("<Group>Administrators</Group>"));
    }

    #[test]
    fn the_answer_file_covers_both_passes_and_keeps_client_names_free() {
        let file = profile(json!({})).answer_file();
        assert!(file.contains(r#"<settings pass="specialize">"#));
        assert!(file.contains(r#"<settings pass="oobeSystem">"#));
        assert!(file.contains("<ComputerName>*</ComputerName>"));
        assert!(file.contains("<TimeZone>W. Europe Standard Time</TimeZone>"));
        assert!(file.contains("<InputLocale>0409:00000409</InputLocale>"));
        assert!(!file.contains("SkipMachineOOBE"));
        assert_eq!(
            file.matches("<component ").count(),
            file.matches(r#"processorArchitecture="amd64""#).count()
        );
    }
}
