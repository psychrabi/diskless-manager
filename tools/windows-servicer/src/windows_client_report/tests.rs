use super::*;

#[test]
fn verification_resends_post_body_after_redirect() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/verify", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for (path, response) in [
            ("/verify", "HTTP/1.1 307 Temporary Redirect\r\nLocation: /verified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
            ("/verified", "HTTP/1.1 200 OK\r\nContent-Length: 21\r\nConnection: close\r\n\r\n{\"status\":\"verified\"}"),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut input = BufReader::new(&mut stream);
            let mut request_line = String::new();
            input.read_line(&mut request_line).unwrap();
            assert_eq!(request_line, format!("POST {path} HTTP/1.1\r\n"));
            loop {
                let mut header = String::new();
                input.read_line(&mut header).unwrap();
                assert!(!header.is_empty());
                if header == "\r\n" { break; }
            }
            let mut body = [0; 2];
            input.read_exact(&mut body).unwrap();
            assert_eq!(&body, b"{}");
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(b"{}").unwrap();
    let (status, body) =
        report_http(&endpoint, Some(("application/json", file.path())), true).unwrap();
    assert!(verification_response(status, &body).unwrap());
    server.join().unwrap();
}

#[test]
fn report_upload_requires_http_success() {
    assert!(ensure_report_accepted(201).is_ok());
    assert!(ensure_report_accepted(302).is_err());
    assert!(ensure_report_accepted(403).is_err());
}

#[test]
fn client_inventory_resolves_the_nic_from_its_selected_iscsi_session() {
    let script = include_str!("../../assets/report-inventory.ps1");
    assert!(script.contains("Get-IscsiConnection -IscsiSession $targetSessions[0]"));
    // The boot session is chosen by following the Windows system disk, not by
    // assuming the client has exactly one connected iSCSI target.
    assert!(script.contains("Get-Partition -DriveLetter $env:SystemDrive"));
    assert!(script.contains("$_.Number -eq $systemDisk[0].Number"));
    assert!(!script.contains("Expected one connected iSCSI target IQN"));
}

