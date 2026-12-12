//! Manage only the packaged proxy unit. The lease allocator is controlled
//! separately, so activating the proxy can never stop an existing DHCP server.
use anyhow::{bail, ensure, Context, Result};
use std::{fs, io::Write, os::unix::fs::PermissionsExt, path::Path, process::Command};

const UNIT: &str = "diskless-proxy-dhcp.service";
const CONFIG: &str = "/etc/diskless-proxy-dhcp.conf";

struct Host<'a> {
    systemctl: &'a str,
    dnsmasq: &'a str,
    config: &'a Path,
}

impl Host<'_> {
    fn state(&self, unit: &str, property: &str) -> Result<String> {
        let output = Command::new(self.systemctl)
            .args(["show", "--value", "-p", property, unit])
            .output()?;
        ensure!(
            output.status.success(),
            "Cannot inspect {unit} through systemd"
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn control(&self, action: &str) -> Result<()> {
        let output = Command::new(self.systemctl)
            .args(["--no-ask-password", action, UNIT])
            .output()?;
        ensure!(
            output.status.success(),
            "Could not {action} {UNIT}. Check service permissions and the system journal."
        );
        Ok(())
    }

    fn write_config(&self, contents: &[u8], validate: bool) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(
            self.config.parent().context("Missing config directory")?,
        )?;
        file.write_all(contents)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
        file.as_file().sync_all()?;
        if validate {
            let result = Command::new(self.dnsmasq)
                .arg("--test")
                .arg(format!("--conf-file={}", file.path().display()))
                .output()
                .context("Install dnsmasq on the server before enabling proxy DHCP")?;
            ensure!(result.status.success(), "dnsmasq rejected the generated configuration. Check the saved network and boot settings.");
        }
        file.persist(self.config)?;
        Ok(())
    }

    fn apply(&self, config: Option<&str>) -> Result<()> {
        ensure!(
            self.state(UNIT, "LoadState")? == "loaded",
            "Install the packaged diskless-proxy-dhcp service first"
        );
        let active = match self.state(UNIT, "ActiveState")?.as_str() {
            "active" => true,
            "inactive" | "failed" => false,
            _ => bail!("Proxy DHCP is changing state. Retry shortly."),
        };
        let enabled = match self.state(UNIT, "UnitFileState")?.as_str() {
            "enabled" => true,
            "disabled" => false,
            _ => bail!("Check proxy DHCP unit enablement in systemd"),
        };
        let backup = if let Some(text) = config {
            let isc = crate::platform::detect().dhcp_service();
            ensure!(matches!(self.state(isc,"ActiveState")?.as_str(),"inactive"|"failed") &&
                matches!(self.state(isc,"UnitFileState")?.as_str(),""|"disabled"|"masked"),
                "Stop ISC DHCP and disable its start at boot in Services before activating the proxy.");
            let previous = match fs::symlink_metadata(self.config) {
                Ok(meta) => {
                    ensure!(
                        meta.is_file() && meta.len() <= 65536,
                        "Unexpected proxy configuration file"
                    );
                    let old = fs::read(self.config)?;
                    ensure!(
                        old.starts_with(b"port=0\nbind-dynamic\n"),
                        "Back up the custom proxy configuration before replacing it"
                    );
                    Some(old)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            self.write_config(text.as_bytes(), true)?;
            previous
        } else {
            None
        };
        let apply = if config.is_some() {
            self.control("enable")
                .and_then(|_| self.control("restart"))
                .and_then(|_| self.control("is-active"))
        } else {
            self.control("stop").and_then(|_| self.control("disable"))
        };
        if let Err(error) = apply {
            let mut failures = Vec::new();
            if config.is_some() {
                let restore = match backup {
                    Some(bytes) => self.write_config(&bytes, false),
                    None => fs::remove_file(self.config).map_err(Into::into),
                };
                if let Err(e) = restore {
                    failures.push(e.to_string());
                }
            }
            for action in [
                if enabled { "enable" } else { "disable" },
                if active { "restart" } else { "stop" },
            ] {
                if let Err(e) = self.control(action) {
                    failures.push(e.to_string());
                }
            }
            if !failures.is_empty() {
                bail!("{error}. Rollback also failed: {}", failures.join(", "));
            }
            return Err(error);
        }
        Ok(())
    }
}

pub async fn set_proxy(config: Option<String>) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        Host {
            systemctl: "/usr/bin/systemctl",
            dnsmasq: "/usr/sbin/dnsmasq",
            config: Path::new(CONFIG),
        }
        .apply(config.as_deref())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_activation_restores_previous_file_and_unit_state() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("systemctl");
        fs::write(
            &script,
            r#"#!/bin/sh
case "$4" in
 LoadState) echo loaded;;
 ActiveState) echo inactive;;
 UnitFileState) echo disabled;;
 *) echo "$2" >> "$0.log"; [ "$2" != restart ];;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let config = temp.path().join("proxy.conf");
        let old = "port=0\nbind-dynamic\ninterface=original\n";
        fs::write(&config, old).unwrap();
        let mut host = Host {
            systemctl: script.to_str().unwrap(),
            dnsmasq: "/bin/false",
            config: &config,
        };
        assert!(host.apply(Some("bad")).is_err());
        assert!(!script.with_extension("log").exists());
        host.dnsmasq = "/bin/true";
        assert!(host.apply(Some("replacement")).is_err());
        assert_eq!(fs::read_to_string(&config).unwrap(), old);
        assert_eq!(
            fs::read_to_string(script.with_extension("log")).unwrap(),
            "enable\nrestart\ndisable\nstop\n"
        );
    }
}
