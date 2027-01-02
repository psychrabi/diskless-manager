//! Command dispatch for the console `diskless-windows-servicer` executable.
//!
//! Every verb keeps its historical contract: JSON on stdout, human diagnostics
//! on stderr, and a non-zero exit code on failure.

use anyhow::Context;
use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::service_config::{self, ServiceCommand};
use crate::windows_image_preparation::{
    WindowsImagePreparationRequest, WindowsImagePreparationResult, WindowsImagePreparer,
};
use crate::{
    capabilities, is_elevated, read_request, report_output_error, write_json,
    DEFAULT_REPORT_CONFIG, HELPER_VERSION, PROTOCOL_VERSION,
};

/// Single source for command help so the two error paths and `help` cannot
/// drift apart.
const USAGE: &str = "\
usage: diskless-windows-servicer <command> [args]

commands:
  capabilities                       print the capability JSON
  version                            print the helper version JSON
  prepare | merge-nic-drivers        service an offline Windows image (JSON on stdin, or: merge-nic-drivers <image> <drivers.zip|dir> [--index N] [--commit] [--updates manifest.json])
  prepare-volume | adapt-volume      service a job-owned volume (JSON on stdin)
  check-volume | check-volume-local  volume safety checks (JSON on stdin)
  list-boot-nics                     list local network adapters as JSON
  prepare-client                     prepare this client (JSON on stdin)
  report-client [config] [--retry]   upload the session-bound client report
  check-boot-nic [config]            report the running boot NIC's network boot flag
  collect-nic <config>               collect and upload all local NIC packages
  export-nic <dest.zip>              export NIC packages and boot binding metadata
  collect-drivers <dest>             export every third-party driver package
  install-nic-drivers <root>         install the INF packages under <root>
  report-service [config]            run the one-shot boot reporter service
  service install [--config <path>] [--report-config <path>] [--interval-minutes N] [--no-report-on-start]
                                     register the persistent DisklessManagerAgent service
  service uninstall                  remove the persistent agent service
  service start|stop|restart         control the persistent agent service
  service status [--config <path>]   print service state and the last report result
  service run [config]               host the service (started by the service control manager)
  winpe-boot-nic                     print the firmware iBFT boot NIC MAC as JSON
  winpe-inventory <host:port file>  report the routed NIC to the enrollment listener
  winpe-network-diagnostics <host:port file> <run ID file>
                                     measure the link to the enrollment server

Run without arguments on a Windows client to open the worker GUI.";

