//! Configuration, argument parsing, and status records for the persistent
//! `DisklessManagerAgent` Windows service.
//!
//! Nothing in this module calls the service control manager, so the contracts
//! are compiled and tested on every build host. Service mode refuses
//! `installation_verification` because that report path can shut the machine
//! down; only the interactive one-shot report may do that.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::windows_client_report::ReporterConfig;

pub const DEFAULT_SERVICE_CONFIG: &str = r"C:\ProgramData\Diskless Manager\service.json";
/// Six hours balances timely driver inventory against report and SSH load.
pub const DEFAULT_REPORT_INTERVAL_MINUTES: u64 = 360;
/// Seven days. Longer intervals are indistinguishable from a broken agent.
pub const MAX_REPORT_INTERVAL_MINUTES: u64 = 7 * 24 * 60;

fn default_report_config() -> PathBuf {
    PathBuf::from(crate::DEFAULT_REPORT_CONFIG)
}

fn default_report_on_start() -> bool {
    true
}

fn default_report_interval() -> u64 {
    DEFAULT_REPORT_INTERVAL_MINUTES
}

/// On-disk service configuration. Unknown fields are rejected so a typo cannot
/// silently disable reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    #[serde(default = "default_report_config")]
    pub report_config: PathBuf,
    #[serde(default = "default_report_on_start")]
    pub report_on_start: bool,
    /// Minutes between reports. Zero reports once at service start, if
    /// `report_on_start` is enabled, and then idles until stopped.
    #[serde(default = "default_report_interval")]
    pub report_interval_minutes: u64,
}

impl ServiceConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read service configuration {}", path.display()))?;
        let config: Self =
            serde_json::from_str(&content).context("invalid service configuration JSON")?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.report_config.as_os_str().is_empty(),
            "service configuration requires report_config"
        );
        anyhow::ensure!(
            self.report_interval_minutes <= MAX_REPORT_INTERVAL_MINUTES,
            "report_interval_minutes must be at most {MAX_REPORT_INTERVAL_MINUTES} (7 days); use 0 to disable periodic reporting"
        );
        Ok(())
    }
}

/// Diagnostic record written by the running service and read by status
/// commands and the GUI. It is not authoritative for process state; the
/// service control manager answers that.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatusRecord {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_report_utc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_report_ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_report_utc: Option<String>,
}

/// Merged service state returned by `service status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentServiceStatus {
    pub installed: bool,
    pub state: String,
    pub pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_report_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_report_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_report_utc: Option<String>,
}

impl AgentServiceStatus {
    pub fn from_record(
        installed: bool,
        state: impl Into<String>,
        pid: u32,
        record: Option<ServiceStatusRecord>,
    ) -> Self {
        let record = record.unwrap_or_default();
        Self {
            installed,
            state: state.into(),
            pid,
            last_report_utc: record.last_report_utc,
            last_report_ok: record.last_report_ok,
            last_error: record.last_error,
            next_report_utc: record.next_report_utc,
        }
    }
}

/// The service status file is a sibling of the service configuration so a
/// custom `--config` directory keeps its own status.
pub fn status_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name("service-status.json")
}

pub fn read_status_record(config_path: &Path) -> Option<ServiceStatusRecord> {
    let content = std::fs::read_to_string(status_path(config_path)).ok()?;
    serde_json::from_str(&content).ok()
}

pub fn write_status_record(config_path: &Path, record: &ServiceStatusRecord) -> Result<()> {
    let path = status_path(config_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let mut bytes = serde_json::to_vec_pretty(record)?;
    bytes.push(b'\n');
    // Rename replaces the previous file atomically, so a status reader never
    // observes a half-written document.
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, &bytes)
        .with_context(|| format!("failed to write {}", temporary.display()))?;
    std::fs::rename(&temporary, &path)
        .with_context(|| format!("failed to replace {}", path.display()))
}