#[test]
fn verification_response_shuts_down_only_after_publication() {
    assert!(verification_response(200, r#"{"status":"verified"}"#).unwrap());
    assert!(!verification_response(204, "").unwrap());
    assert!(verification_response(200, r#"{"status":"pending"}"#).is_err());
    assert!(verification_response(503, "").is_err());
}

#[test]
fn adapter_and_pnp_inventory_parse_single_and_multiple() {
    let single = r#"{"Name":"Ethernet","MacAddress":"02-00-00-00-00-01","InterfaceDescription":"Intel NIC","Status":"Up","ServiceName":"e1dexpress","PnPDeviceID":"PCI\\VEN_8086&DEV_15F3","HardwareIds":["PCI\\VEN_8086&DEV_15F3","PCI\\VEN_8086"],"PublishedInf":"oem10.inf","TargetIqn":"iqn.2026-01.example:client-1"}"#;
    assert_eq!(parse_net_adapters(single).unwrap().len(), 1);
    let array = format!("[{single},{single}]");
    assert_eq!(parse_net_adapters(&array).unwrap().len(), 2);
    assert!(parse_net_adapters("").unwrap().is_empty());
    let adapter = parse_net_adapters(single).unwrap().remove(0);
    assert_eq!(
        adapter.hardware_ids,
        ["PCI\\VEN_8086&DEV_15F3", "PCI\\VEN_8086"]
    );
    assert_eq!(adapter.published_inf, "oem10.inf");
    assert!(adapter.boot_nic_driver.is_none());
    let mut measured: serde_json::Value = serde_json::from_str(single).unwrap();
    measured["BootNicDriver"] = serde_json::json!({"service":"e1dexpress","flags":0});
    let adapter = parse_net_adapters(&measured.to_string()).unwrap().remove(0);
    assert!(!adapter.boot_nic_driver.unwrap().network_boot_enabled());
}

#[test]
fn only_published_oem_inf_names_are_exportable() {
    assert!(is_exportable_published_inf("oem10.inf"));
    assert!(is_exportable_published_inf("OEM10.INF"));
    assert!(!is_exportable_published_inf("nete1.inf"));
    assert!(!is_exportable_published_inf(""));
    assert!(!is_exportable_published_inf("oem.inf"));
}

#[test]
fn pnputil_install_exit_codes_map_to_outcomes() {
    assert_eq!(
        pnputil_install_outcome(0).unwrap(),
        NicDriverInstallOutcome::Installed
    );
    assert_eq!(
        pnputil_install_outcome(3010).unwrap(),
        NicDriverInstallOutcome::InstalledRebootRequired
    );
    assert_eq!(
        pnputil_install_outcome(259).unwrap(),
        NicDriverInstallOutcome::NoMatchingDevice
    );
    assert!(pnputil_install_outcome(1).is_err());
}

#[test]
fn install_result_counts_and_reboot_flag_aggregate_the_packages() {
    let summary = NicDriverInstallResult {
        inf_count: 3,
        packages: vec![
            NicDriverPackageResult {
                inf: "a.inf".to_string(),
                outcome: NicDriverInstallOutcome::Installed,
            },
            NicDriverPackageResult {
                inf: "b.inf".to_string(),
                outcome: NicDriverInstallOutcome::InstalledRebootRequired,
            },
            NicDriverPackageResult {
                inf: "c.inf".to_string(),
                outcome: NicDriverInstallOutcome::NoMatchingDevice,
            },
        ],
    };
    assert_eq!(summary.installed_count(), 2);
    assert_eq!(summary.no_matching_device_count(), 1);
    assert!(summary.reboot_required());
    assert_eq!(
        summary.packages[1].outcome.to_string(),
        "installed; reboot required"
    );
}

#[test]
fn collected_driver_directory_is_scanned_recursively() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("nested")).unwrap();
    std::fs::write(dir.path().join("one.inf"), b"[Version]").unwrap();
    std::fs::write(dir.path().join("nested/two.INF"), b"[Version]").unwrap();
    std::fs::write(dir.path().join("nested/ignored.txt"), b"not a driver").unwrap();
    let mut files = Vec::new();
    collect_inf_files(dir.path(), &mut files).unwrap();
    files.sort();
    assert_eq!(files.len(), 2);
    assert!(files.iter().all(|path| path
        .extension()
        .unwrap()
        .to_string_lossy()
        .eq_ignore_ascii_case("inf")));
}

#[test]
fn nic_install_preflight_excludes_other_device_classes() {
    let root = tempfile::tempdir().unwrap();
    let nic = root.path().join("nic.inf");
    std::fs::write(&nic, "[Version]\nSignature=\"$Windows NT$\"\nClass=Net\nClassGuid={4d36e972-e325-11ce-bfc1-08002be10318}\n").unwrap();
    std::fs::write(
        root.path().join("gpu.inf"),
        "[Version]\nSignature=\"$Windows NT$\"\nClass=Display\n",
    )
    .unwrap();
    assert_eq!(network_driver_infs(root.path()).unwrap(), vec![nic.clone()]);
    std::fs::remove_file(nic).unwrap();
    assert!(network_driver_infs(root.path()).is_err());
}

#[test]
fn nic_install_preflight_accepts_an_empty_driver_root() {
    let root = tempfile::tempdir().unwrap();
    assert!(network_driver_infs(root.path()).unwrap().is_empty());
}

#[test]
fn report_contract_round_trips_and_validates() {
    let report = ClientReport {
        target_iqn: "iqn.2026-01.example:client-1".into(),
        image_revision: Some("rev-9".into()),
        boot_nic_id: Some("PCI\\VEN_8086&DEV_15F3".into()),
        client_id: Some("client-1".into()),
        windows_version: "Windows 11 23H2".into(),
        architecture: "x64".into(),
        boot_nic_ids: vec!["PCI\\VEN_8086&DEV_15F3".into()],
        boot_nic_instance_id: Some(r"PCI\VEN_8086&DEV_15F3\3&11583659&0&FE".into()),
        boot_nic_driver: Some(BootNicDriverFlags {
            service: "e2fexpress".into(),
            flags: 4,
        }),
    };
    report.validate().unwrap();
    let json = serde_json::to_string(&report).unwrap();
    assert_eq!(serde_json::from_str::<ClientReport>(&json).unwrap(), report);
    let mut invalid = report.clone();
    invalid.boot_nic_ids.clear();
    assert!(invalid.validate().is_err());
}

#[test]
fn reporter_config_rejects_missing_identity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    std::fs::write(&path, r#"{"server_url":"","client_id":""}"#).unwrap();
    assert!(ReporterConfig::load(&path).is_err());
    std::fs::write(
        &path,
        r#"{"server_url":"http://192.0.2.1:8080/","client_id":"c1"}"#,
    )
    .unwrap();
    let config = ReporterConfig::load(&path).unwrap();
    assert_eq!(
        config.report_endpoint().unwrap(),
        "http://192.0.2.1:8080/api/pxe/network-drivers/reports"
    );
}

#[test]
fn common_image_config_can_omit_client_id_and_keeps_report_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    std::fs::write(
        &path,
        r#"{"server_url":"https://manager.example","image_revision":"rev-9"}"#,
    )
    .unwrap();
    let config = ReporterConfig::load(&path).unwrap();
    assert_eq!(config.client_id, None);
    assert_eq!(config.image_revision.as_deref(), Some("rev-9"));
}

#[test]
fn report_retry_count_is_bounded_and_stops_after_success() {
    let mut calls = 0;
    let result = retry_report(3, Duration::ZERO, || {
        calls += 1;
        if calls == 2 {
            Ok(())
        } else {
            bail!("iSCSI not ready")
        }
    });
    assert!(result.is_ok());
    assert_eq!(calls, 2);

    let mut calls = 0;
    assert!(retry_report(3, Duration::ZERO, || {
        calls += 1;
        bail!("still unavailable")
    })
    .is_err());
    assert_eq!(calls, 3);
}

#[test]
fn report_json_contains_live_target_iqn_and_optional_client_id() {
    let report = ClientReport {
        client_id: None,
        target_iqn: "iqn.2026-01.example:client-1".into(),
        windows_version: "Windows 11 23H2".into(),
        architecture: "x64".into(),
        boot_nic_ids: vec!["PCI\\VEN_8086&DEV_15F3".into()],
        boot_nic_instance_id: None,
        boot_nic_driver: None,
        image_revision: Some("rev-9".into()),
        boot_nic_id: Some("PCI\\VEN_8086&DEV_15F3".into()),
    };
    let json = serde_json::to_value(report).unwrap();
    assert_eq!(json["target_iqn"], "iqn.2026-01.example:client-1");
    assert!(json.get("client_id").is_none());
    assert_eq!(json["image_revision"], "rev-9");
    assert_eq!(json["boot_nic_id"], "PCI\\VEN_8086&DEV_15F3");
}

#[test]
fn reporter_rejects_credentials_and_non_base_urls() {
    let config = |server_url: &str| ReporterConfig {
        server_url: server_url.into(),
        client_id: Some("client-1".into()),
        export_package: true,
        image_revision: None,
        installation_verification: false,
    };
    assert!(config("https://user:secret@example.test")
        .report_endpoint()
        .is_err());
    assert!(config("https://example.test/?token=secret")
        .report_endpoint()
        .is_err());
    assert!(config("https://example.test/#secret")
        .report_endpoint()
        .is_err());
    assert!(config("https://example.test\n'; exit 1; '")
        .report_endpoint()
        .is_err());
}

#[test]
fn multipart_upload_streams_archive_bytes_in_the_file_part() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("driver.zip");
    std::fs::write(&archive, b"zip-data").unwrap();
    let report = ClientReport {
        client_id: Some("client-1".into()),
        target_iqn: "iqn.2026-01.example:client-1".into(),
        windows_version: "Windows 11 23H2".into(),
        architecture: "x64".into(),
        boot_nic_ids: vec!["PCI\\VEN_8086&DEV_15F3".into()],
        boot_nic_instance_id: None,
        boot_nic_driver: None,
        image_revision: None,
        boot_nic_id: None,
    };
    let mut body = Vec::new();
    write_multipart_body(&mut body, &report, Some(&archive), "boundary").unwrap();
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("name=\"report\""));
    assert!(body.contains("name=\"file\"; filename=\"driver.zip\""));
    assert!(body.contains("zip-data"));
    assert!(body.ends_with("--boundary--\r\n"));
}

