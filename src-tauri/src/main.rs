// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use log::error;

/// File + stdout logging for both `tracing` and `log` records (the latter
/// via LogTracer, replacing the removed Tauri log plugin).
fn init_logging() {
    let log_path = app_lib::log_file_path();
    let parent = log_path.parent().unwrap_or(std::path::Path::new("."));
    let file_appender = tracing_appender::rolling::daily(parent, "diskless-manager.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    tracing_subscriber::fmt()
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .init();
    // Leak the guard so the background writer lives for the process lifetime.
    Box::leak(Box::new(guard));
    let _ = tracing_log::LogTracer::init();
}

#[tokio::main]
async fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("proxy-dhcp" | "pxe-loaders" | "pxe-cache") => {
            if let Err(error) = pxe_admin().await {
                eprintln!("{error:#}");
                std::process::exit(1);
            }
            return;
        }
        Some("authorize") => {
            if std::env::args().len() != 2 {
                eprintln!("Usage: diskless-manager authorize (run as the server account)");
                std::process::exit(2);
            }
            if let Err(error) = app_lib::authorize_from_terminal() {
                eprintln!("{error}");
                std::process::exit(1);
            }
            return;
        }
        // Privileged LIO transaction protocol (JSON on stdin/stdout).
        // Invoked by the running application through sudo, never by users.
        Some("internal-iscsi") => {
            if let Err(error) = app_lib::infrastructure::iscsi::configfs::run_command() {
                eprintln!("{error:#}");
                std::process::exit(1);
            }
            return;
        }
        Some("internal-linux-image") => {
            let arguments = std::env::args().skip(2).collect::<Vec<_>>();
            if let Err(error) =
                app_lib::infrastructure::linux_image_builder::run_internal_command(&arguments)
            {
                eprintln!("{error:#}");
                std::process::exit(1);
            }
            return;
        }
        Some("internal-linux-image-worker") => {
            let arguments = std::env::args().skip(2).collect::<Vec<_>>();
            if let Err(error) =
                app_lib::infrastructure::linux_image_builder::run_worker_command(&arguments)
            {
                eprintln!("{error:#}");
                std::process::exit(1);
            }
            return;
        }
        Some(other) => {
            eprintln!("unknown command: {other}");
            std::process::exit(2);
        }
        None => {}
    }

    init_logging();
    if let Err(error) = app_lib::run().await {
        // The GUI logger may not have initialized when startup fails.
        eprintln!("Application startup failed: {error:#}");
        error!("Application startup failed: {error:#}");
        std::process::exit(1);
    }
}

async fn pxe_admin() -> anyhow::Result<()> {
    use app_lib::{core::config::Settings, infrastructure::pxe::assets};
    let args: Vec<_> = std::env::args().skip(1).collect();
    anyhow::ensure!(args.len() == if args[0] == "pxe-cache" {3} else {2}, "usage: diskless-manager proxy-dhcp|pxe-loaders <config.toml> or pxe-cache <config.toml> <distribution-id>");
    let path = std::path::Path::new(&args[1]);
    anyhow::ensure!(path.is_file(), "expected an existing configuration file");
    let settings = Settings::load(path)?;
    match args[0].as_str() {
        "proxy-dhcp" => print!("{}", app_lib::proxy_dhcp(&settings)?),
        "pxe-loaders" => assets::install_loaders(settings.tftp.root_dir.into()).await?,
        _ => assets::cache_distribution(settings.http.root_dir.into(), &args[2]).await?,
    }
    Ok(())
}