#[derive(Debug, Serialize)]
struct WindowsServicerResponse {
    protocol_version: u32,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<WindowsImagePreparationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Run one command and return the process exit code. The console binary and
/// tests share this entry point; nothing here calls `process::exit`.
pub fn run() -> i32 {
    match std::env::args().nth(1).as_deref() {
        Some(command @ ("list-boot-nics" | "prepare-client")) => {
            let result = (|| -> anyhow::Result<serde_json::Value> {
                anyhow::ensure!(
                    std::env::args().len() == 2,
                    "{command} accepts no arguments; prepare-client reads JSON from stdin"
                );
                if command == "list-boot-nics" {
                    Ok(serde_json::to_value(
                        crate::windows_local_boot::list_adapters()?,
                    )?)
                } else {
                    let request = serde_json::from_slice(&read_request()?)?;
                    Ok(serde_json::to_value(crate::windows_local_boot::prepare(
                        &request,
                    )?)?)
                }
            })();
            let (code, response) = match result {
                Ok(result) => (0, serde_json::json!({"ok": true, "result": result})),
                Err(error) => (
                    1,
                    serde_json::json!({"ok": false, "error": format!("{error:#}")}),
                ),
            };
            write_json(&response)
                .map(|_| code)
                .unwrap_or_else(report_output_error)
        }
        Some("capabilities") => write_json(&capabilities())
            .map(|_| 0)
            .unwrap_or_else(report_output_error),
        Some("version") => write_json(&serde_json::json!({
            "ok": true,
            "version": HELPER_VERSION,
            "build_date": crate::build_date(),
        }))
        .map(|_| 0)
        .unwrap_or_else(report_output_error),
        Some("help" | "--help" | "-h") => {
            println!("{USAGE}");
            0
        }
        Some(
            command @ ("prepare-updated-wim"
            | "prepare"
            | "merge-nic-drivers"
            | "prepare-volume"
            | "adapt-volume"),
        ) => {
            let extra_args: Vec<String> = std::env::args().skip(2).collect();
            match run_prepare(command, &extra_args) {
                Ok(result) => write_json(&WindowsServicerResponse {
                    protocol_version: PROTOCOL_VERSION,
                    ok: true,
                    result: Some(result),
                    error: None,
                })
                .map(|_| 0)
                .unwrap_or_else(report_output_error),
                Err(error) => {
                    let _ = write_json(&WindowsServicerResponse {
                        protocol_version: PROTOCOL_VERSION,
                        ok: false,
                        result: None,
                        error: Some(format!("{error:#}")),
                    });
                    1
                }
            }
        }
        Some(command @ ("check-volume" | "check-volume-local")) => {
            let result =
                (|| -> anyhow::Result<crate::windows_volume_safety::WindowsVolumeSafetyResult> {
                    anyhow::ensure!(
                        cfg!(windows) && is_elevated(),
                        "volume safety requires an elevated Windows worker"
                    );
                    #[cfg(windows)]
                    crate::windows_backup_privilege::enable()?;
                    let payload = read_request()?;
                    if command == "check-volume" {
                        let connection: crate::windows_iscsi_servicing::WindowsIscsiConnection =
                            serde_json::from_slice(&payload)?;
                        crate::windows_iscsi_servicing::check_volume(&connection)
                    } else {
                        #[derive(serde::Deserialize)]
                        struct Local {
                            image_path: std::path::PathBuf,
                        }
                        let request: Local = serde_json::from_slice(&payload)?;
                        crate::windows_volume_safety::check_offline_volume(&request.image_path)
                    }
                })();
            let response = match result {
                Ok(result) => {
                    serde_json::json!({"protocol_version": PROTOCOL_VERSION, "ok": true, "result": result})
                }
                Err(error) => {
                    serde_json::json!({"protocol_version": PROTOCOL_VERSION, "ok": false, "error": format!("{error:#}")})
                }
            };
            let code = if response["ok"] == true { 0 } else { 1 };
            write_json(&response)
                .map(|_| code)
                .unwrap_or_else(report_output_error)
        }
        Some(command @ ("gpt-capture" | "gpt-restore")) => {
            let response = match run_gpt(command) {
                Ok(identity) => serde_json::json!({"ok": true, "result": identity}),
                Err(error) => serde_json::json!({"ok": false, "error": format!("{error:#}")}),
            };
            let code = if response["ok"] == true { 0 } else { 1 };
            write_json(&response)
                .map(|_| code)
                .unwrap_or_else(report_output_error)
        }
        Some(command @ ("report-client" | "check-boot-nic")) => {
            let args = std::env::args().skip(2).collect::<Vec<_>>();
            let run = if command == "check-boot-nic" {
                match args.as_slice() {
                    [] => crate::windows_client_report::run_boot_nic_check(std::path::Path::new(
                        DEFAULT_REPORT_CONFIG,
                    )),
                    [config] => crate::windows_client_report::run_boot_nic_check(
                        std::path::Path::new(config),
                    ),
                    _ => Err(anyhow::anyhow!(
                        "check-boot-nic accepts at most one config path"
                    )),
                }
            } else {
                parse_report_client_args(&args).and_then(|(config, retry)| {
                    let path = std::path::Path::new(&config);
                    if retry {
                        crate::windows_client_report::run_report_client_with_retry(
                            path,
                            crate::windows_client_report::REPORT_ATTEMPTS,
                            crate::windows_client_report::REPORT_RETRY_DELAY,
                        )
                    } else {
                        crate::windows_client_report::run_report_client(path)
                    }
                })
            };
            match run {
                Ok(()) => write_json(&serde_json::json!({"ok": true}))
                    .map(|_| 0)
                    .unwrap_or_else(report_output_error),
                Err(error) => {
                    let _ = write_json(&serde_json::json!({
                        "ok": false,
                        "error": format!("{error:#}"),
                    }));
                    1
                }
            }
        }
        Some("export-nic") => {
            let args: Vec<_> = std::env::args_os().skip(2).collect();
            let result = match args.as_slice() {
                [destination] => crate::windows_client_report::export_nic_bundle(
                    std::path::Path::new(destination),
                ),
                _ => Err(anyhow::anyhow!(
                    "export-nic requires one destination ZIP path"
                )),
            };
            match result {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("NIC export failed: {error:#}");
                    1
                }
            }
        }
        Some("collect-nic") => {
            let config = std::env::args()
                .nth(2)
                .unwrap_or_else(|| DEFAULT_REPORT_CONFIG.to_string());
            match crate::windows_client_report::run_collect_nic(std::path::Path::new(&config)) {
                Ok(()) => write_json(&serde_json::json!({"ok": true, "operation": "collect-nic"}))
                    .map(|_| 0)
                    .unwrap_or_else(report_output_error),
                Err(error) => {
                    let _ = write_json(
                        &serde_json::json!({"ok": false, "error": format!("{error:#}")}),
                    );
                    1
                }
            }
        }
        Some("install-nic-drivers") => {
            let root = std::env::args()
                .nth(2)
                .unwrap_or_else(|| r"C:\ProgramData\Diskless Manager\Drivers".to_string());
            match crate::windows_client_report::install_nic_drivers(std::path::Path::new(&root)) {
                Ok(result) => write_json(&serde_json::json!({
                    "ok": true,
                    "operation": "install-nic-drivers",
                    "inf_count": result.inf_count,
                    "installed": result.installed_count(),
                    "no_matching_device": result.no_matching_device_count(),
                    "reboot_required": result.reboot_required(),
                    "packages": result.packages,
                }))
                .map(|_| 0)
                .unwrap_or_else(report_output_error),
                Err(error) => {
                    let _ = write_json(
                        &serde_json::json!({"ok": false, "error": format!("{error:#}")}),
                    );
                    1
                }
            }
        }
        #[cfg(windows)]
        Some("winpe-boot-nic") => {
            let result = (|| -> anyhow::Result<serde_json::Value> {
                anyhow::ensure!(
                    std::env::args().len() == 2,
                    "winpe-boot-nic accepts no arguments"
                );
                Ok(serde_json::json!({
                    "ok": true,
                    "boot_mac": crate::winpe_boot_nic::read_ibft_boot_mac()?,
                }))
            })();
            let (code, response) = match result {
                Ok(result) => (0, result),
                Err(error) => (
                    1,
                    serde_json::json!({"ok": false, "error": format!("{error:#}")}),
                ),
            };
            write_json(&response)
                .map(|_| code)
                .unwrap_or_else(report_output_error)
        }
        #[cfg(windows)]
        Some("winpe-inventory") => match crate::winpe_inventory::run() {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("WinPE inventory failed: {error:#}");
                1
            }
        },
        #[cfg(windows)]
        Some("winpe-network-diagnostics") => {
            match crate::winpe_inventory::run_network_diagnostics() {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("WinPE network diagnostics failed: {error:#}");
                    1
                }
            }
        }
        Some("report-service") => {
            let args = std::env::args().skip(2).collect::<Vec<_>>();
            match parse_report_service_config(&args).and_then(start_report_service) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("report service failed: {error:#}");
                    1
                }
            }
        }
        // Started by Windows; it then starts `screen` on the visible desktop.
        #[cfg(windows)]
        Some(command @ ("screen-service" | "screen")) => {
            let args = std::env::args().skip(2).collect::<Vec<_>>();
            let result = match (command, args.as_slice()) {
                ("screen-service", [config, target]) => {
                    crate::windows_screen_service::run(config.into(), target.clone())
                }
                ("screen", [allowed, port]) => allowed
                    .parse()
                    .context("invalid address")
                    .and_then(|allowed| Ok((allowed, port.parse().context("invalid port")?)))
                    .and_then(|(allowed, port)| crate::screen::run(allowed, port)),
                _ => Err(anyhow::anyhow!("{command} takes two arguments")),
            };
            match result {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("{command} failed: {error:#}");
                    1
                }
            }
        }
        Some("service") => {
            let args = std::env::args().skip(2).collect::<Vec<_>>();
            match run_service_command(&args) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("service command failed: {error:#}");
                    1
                }
            }
        }
        Some("collect-drivers") => {
            let dest = std::env::args()
                .nth(2)
                .unwrap_or_else(|| r"C:\ProgramData\Diskless Manager\Drivers".to_string());
            match crate::windows_client_report::collect_all_drivers(std::path::Path::new(&dest)) {
                Ok(count) => write_json(&serde_json::json!({
                    "ok": true,
                    "operation": "collect-drivers",
                    "destination": dest,
                    "package_count": count,
                }))
                .map(|_| 0)
                .unwrap_or_else(report_output_error),
                Err(error) => {
                    let _ = write_json(
                        &serde_json::json!({"ok": false, "error": format!("{error:#}")}),
                    );
                    1
                }
            }
        }
        Some(other) => {
            eprintln!("unknown command: {other}");
            eprintln!("{USAGE}");
            2
        }
        None if cfg!(all(windows, any(feature = "gui", feature = "winpe"))) => {
            #[cfg(all(windows, any(feature = "gui", feature = "winpe")))]
            {
                #[cfg(feature = "winpe")]
                if open_desktop_window() {
                    return 0;
                }
                crate::gui::run().map(|_| 0).unwrap_or_else(|error| {
                    eprintln!("GUI failed: {error:#}");
                    1
                })
            }
            #[cfg(not(all(windows, any(feature = "gui", feature = "winpe"))))]
            unreachable!();
        }
        None => {
            eprintln!("{USAGE}");
            2
        }
    }
}