pub fn write_config(config_path: &Path, config: &ServiceConfig) -> Result<()> {
    config.validate()?;
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let mut bytes = serde_json::to_vec_pretty(config)?;
    bytes.push(b'\n');
    std::fs::write(config_path, bytes).with_context(|| {
        format!(
            "failed to write service configuration {}",
            config_path.display()
        )
    })
}

/// Reject the shutdown-capable verification report in a service that must not
/// power off an unattended client.
pub fn validate_reporting_contract(config: &ReporterConfig) -> Result<()> {
    anyhow::ensure!(
        !config.installation_verification,
        "service mode refuses installation_verification=true because that report can shut this machine down; use the one-shot report-client path for verification"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInstallOptions {
    pub config_path: PathBuf,
    pub report_config: Option<PathBuf>,
    pub interval_minutes: Option<u64>,
    pub report_on_start: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceCommand {
    Install(ServiceInstallOptions),
    Uninstall,
    Start,
    Stop,
    Restart,
    Status { config_path: PathBuf },
    Run { config_path: PathBuf },
}

/// Parse the arguments after the `service` verb. Keeping this pure makes the
/// command surface testable without a Windows build.
pub fn parse_service_args(args: &[String]) -> Result<ServiceCommand> {
    let (command, rest) = args.split_first().context(
        "service requires a command: install, uninstall, start, stop, restart, status, or run",
    )?;
    match command.as_str() {
        "install" => parse_install(rest),
        "uninstall" | "start" | "stop" | "restart" => {
            anyhow::ensure!(rest.is_empty(), "service {command} accepts no arguments");
            match command.as_str() {
                "uninstall" => Ok(ServiceCommand::Uninstall),
                "start" => Ok(ServiceCommand::Start),
                "stop" => Ok(ServiceCommand::Stop),
                _ => Ok(ServiceCommand::Restart),
            }
        }
        "status" => match rest {
            [] => Ok(ServiceCommand::Status {
                config_path: PathBuf::from(DEFAULT_SERVICE_CONFIG),
            }),
            [flag, value] if flag == "--config" => Ok(ServiceCommand::Status {
                config_path: PathBuf::from(value),
            }),
            _ => bail!("service status accepts only [--config <path>]"),
        },
        "run" => match rest {
            [] => Ok(ServiceCommand::Run {
                config_path: PathBuf::from(DEFAULT_SERVICE_CONFIG),
            }),
            [path] if !path.starts_with("--") => Ok(ServiceCommand::Run {
                config_path: PathBuf::from(path),
            }),
            _ => bail!("service run accepts at most one configuration path"),
        },
        other => bail!("unknown service command: {other}"),
    }
}

fn parse_install(args: &[String]) -> Result<ServiceCommand> {
    let mut options = ServiceInstallOptions {
        config_path: PathBuf::from(DEFAULT_SERVICE_CONFIG),
        report_config: None,
        interval_minutes: None,
        report_on_start: None,
    };
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        match flag {
            "--config" | "--report-config" | "--interval-minutes" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| anyhow::anyhow!("{flag} requires a value"))?;
                anyhow::ensure!(
                    !value.starts_with("--"),
                    "{flag} requires a value, not another flag"
                );
                match flag {
                    "--config" => options.config_path = PathBuf::from(value),
                    "--report-config" => options.report_config = Some(PathBuf::from(value)),
                    _ => {
                        options.interval_minutes = Some(value.parse().map_err(|_| {
                            anyhow::anyhow!("--interval-minutes requires whole minutes")
                        })?)
                    }
                }
            }
            "--no-report-on-start" => options.report_on_start = Some(false),
            "--report-on-start" => options.report_on_start = Some(true),
            other => bail!("unknown service install argument: {other}"),
        }
        index += 1;
    }
    if let Some(interval) = options.interval_minutes {
        anyhow::ensure!(
            interval <= MAX_REPORT_INTERVAL_MINUTES,
            "--interval-minutes must be at most {MAX_REPORT_INTERVAL_MINUTES}"
        );
    }
    Ok(ServiceCommand::Install(options))
}