#[test]
fn os_info_parses_and_normalizes() {
    let (version, arch) = parse_os_info(
        r#"{"OsName":"Microsoft Windows 11 Pro","OsArchitecture":"64-bit","WindowsVersion":"23H2"}"#,
    )
    .unwrap();
    assert!(version.contains("Windows 11"));
    assert_eq!(arch, "x64");
    assert_eq!(normalize_architecture("AMD64"), "x64");
    assert_eq!(normalize_architecture("ARM64"), "arm64");
    assert!(parse_os_info(r#"{"OsName":""}"#).is_err());
}

#[test]
fn utc_timestamps_render_known_instants() {
    assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
    assert_eq!(format_utc(1_000_000_000), "2001-09-09T01:46:40Z");
    assert_eq!(format_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    assert_eq!(format_utc(1_794_528_000), "2026-11-13T00:00:00Z");
}

#[test]
fn client_log_lines_are_timestamped_and_rotate_when_oversized() {
    let dir = tempfile::tempdir().unwrap();
    let log = ClientLog::for_directory(dir.path());
    let path = log_path(dir.path());
    log.write("first");
    log.write(&"x".repeat((MAX_LOG_BYTES + 1) as usize));
    log.write("second");
    let kept = std::fs::read_to_string(&path).unwrap();
    assert_eq!(kept.trim_end().split_once(' ').unwrap().0.len(), 20);
    assert!(kept.trim_end().ends_with("second"));
    let rotated = path.with_extension("log.1");
    assert!(rotated.exists());
    assert!(std::fs::read_to_string(rotated).unwrap().contains("first"));
}

#[cfg(unix)]
#[test]
fn child_process_timeout_kills_a_hung_command() {
    let started = Instant::now();
    let error = run_with_timeout("sleep", &["5"], Duration::from_millis(100)).unwrap_err();
    assert!(error.to_string().contains("timeout"));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn nic_registry_manifest_records_adapter_bindings_and_boot_flags() {
    let dir = tempfile::tempdir().unwrap();
    let adapters = vec![crate::windows_local_boot::BootAdapter {
        id: r"PCI\VEN_8086&DEV_15F3\0".to_string(),
        name: "Ethernet".to_string(),
        description: "Intel".to_string(),
        mac: "AA-BB-CC-DD-EE-FF".to_string(),
        status: "Up".to_string(),
        service: "e1dexpress".to_string(),
        hardware_ids: vec!["PCI\\VEN_8086&DEV_15F3".to_string()],
    }];
    let mut flags = std::collections::BTreeMap::new();
    flags.insert("e1dexpress".to_string(), 0u32);

    write_nic_registry_manifest(dir.path(), &adapters, &flags).unwrap();

    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("diskless-nic-registry.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["bindings"][0]["service"], "e1dexpress");
    assert_eq!(manifest["bindings"][0]["boot_flags"], 0);
    assert_eq!(
        manifest["bindings"][0]["hardware_ids"][0],
        "PCI\\VEN_8086&DEV_15F3"
    );
}