/// The WinPE build only has the WinPE dialog. In installed Windows, open the
/// desktop window installed beside this executable instead.
#[cfg(all(windows, feature = "winpe"))]
fn open_desktop_window() -> bool {
    // WinPE always runs from drive X.
    if std::env::var("SystemDrive").is_ok_and(|drive| drive.eq_ignore_ascii_case("X:")) {
        return false;
    }
    std::env::current_exe().is_ok_and(|executable| {
        let gui = executable.with_file_name("diskless-windows-servicer-gui.exe");
        gui.is_file() && std::process::Command::new(gui).spawn().is_ok()
    })
}

fn run_service_command(args: &[String]) -> anyhow::Result<()> {
    match service_config::parse_service_args(args)? {
        ServiceCommand::Install(options) => install_service(&options),
        ServiceCommand::Uninstall => {
            crate::windows_agent_service::uninstall()?;
            println!("Removed the DisklessManagerAgent service. Configuration and logs were kept.");
            Ok(())
        }
        ServiceCommand::Start => {
            crate::windows_agent_service::start()?;
            println!("The DisklessManagerAgent service is running.");
            Ok(())
        }
        ServiceCommand::Stop => {
            crate::windows_agent_service::stop()?;
            println!("The DisklessManagerAgent service is stopped.");
            Ok(())
        }
        ServiceCommand::Restart => {
            crate::windows_agent_service::restart()?;
            println!("The DisklessManagerAgent service restarted.");
            Ok(())
        }
        ServiceCommand::Status { config_path } => {
            let config_path = absolute_path(&config_path)?;
            let status = crate::windows_agent_service::status(&config_path)?;
            write_json(&serde_json::json!({"ok": true, "result": status}))
                .map_err(anyhow::Error::from)
        }
        ServiceCommand::Run { config_path } => {
            let config_path = absolute_path(&config_path)?;
            crate::windows_agent_service::run(&config_path)
        }
    }
}