/// Merge install flags over the existing configuration so re-running install
/// to change one value does not reset the others.
pub fn resolve_install_config(options: &ServiceInstallOptions) -> Result<(PathBuf, ServiceConfig)> {
    let existing = ServiceConfig::load(&options.config_path).ok();
    let config = ServiceConfig {
        report_config: options
            .report_config
            .clone()
            .or_else(|| existing.as_ref().map(|config| config.report_config.clone()))
            .unwrap_or_else(default_report_config),
        report_on_start: options
            .report_on_start
            .or_else(|| existing.as_ref().map(|config| config.report_on_start))
            .unwrap_or_else(default_report_on_start),
        report_interval_minutes: options
            .interval_minutes
            .or_else(|| {
                existing
                    .as_ref()
                    .map(|config| config.report_interval_minutes)
            })
            .unwrap_or_else(default_report_interval),
    };
    config.validate()?;
    Ok((options.config_path.clone(), config))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config(report_config: &str) -> ServiceConfig {
        ServiceConfig {
            report_config: PathBuf::from(report_config),
            report_on_start: true,
            report_interval_minutes: DEFAULT_REPORT_INTERVAL_MINUTES,
        }
    }

    #[test]
    fn config_roundtrips_through_the_disk() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.json");
        let config = sample_config(r"C:\ProgramData\Diskless Manager\client-report.json");
        write_config(&path, &config).unwrap();
        assert_eq!(ServiceConfig::load(&path).unwrap(), config);
    }

    #[test]
    fn missing_fields_use_documented_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.json");
        std::fs::write(&path, "{}").unwrap();
        let config = ServiceConfig::load(&path).unwrap();
        assert_eq!(
            config.report_config,
            PathBuf::from(crate::DEFAULT_REPORT_CONFIG)
        );
        assert!(config.report_on_start);
        assert_eq!(
            config.report_interval_minutes,
            DEFAULT_REPORT_INTERVAL_MINUTES
        );
    }

    #[test]
    fn interval_above_the_maximum_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.json");
        std::fs::write(
            &path,
            format!(
                r#"{{"report_interval_minutes":{}}}"#,
                MAX_REPORT_INTERVAL_MINUTES + 1
            ),
        )
        .unwrap();
        assert!(ServiceConfig::load(&path).is_err());
    }

    #[test]
    fn empty_report_config_and_unknown_fields_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("service.json");
        std::fs::write(&path, r#"{"report_config":""}"#).unwrap();
        assert!(ServiceConfig::load(&path).is_err());
        std::fs::write(&path, r#"{"report_intervall_minutes":60}"#).unwrap();
        assert!(ServiceConfig::load(&path).is_err());
    }

    #[test]
    fn status_record_roundtrips_beside_the_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("service.json");
        assert_eq!(
            status_path(&config_path),
            directory.path().join("service-status.json")
        );
        assert!(read_status_record(&config_path).is_none());

        let record = ServiceStatusRecord {
            state: "running".to_string(),
            pid: 42,
            last_report_utc: Some("2026-12-07T00:00:00Z".to_string()),
            last_report_ok: Some(true),
            last_error: None,
            next_report_utc: Some("2026-12-07T06:00:00Z".to_string()),
        };
        write_status_record(&config_path, &record).unwrap();
        assert_eq!(read_status_record(&config_path).unwrap(), record);
        assert!(!directory.path().join("service-status.json.tmp").exists());
    }

    #[test]
    fn install_defaults_are_explicit() {
        let ServiceCommand::Install(options) =
            parse_service_args(&["install".to_string()]).unwrap()
        else {
            panic!("expected install");
        };
        assert_eq!(options.config_path, PathBuf::from(DEFAULT_SERVICE_CONFIG));
        assert_eq!(options.report_config, None);
        assert_eq!(options.interval_minutes, None);
        assert_eq!(options.report_on_start, None);
    }

    #[test]
    fn install_flags_override_individual_values() {
        let ServiceCommand::Install(options) = parse_service_args(&[
            "install".to_string(),
            "--config".to_string(),
            "custom.json".to_string(),
            "--report-config".to_string(),
            "report.json".to_string(),
            "--interval-minutes".to_string(),
            "60".to_string(),
            "--no-report-on-start".to_string(),
        ])
        .unwrap() else {
            panic!("expected install");
        };
        assert_eq!(options.config_path, PathBuf::from("custom.json"));
        assert_eq!(options.report_config, Some(PathBuf::from("report.json")));
        assert_eq!(options.interval_minutes, Some(60));
        assert_eq!(options.report_on_start, Some(false));
    }

    #[test]
    fn install_rejects_bad_intervals_and_unknown_flags() {
        for args in [
            vec!["install", "--interval-minutes", "nope"],
            vec!["install", "--interval-minutes", "10081"],
            vec!["install", "--interval-minutes"],
            vec!["install", "--bogus"],
        ] {
            let args = args.into_iter().map(str::to_string).collect::<Vec<_>>();
            assert!(parse_service_args(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn lifecycle_commands_reject_extra_arguments() {
        for command in ["uninstall", "start", "stop", "restart"] {
            assert!(parse_service_args(&[command.to_string()]).is_ok());
            assert!(parse_service_args(&[command.to_string(), "extra".to_string()]).is_err());
        }
        assert!(parse_service_args(&[]).is_err());
        assert!(parse_service_args(&["bogus".to_string()]).is_err());
    }

    #[test]
    fn status_and_run_accept_their_optional_paths() {
        assert_eq!(
            parse_service_args(&["status".to_string()]).unwrap(),
            ServiceCommand::Status {
                config_path: PathBuf::from(DEFAULT_SERVICE_CONFIG)
            }
        );
        assert_eq!(
            parse_service_args(&[
                "status".to_string(),
                "--config".to_string(),
                "custom.json".to_string()
            ])
            .unwrap(),
            ServiceCommand::Status {
                config_path: PathBuf::from("custom.json")
            }
        );
        assert!(parse_service_args(&["status".to_string(), "custom.json".to_string()]).is_err());
        assert_eq!(
            parse_service_args(&["run".to_string()]).unwrap(),
            ServiceCommand::Run {
                config_path: PathBuf::from(DEFAULT_SERVICE_CONFIG)
            }
        );
        assert_eq!(
            parse_service_args(&["run".to_string(), "custom.json".to_string()]).unwrap(),
            ServiceCommand::Run {
                config_path: PathBuf::from("custom.json")
            }
        );
        assert!(
            parse_service_args(&["run".to_string(), "a".to_string(), "b".to_string()]).is_err()
        );
        assert!(parse_service_args(&["run".to_string(), "--config".to_string()]).is_err());
    }

    #[test]
    fn reinstall_preserves_values_it_does_not_override() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("service.json");
        let existing = ServiceConfig {
            report_config: PathBuf::from("existing.json"),
            report_on_start: false,
            report_interval_minutes: 60,
        };
        write_config(&config_path, &existing).unwrap();

        let (_, config) = resolve_install_config(&ServiceInstallOptions {
            config_path: config_path.clone(),
            report_config: None,
            interval_minutes: Some(120),
            report_on_start: None,
        })
        .unwrap();

        assert_eq!(config.report_config, PathBuf::from("existing.json"));
        assert!(!config.report_on_start);
        assert_eq!(config.report_interval_minutes, 120);
    }

    #[test]
    fn service_mode_refuses_installation_verification() {
        let mut config = ReporterConfig {
            server_url: "http://server:8080".to_string(),
            client_id: None,
            export_package: false,
            image_revision: None,
            installation_verification: true,
        };
        assert!(validate_reporting_contract(&config).is_err());
        config.installation_verification = false;
        assert!(validate_reporting_contract(&config).is_ok());
    }
}