fn install_service(options: &service_config::ServiceInstallOptions) -> anyhow::Result<()> {
    let (config_path, mut config) = service_config::resolve_install_config(options)?;
    // The service starts with a system working directory, so every registered
    // path must be absolute.
    let config_path = absolute_path(&config_path)?;
    config.report_config = absolute_path(&config.report_config)?;

    let reporter = crate::windows_client_report::ReporterConfig::load(&config.report_config)
        .with_context(|| {
            format!(
                "client report configuration {} is not usable",
                config.report_config.display()
            )
        })?;
    service_config::validate_reporting_contract(&reporter)?;

    service_config::write_config(&config_path, &config)?;
    crate::windows_agent_service::install(&config_path)?;

    println!("Installed the DisklessManagerAgent service (delayed automatic start, LocalSystem).");
    println!("  Service configuration: {}", config_path.display());
    println!(
        "  Client report configuration: {}",
        config.report_config.display()
    );
    println!(
        "  Report at service start: {}",
        if config.report_on_start { "yes" } else { "no" }
    );
    println!(
        "  Report interval: {}",
        if config.report_interval_minutes == 0 {
            "disabled (no periodic reports)".to_string()
        } else {
            format!("{} minutes", config.report_interval_minutes)
        }
    );
    println!("Start it with: diskless-windows-servicer.exe service start");
    Ok(())
}

fn absolute_path(path: &Path) -> anyhow::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .context("failed to resolve the current directory")?
            .join(path))
    }
}

fn parse_report_service_config(args: &[String]) -> anyhow::Result<std::path::PathBuf> {
    anyhow::ensure!(
        args.len() <= 1,
        "report-service accepts at most one config path"
    );
    Ok(args
        .first()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(DEFAULT_REPORT_CONFIG)))
}

fn parse_report_client_args(args: &[String]) -> anyhow::Result<(std::path::PathBuf, bool)> {
    let mut config: Option<std::path::PathBuf> = None;
    let mut retry = false;
    for arg in args {
        match arg.as_str() {
            "--retry" if !retry => retry = true,
            value if config.is_none() && !value.starts_with("--") => {
                config = Some(std::path::PathBuf::from(value));
            }
            _ => anyhow::bail!("report-client accepts [config-path] [--retry]"),
        }
    }
    Ok((
        config.unwrap_or_else(|| std::path::PathBuf::from(DEFAULT_REPORT_CONFIG)),
        retry,
    ))
}

fn start_report_service(config_path: std::path::PathBuf) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        crate::windows_report_service::run(config_path)
    }
    #[cfg(not(windows))]
    {
        let _ = config_path;
        anyhow::bail!("report-service requires Windows")
    }
}

fn run_gpt(command: &str) -> anyhow::Result<crate::windows_gpt_identity::GptIdentity> {
    anyhow::ensure!(
        cfg!(windows) && is_elevated(),
        "GPT servicing requires an elevated Windows worker"
    );
    #[derive(serde::Deserialize)]
    struct Request {
        disk_number: u32,
        size_bytes: u64,
        sector_size: u64,
        #[serde(default)]
        identity: Option<crate::windows_gpt_identity::GptIdentity>,
    }
    let request: Request = serde_json::from_slice(&read_request()?)?;
    anyhow::ensure!(request.disk_number <= 65535, "invalid physical disk number");
    let mut disk = std::fs::OpenOptions::new()
        .read(true)
        .write(command == "gpt-restore")
        .open(format!(r"\\.\PhysicalDrive{}", request.disk_number))?;
    if command == "gpt-restore" {
        let saved = request
            .identity
            .ok_or_else(|| anyhow::anyhow!("saved GPT identity is required"))?;
        anyhow::ensure!(
            saved.size_bytes == request.size_bytes && saved.sector_size == request.sector_size,
            "GPT geometry does not match saved identity"
        );
        crate::windows_gpt_identity::restore(&mut disk, &saved)?;
        disk.sync_all()?;
    }
    crate::windows_gpt_identity::capture(&mut disk, request.size_bytes, request.sector_size)
}

fn run_prepare(
    command: &str,
    extra_args: &[String],
) -> anyhow::Result<WindowsImagePreparationResult> {
    let (extra_args, manifest) = match extra_args {
        [args @ .., flag, path] if flag == "--updates" => {
            anyhow::ensure!(
                matches!(command, "prepare" | "merge-nic-drivers") && !args.is_empty(),
                "updates require a local offline WIM and driver directory"
            );
            (args, Some(std::path::Path::new(path)))
        }
        _ => (extra_args, None),
    };
    let request = if !extra_args.is_empty() {
        parse_prepare_args(command, extra_args)?
    } else {
        let payload = read_request()?;
        serde_json::from_slice(&payload).map_err(|error| {
            anyhow::anyhow!("invalid WindowsImagePreparationRequest JSON: {error}")
        })?
    };

    anyhow::ensure!(
        (command == "prepare-updated-wim") == request.updates.is_some(),
        "use the dedicated WIM update command with an update plan"
    );
    #[cfg(windows)]
    crate::windows_backup_privilege::enable()?;
    let preparer = WindowsImagePreparer::new()?;
    if manifest.is_some() {
        anyhow::ensure!(
            request.image_path.is_file()
                && request
                    .image_path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("wim")),
            "updates require an offline WIM file"
        );
        return preparer.prepare_with_updates(request, manifest);
    }
    if matches!(command, "prepare-volume" | "adapt-volume") {
        preparer.prepare_volume(request, command == "adapt-volume")
    } else if command == "merge-nic-drivers" && request.image_path.is_dir() {
        preparer.prepare_volume(request, false)
    } else {
        preparer.prepare(request)
    }
}

fn parse_prepare_args(
    command: &str,
    args: &[String],
) -> anyhow::Result<WindowsImagePreparationRequest> {
    let mut image_path: Option<std::path::PathBuf> = None;
    let mut driver_root: Option<std::path::PathBuf> = None;
    let mut image_index: u32 = 1;
    let mut commit = false;
    let mut recursive = true;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--index" => {
                i += 1;
                image_index = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("--index requires a value"))?
                    .parse()
                    .map_err(|_| anyhow::anyhow!("--index must be a positive integer"))?;
            }
            "--commit" => commit = true,
            "--no-recursive" => recursive = false,
            "--recursive" => recursive = true,
            value if !value.starts_with("--") && image_path.is_none() => {
                image_path = Some(std::path::PathBuf::from(value));
            }
            value if !value.starts_with("--") && driver_root.is_none() => {
                driver_root = Some(std::path::PathBuf::from(value));
            }
            other => anyhow::bail!("unknown {command} argument: {other}"),
        }
        i += 1;
    }
    let image_path = image_path
        .ok_or_else(|| anyhow::anyhow!("{command} requires <image-path> <driver-root>"))?;
    let driver_root = driver_root
        .ok_or_else(|| anyhow::anyhow!("{command} requires <image-path> <driver-root>"))?;
    Ok(WindowsImagePreparationRequest {
        updates: None,
        image_path,
        driver_root,
        mount_root: None,
        image_index,
        recursive,
        commit,
        boot_arm: Default::default(),
        iscsi: None,
        reporter: None,
        driver_install_strategy: Default::default(),
        prefer_installed_boot_drivers: false,
        personalization: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_service_accepts_zero_or_one_config_path() {
        assert_eq!(
            parse_report_service_config(&[]).unwrap(),
            std::path::PathBuf::from(DEFAULT_REPORT_CONFIG)
        );
        assert_eq!(
            parse_report_service_config(&["custom.json".to_string()]).unwrap(),
            std::path::PathBuf::from("custom.json")
        );
    }

    #[test]
    fn report_service_rejects_extra_arguments() {
        assert!(parse_report_service_config(&["a".into(), "b".into()]).is_err());
    }

    #[test]
    fn report_client_accepts_optional_config_and_retry_flag() {
        assert_eq!(
            parse_report_client_args(&[]).unwrap(),
            (std::path::PathBuf::from(DEFAULT_REPORT_CONFIG), false)
        );
        assert_eq!(
            parse_report_client_args(&["custom.json".to_string()]).unwrap(),
            (std::path::PathBuf::from("custom.json"), false)
        );
        assert_eq!(
            parse_report_client_args(&["--retry".to_string()]).unwrap(),
            (std::path::PathBuf::from(DEFAULT_REPORT_CONFIG), true)
        );
        assert_eq!(
            parse_report_client_args(&["a".into(), "--retry".into()]).unwrap(),
            (std::path::PathBuf::from("a"), true)
        );
        assert_eq!(
            parse_report_client_args(&["--retry".into(), "a".into()]).unwrap(),
            (std::path::PathBuf::from("a"), true)
        );
        assert!(parse_report_client_args(&["a".into(), "b".into()]).is_err());
        assert!(parse_report_client_args(&["--rety".into()]).is_err());
    }

    #[test]
    fn merge_nic_drivers_cli_args_build_request() {
        let request = parse_prepare_args(
            "merge-nic-drivers",
            &[
                "image.wim".to_string(),
                "drivers.zip".to_string(),
                "--index".to_string(),
                "2".to_string(),
                "--commit".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(request.image_path, std::path::PathBuf::from("image.wim"));
        assert_eq!(request.driver_root, std::path::PathBuf::from("drivers.zip"));
        assert_eq!(request.image_index, 2);
        assert!(request.commit);
        assert!(request.recursive);
    }

    #[test]
    fn merge_nic_drivers_cli_args_require_paths() {
        assert!(parse_prepare_args("merge-nic-drivers", &["image.wim".into()]).is_err());
        assert!(parse_prepare_args(
            "merge-nic-drivers",
            &["image.wim".into(), "drivers".into(), "--bad".into()]
        )
        .is_err());
    }

    #[test]
    fn usage_documents_the_agent_service_and_keeps_the_old_verbs() {
        assert!(USAGE.contains("service install"));
        assert!(USAGE.contains("service status"));
        assert!(USAGE.contains("report-service"));
        assert!(USAGE.contains("winpe-boot-nic"));
        assert!(USAGE.contains("Run without arguments"));
    }
}
