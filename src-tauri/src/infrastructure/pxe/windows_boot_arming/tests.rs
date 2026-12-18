use super::*;

fn inventory() -> WindowsBootInventory {
    WindowsBootInventory {
        active_control_set: "ControlSet001".to_string(),
        native_nic_services: vec!["e2fexpress".to_string(), "missingnic".to_string()],
        selected_nic_services: Vec::new(),
        driver_boot_flags: BTreeMap::new(),
        existing_services: vec![
            "e2fexpress".to_string(),
            "iScsiPrt".to_string(),
            "Tcpip".to_string(),
            "ndis".to_string(),
            "MSiSCSI".to_string(),
            "disk".to_string(),
        ],
        driver_services: vec![
            "e2fexpress".to_string(),
            "iScsiPrt".to_string(),
            "ndis".to_string(),
        ],
        hive_dirty: false,
        msiscsi_image_path: None,
        wfp_lwf_start: None,
        enum_pci_devices: Vec::new(),
        enum_pci_instance_paths: Vec::new(),
        enum_pci_services: BTreeMap::new(),
        enum_pci_driver_classes: BTreeMap::new(),
        critical_device_database: Vec::new(),
    }
}

/// Image state for the identity tests: one installed adapter from the
/// capture machine, so the plan has a network-class key to bind to.
fn identity_inventory() -> WindowsBootInventory {
    let donor = "ven_8086&dev_15f3&subsys_00008086&rev_11";
    let mut inventory = inventory();
    inventory.enum_pci_devices = vec![donor.to_string()];
    inventory
        .enum_pci_services
        .insert(donor.to_string(), ["e2fexpress".to_string()].into());
    inventory
        .enum_pci_driver_classes
        .insert(donor.to_string(), format!("{NET_CLASS_GUID}\\0002"));
    inventory
}

const IDENTITY_INSTANCE_A: &str = "PCI\\VEN_8086&DEV_15F3\\3&11583659&0&FE";
const IDENTITY_INSTANCE_B: &str = "PCI\\VEN_8086&DEV_15F3\\3&2A3B4C5D&0&00E0";

fn identity_config(instance: &str) -> WindowsBootArmConfig {
    WindowsBootArmConfig {
        require_boot_nic_binding: true,
        require_boot_nic_identity: true,
        expected_boot_nic_groups: vec![vec!["PCI\\VEN_8086&DEV_15F3".into()]],
        expected_boot_nic_instances: vec![instance.into()],
        critical_device_boot_nics: vec![BootNicCriticalDevice {
            service: "e2fexpress".into(),
            class_guid: Some(NET_CLASS_GUID.into()),
            hardware_ids: vec!["PCI\\VEN_8086&DEV_15F3".into()],
        }],
        ..Default::default()
    }
}

#[test]
fn offline_identity_rejects_a_different_board_using_the_same_service() {
    let inventory = identity_inventory();
    let instance = r"PCI\VEN_8086&DEV_15F3&SUBSYS_DEAD8086&REV_11\3&11583659&0&FE";
    let error = build_plan(&inventory, &identity_config(instance)).unwrap_err();
    assert!(error.to_string().contains("matching the PCI model"));
}

#[test]
fn plan_stages_the_requesting_clients_own_device_instance() {
    let inventory = identity_inventory();
    let plan_a = build_plan(&inventory, &identity_config(IDENTITY_INSTANCE_A)).unwrap();
    let plan_b = build_plan(&inventory, &identity_config(IDENTITY_INSTANCE_B)).unwrap();
    // `IDENTITY_INSTANCE_*` already carries the `PCI\` bus prefix, which
    // the registry hierarchy supplies once.
    let key_a = format!(
        "ControlSet001\\Enum\\PCI\\{}",
        IDENTITY_INSTANCE_A.strip_prefix("PCI\\").unwrap()
    );
    let key_b = format!(
        "ControlSet001\\Enum\\PCI\\{}",
        IDENTITY_INSTANCE_B.strip_prefix("PCI\\").unwrap()
    );

    let staged_a: Vec<&RegistryArmChange> = plan_a
        .changes
        .iter()
        .filter(|change| change.key == key_a)
        .collect();
    for name in [
        "HardwareID",
        "Service",
        "ClassGUID",
        "Driver",
        "ConfigFlags",
    ] {
        assert!(
            staged_a.iter().any(|change| change.name == name),
            "client A's staged instance is missing {name}"
        );
    }
    assert!(staged_a.iter().any(|change| {
        change.name == "Service"
            && matches!(&change.value, RegistryArmValue::String(service) if service == "e2fexpress")
    }));
    assert!(staged_a.iter().any(|change| {
            change.name == "Driver"
                && matches!(&change.value, RegistryArmValue::String(class) if class == &format!("{NET_CLASS_GUID}\\0002"))
        }));

    // Neither plan carries the other machine's identity.
    assert!(!plan_a
        .changes
        .iter()
        .any(|change| change.key.contains(IDENTITY_INSTANCE_B)));
    assert!(!plan_b
        .changes
        .iter()
        .any(|change| change.key.contains(IDENTITY_INSTANCE_A)));
    assert!(plan_b.changes.iter().any(|change| change.key == key_b));
}

#[test]
fn plan_refuses_an_unstageable_instance_when_identity_is_required() {
    let mut inventory = identity_inventory();
    inventory.enum_pci_services.clear();
    inventory.enum_pci_driver_classes.clear();

    let error = build_plan(&inventory, &identity_config(IDENTITY_INSTANCE_A)).unwrap_err();
    assert!(
        format!("{error:#}").contains("no installed e2fexpress adapter"),
        "{error:#}"
    );

    // The WinPE adaptation strategy writes the identity from the live
    // adapter, so it plans and warns instead of failing.
    let mut config = identity_config(IDENTITY_INSTANCE_A);
    config.require_boot_nic_identity = false;
    let plan = build_plan(&inventory, &config).unwrap();
    assert!(plan
        .warnings
        .iter()
        .any(|warning| warning.contains("no installed e2fexpress adapter")));
}

#[test]
fn an_already_staged_instance_is_the_exact_instance_not_a_family_member() {
    let mut inventory = identity_inventory();
    inventory.enum_pci_instance_paths = vec![
        r"ven_8086&dev_15f3\3&11583659&0&fe".to_string(),
        r"ven_8086&dev_15f3\3&2a3b4c5d&0&00e0".to_string(),
    ];

    for instance in [IDENTITY_INSTANCE_A, IDENTITY_INSTANCE_B] {
        let plan = build_plan(&inventory, &identity_config(instance)).unwrap();
        assert!(
            !plan
                .changes
                .iter()
                .any(|change| change.key.contains("\\Enum\\PCI\\")),
            "an existing instance must not be staged again: {instance}"
        );
    }

    inventory.enum_pci_instance_paths = vec![r"ven_8086&dev_15f3\3&11583659&0&fe".to_string()];
    let plan = build_plan(&inventory, &identity_config(IDENTITY_INSTANCE_A)).unwrap();
    assert!(!plan
        .changes
        .iter()
        .any(|change| change.key.contains("\\Enum\\PCI\\")));
    let plan = build_plan(&inventory, &identity_config(IDENTITY_INSTANCE_B)).unwrap();
    assert!(plan.changes.iter().any(|change| change
        .key
        .eq_ignore_ascii_case("ControlSet001\\Enum\\PCI\\VEN_8086&DEV_15F3\\3&2A3B4C5D&0&00E0")));
}

#[test]
fn binding_report_does_not_count_a_sibling_instance_of_the_same_family() {
    let mut inventory = identity_inventory();
    inventory.enum_pci_instance_paths = vec![r"ven_8086&dev_15f3\3&11583659&0&fe".to_string()];
    let config = identity_config(IDENTITY_INSTANCE_B);
    let existing: BTreeSet<String> = inventory
        .existing_services
        .iter()
        .map(|service| service.to_ascii_lowercase())
        .collect();
    let drivers: BTreeSet<String> = inventory
        .driver_services
        .iter()
        .map(|service| service.to_ascii_lowercase())
        .collect();

    // The image only enumerates client A's adapter. It must not report a
    // device-instance binding for client B's PCI location.
    let report = classify_boot_nic_bindings(
        &config,
        &inventory,
        &BTreeMap::new(),
        &BTreeSet::new(),
        &existing,
        &drivers,
    )
    .remove(0);
    assert!(report.enum_pci_keys.is_empty());
    assert_eq!(report.state, BootNicBindingState::ClassBinding);

    // Once the plan stages client B's own instance, the report counts it.
    let report = classify_boot_nic_bindings(
        &config,
        &inventory,
        &BTreeMap::new(),
        &BTreeSet::from([r"ven_8086&dev_15f3\3&2a3b4c5d&0&00e0".to_string()]),
        &existing,
        &drivers,
    )
    .remove(0);
    assert_eq!(report.state, BootNicBindingState::DeviceInstance);
    assert_eq!(
        report.enum_pci_keys,
        vec!["ven_8086&dev_15f3&subsys_00008086&rev_11"]
    );
}

/// A captured image can carry a write-protect policy that makes its own
/// boot volume read-only, so every plan clears it.
#[test]
fn plan_clears_a_storage_write_protect_policy() {
    let plan = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();
    assert!(plan.changes.iter().any(|change| {
        change.key == "ControlSet001\\Control\\StorageDevicePolicies"
            && change.name == "WriteProtect"
            && matches!(change.value, RegistryArmValue::Dword(0))
    }));
}

/// Network-backed boot volumes need the iSCSI disk policy, a generous disk
/// timeout, and no automatic encryption.
#[test]
fn plan_sets_network_boot_disk_policy() {
    let plan = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();

    assert!(plan.changes.iter().any(|change| {
        change.key == "ControlSet001\\Services\\partmgr\\Parameters"
            && change.name == "SanPolicy"
            && matches!(change.value, RegistryArmValue::Dword(4))
    }));
    assert!(plan.changes.iter().any(|change| {
        change.key == "ControlSet001\\Control\\BitLocker"
            && change.name == "PreventDeviceEncryption"
            && matches!(change.value, RegistryArmValue::Dword(1))
    }));
    assert!(plan.changes.iter().any(|change| {
        change.key == "ControlSet001\\Services\\disk"
            && change.name == "TimeOutValue"
            && matches!(change.value, RegistryArmValue::Dword(120))
    }));
}

/// Read-back verification keeps the final DWORD per registry location, so a
/// plan that rewrites the same value is checked against what the hive holds.
#[test]
fn read_back_expectations_keep_the_last_dword_per_value() {
    let change = |name: &str, value: RegistryArmValue| RegistryArmChange {
        key: "ControlSet001\\Services\\example".to_string(),
        name: name.to_string(),
        value,
        reason: String::new(),
    };
    let changes = vec![
        change("Start", RegistryArmValue::Dword(3)),
        change("Start", RegistryArmValue::Dword(0)),
        change("ImagePath", RegistryArmValue::String("x.sys".into())),
    ];
    let expected = final_dword_expectations(&changes);
    assert_eq!(expected.len(), 1);
    assert_eq!(
        expected.get(&(
            "ControlSet001\\Services\\example".to_string(),
            "Start".to_string()
        )),
        Some(&0)
    );
}

#[test]
fn conservative_plan_only_arms_existing_services() {
    let plan = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();

    assert!(plan.changes.iter().any(|change| {
        change.key.ends_with("Services\\e2fexpress") && change.name == "BootFlags"
    }));
    assert!(!plan
        .changes
        .iter()
        .any(|change| change.key.contains("missingnic")));
    assert!(!plan
        .changes
        .iter()
        .any(|change| change.key.contains("CriticalDeviceDatabase")));
    assert!(!plan
        .changes
        .iter()
        .any(|change| { change.key.ends_with("Services\\MSiSCSI") && change.name == "Start" }));
}

#[test]
fn network_boot_clears_start_overrides_and_disables_media_sense() {
    let plan = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();

    for service in ["e2fexpress", "iScsiPrt", "Tcpip", "ndis"] {
        assert!(
            plan.changes.iter().any(|change| {
                change
                    .key
                    .ends_with(&format!("Services\\{service}\\StartOverride"))
                    && change.name == "0"
                    && matches!(change.value, RegistryArmValue::Dword(0))
            }),
            "missing StartOverride for {service}"
        );
    }
    assert!(plan.changes.iter().any(|change| {
        change.key.ends_with("Services\\Tcpip\\Parameters")
            && change.name == "DisableDHCPMediaSense"
            && matches!(change.value, RegistryArmValue::Dword(1))
    }));
}

#[test]
fn nic_stability_defaults_write_service_parameters() {
    let base = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();
    assert!(!base
        .changes
        .iter()
        .any(|change| change.key.ends_with("Services\\e2fexpress\\Parameters")));

    let config = WindowsBootArmConfig {
        stabilize_nic_driver_defaults: true,
        critical_device_boot_nic: Some(BootNicCriticalDevice {
            service: "e2fexpress".into(),
            class_guid: Some(NET_CLASS_GUID.into()),
            hardware_ids: vec!["PCI\\VEN_10EC&DEV_8125".into()],
        }),
        ..Default::default()
    };
    let plan = build_plan(&inventory(), &config).unwrap();
    let key = "ControlSet001\\Services\\e2fexpress\\Parameters";
    for name in [
        "*EEE",
        "AdvancedEEE",
        "EnableGreenEthernet",
        "PowerSavingMode",
        "*InterruptModeration",
        "*SelectiveSuspend",
        "*LsoV2IPv4",
        "*LsoV2IPv6",
        "*TCPChecksumOffloadIPv4",
        "*TCPChecksumOffloadIPv6",
        "*SpeedDuplex",
    ] {
        assert!(
            plan.changes
                .iter()
                .any(|change| change.key == key && change.name == name),
            "stability value {name} must be planned"
        );
    }
    assert!(boot_arm_policy_digest(&config).contains("nic_stability=1"));

    let intel = WindowsBootArmConfig {
        stabilize_nic_driver_defaults: true,
        critical_device_boot_nic: Some(BootNicCriticalDevice {
            service: "e2fexpress".into(),
            class_guid: Some(NET_CLASS_GUID.into()),
            hardware_ids: vec!["PCI\\VEN_8086&DEV_15F3".into()],
        }),
        ..Default::default()
    };
    let plan = build_plan(&inventory(), &intel).unwrap();
    assert!(!plan
        .changes
        .iter()
        .any(|change| change.key.ends_with("Services\\e2fexpress\\Parameters")));
}

#[test]
fn invasive_compatibility_changes_are_opt_in() {
    let base = build_plan(&inventory(), &WindowsBootArmConfig::default()).unwrap();
    assert!(!base
        .changes
        .iter()
        .any(|change| change.name == "DisableTaskOffload"));
    assert!(!base
        .changes
        .iter()
        .any(|change| change.name == "PagingFiles"));

    let config = WindowsBootArmConfig {
        disable_task_offload: true,
        disable_crash_dump: true,
        clear_paging_files: true,
        ..Default::default()
    };
    let extended = build_plan(&inventory(), &config).unwrap();
    assert!(extended
        .changes
        .iter()
        .any(|change| change.name == "DisableTaskOffload"));
    assert!(extended
        .changes
        .iter()
        .any(|change| change.name == "PagingFiles"));
}

#[test]
fn hive_cleanup_stops_on_success_and_propagates_persistent_failure() {
    let mut attempts = 0;
    retry_hive_unload(
        || {
            attempts += 1;
            anyhow::ensure!(attempts > 1, "busy");
            Ok(())
        },
        |_| {},
    )
    .unwrap();
    assert_eq!(attempts, 2);
    let mut waits = 0;
    let error = retry_hive_unload(|| anyhow::bail!("still busy"), |_| waits += 1).unwrap_err();
    assert_eq!(waits, 3);
    assert!(format!("{error:#}").contains("still busy"));
}

#[test]
fn dirty_hive_is_rejected_by_default() {
    let mut state = inventory();
    state.hive_dirty = true;
    assert!(build_plan(&state, &WindowsBootArmConfig::default()).is_err());
}

#[test]
fn arms_selected_unbound_driver_and_preserves_other_boot_flags() {
    let mut state = inventory();
    state.selected_nic_services = vec!["NetKVM".into()];
    state.existing_services.push("NetKVM".into());
    state.driver_services.push("NetKVM".into());
    state.driver_boot_flags.insert("netkvm".into(), 4);
    let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
    assert!(plan
        .changes
        .iter()
        .any(|change| change.key.ends_with("Services\\NetKVM")
            && change.name == "Start"
            && matches!(change.value, RegistryArmValue::Dword(0))));
    assert!(plan
        .changes
        .iter()
        .any(|change| change.key.ends_with("Services\\NetKVM")
            && change.name == "BootFlags"
            && matches!(change.value, RegistryArmValue::Dword(5))));
    assert!(plan
        .warnings
        .iter()
        .any(|warning| warning.contains("NetKVM")
            && warning.contains("no native Windows adapter binding")));
    state.native_nic_services.push("netkvm".into());
    let bound = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
    assert!(!bound
        .warnings
        .iter()
        .any(|warning| warning.contains("no native Windows adapter binding")));
}

#[test]
fn normalizes_malformed_msiscsi_image_path() {
    let mut state = inventory();
    state.msiscsi_image_path =
        Some("\\SystemRoot\\C:\\Windows\\System32\\svchost.exe -k netsvcs -p".into());
    let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
    assert!(plan.changes.iter().any(|change| {
            change.key.ends_with("Services\\MSiSCSI")
                && change.name == "ImagePath"
                && matches!(&change.value, RegistryArmValue::ExpandString(v) if v == "C:\\Windows\\System32\\svchost.exe -k netsvcs -p")
        }));
}

#[test]
fn leaves_correct_msiscsi_image_path_unchanged() {
    let mut state = inventory();
    state.msiscsi_image_path = Some("C:\\Windows\\System32\\svchost.exe -k netsvcs -p".into());
    let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
    assert!(!plan
        .changes
        .iter()
        .any(|change| change.key.ends_with("Services\\MSiSCSI") && change.name == "ImagePath"));
}

#[test]
fn disables_wfp_lightweight_filter_when_enabled() {
    let mut state = inventory();
    state.wfp_lwf_start = Some(0);
    let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
    assert!(plan
        .changes
        .iter()
        .any(|change| change.key.ends_with("Services\\WFPLWFS")
            && change.name == "Start"
            && matches!(change.value, RegistryArmValue::Dword(4))));
}

#[test]
fn leaves_already_disabled_wfp_filter_alone() {
    let mut state = inventory();
    state.wfp_lwf_start = Some(4);
    let plan = build_plan(&state, &WindowsBootArmConfig::default()).unwrap();
    assert!(!plan
        .changes
        .iter()
        .any(|change| change.key.ends_with("Services\\WFPLWFS")));
}

#[test]
fn warns_when_boot_nic_has_no_offline_mapping() {
    let mut state = inventory();
    state.enum_pci_devices.clear();
    state.critical_device_database.clear();
    let config = WindowsBootArmConfig {
        expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        ..Default::default()
    };
    let plan = build_plan(&state, &config).unwrap();
    assert!(plan
        .warnings
        .iter()
        .any(|w| w.contains("no Enum/CriticalDeviceDatabase mapping")));
}

#[test]
fn strict_shared_image_rejects_a_pci_key_without_a_boot_driver() {
    let mut state = inventory();
    let nic = r"VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05";
    state.enum_pci_devices.push(nic.into());
    let config = WindowsBootArmConfig {
        expected_boot_nic_groups: vec![vec![format!(r"PCI\{nic}")]],
        require_boot_nic_binding: true,
        ..Default::default()
    };

    assert!(build_plan(&state, &config).is_err());
}

#[test]
fn no_warning_when_boot_nic_is_mapped() {
    let mut state = inventory();
    state
        .enum_pci_devices
        .push("VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into());
    state.enum_pci_services.insert(
        "ven_10ec&dev_8125&subsys_b0021f4c&rev_05".into(),
        BTreeSet::from(["e2fexpress".into()]),
    );
    let config = WindowsBootArmConfig {
        expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        ..Default::default()
    };
    let plan = build_plan(&state, &config).unwrap();
    assert!(!plan
        .warnings
        .iter()
        .any(|w| w.contains("no Enum/CriticalDeviceDatabase mapping")));
}

#[test]
fn binding_report_names_a_recorded_device_instance() {
    let mut state = inventory();
    state
        .enum_pci_devices
        .push("VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into());
    state.enum_pci_services.insert(
        "ven_10ec&dev_8125&subsys_b0021f4c&rev_05".into(),
        BTreeSet::from(["e2fexpress".into()]),
    );
    let config = WindowsBootArmConfig {
        expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        ..Default::default()
    };
    let plan = build_plan(&state, &config).unwrap();
    let report = plan.boot_nic_bindings.first().unwrap();
    assert_eq!(report.state, BootNicBindingState::DeviceInstance);
    assert_eq!(
        report.enum_pci_keys,
        vec!["VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05"]
    );
    assert!(!report.planned_critical_device_database);
}

#[test]
fn binding_report_shows_class_binding_alone_does_not_satisfy_the_gate() {
    let mut state = inventory();
    state.selected_nic_services = vec!["e2fexpress".into()];
    let config = WindowsBootArmConfig {
        expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        ..Default::default()
    };
    let plan = build_plan(&state, &config).unwrap();
    let report = plan.boot_nic_bindings.first().unwrap();
    assert_eq!(report.state, BootNicBindingState::ClassBinding);
    assert_eq!(report.class_binding_services, vec!["e2fexpress"]);
    assert!(plan
        .warnings
        .iter()
        .any(|warning| warning.contains("no Enum/CriticalDeviceDatabase mapping")));
}

#[test]
fn binding_report_names_existing_critical_device_database_entry() {
    let mut state = inventory();
    state.critical_device_database.push(ExistingCriticalDevice {
        key: "pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05".into(),
        service: Some("e2fexpress".into()),
        class_guid: Some(NET_CLASS_GUID.into()),
    });
    let config = WindowsBootArmConfig {
        expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        ..Default::default()
    };
    let plan = build_plan(&state, &config).unwrap();
    let report = plan.boot_nic_bindings.first().unwrap();
    assert_eq!(report.state, BootNicBindingState::CriticalDeviceDatabase);
    assert_eq!(
        report.critical_device_database_keys,
        vec!["pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05"]
    );
}

#[test]
fn existing_cddb_binding_satisfies_boot_nic_gate() {
    let mut state = inventory();
    state.critical_device_database.push(ExistingCriticalDevice {
        key: "pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05".into(),
        service: Some("e2fexpress".into()),
        class_guid: Some(NET_CLASS_GUID.into()),
    });
    let config = WindowsBootArmConfig {
        expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        require_boot_nic_binding: true,
        ..Default::default()
    };
    let plan = build_plan(&state, &config).unwrap();
    assert!(!plan
        .warnings
        .iter()
        .any(|warning| warning.contains("no Enum/CriticalDeviceDatabase mapping")));
}

#[test]
fn stale_cddb_entry_without_valid_driver_and_network_class_does_not_satisfy_binding() {
    let mut state = inventory();
    state.enum_pci_devices.clear();
    let key = "pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05";
    let config = WindowsBootArmConfig {
        expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        require_boot_nic_binding: true,
        ..Default::default()
    };
    for (service, class_guid) in [
        (None, Some(NET_CLASS_GUID)),
        (Some("missingnic"), Some(NET_CLASS_GUID)),
        (Some("e2fexpress"), Some("{invalid}")),
    ] {
        state.critical_device_database = vec![ExistingCriticalDevice {
            key: key.into(),
            service: service.map(str::to_owned),
            class_guid: class_guid.map(str::to_owned),
        }];
        assert!(build_plan(&state, &config)
            .unwrap_err()
            .to_string()
            .contains("no Enum/CriticalDeviceDatabase mapping"));
    }
}

#[test]
fn reads_service_and_class_values_from_registry_output() {
    assert_eq!(
        parse_reg_sz_value("    Service    REG_SZ    e2fexpress", "Service").as_deref(),
        Some("e2fexpress")
    );
    assert_eq!(
        parse_reg_sz_value(
            "    ClassGUID    REG_SZ    {4d36e972-e325-11ce-bfc1-08002be10318}",
            "ClassGUID"
        )
        .as_deref(),
        Some(NET_CLASS_GUID)
    );
    assert!(parse_reg_sz_value("    Service    REG_DWORD    1", "Service").is_none());
}

#[test]
fn enum_parser_reads_only_services_on_concrete_pci_instances() {
    let output = r"
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125
    Service    REG_SZ    category
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125\3&0
    Service    REG_SZ    rt640x64
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125\3&0\Device Parameters
    Service    REG_SZ    nested
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_8086&DEV_15F3\4&0
    Service    REG_SZ    e2fexpress
";
    assert_eq!(
        parse_enum_pci_services(output),
        BTreeMap::from([
            (
                "ven_10ec&dev_8125".into(),
                BTreeSet::from(["rt640x64".into()])
            ),
            (
                "ven_8086&dev_15f3".into(),
                BTreeSet::from(["e2fexpress".into()])
            ),
        ])
    );
}

#[test]
fn enum_pci_inspection_keeps_the_device_id_without_the_instance_suffix() {
    let line = r"HKEY_LOCAL_MACHINE\DISKLESS_MANAGER_OFFLINE\ControlSet001\Enum\PCI\VEN_8086&DEV_15F3&SUBSYS_00018086\3&11583659&0&10";
    assert_eq!(
        enum_pci_device_key(line).as_deref(),
        Some("VEN_8086&DEV_15F3&SUBSYS_00018086")
    );
    assert!(enum_pci_device_key(
        r"HKEY_LOCAL_MACHINE\DISKLESS_MANAGER_OFFLINE\ControlSet001\Enum\PCI"
    )
    .is_none());
}

#[test]
fn enum_parser_keeps_only_concrete_device_instance_paths() {
    let output = r"
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125
    Service    REG_SZ    category
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125\3&0
    Service    REG_SZ    rt640x64
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_10EC&DEV_8125\3&0\Device Parameters
    Service    REG_SZ    nested
HKEY_LOCAL_MACHINE\OFFLINE\ControlSet001\Enum\PCI\VEN_8086&DEV_15F3\4&11583659&0&10
    Service    REG_SZ    e2fexpress
";
    assert_eq!(
        parse_enum_pci_instance_paths(output),
        vec![
            r"ven_10ec&dev_8125\3&0".to_string(),
            r"ven_8086&dev_15f3\4&11583659&0&10".to_string(),
        ]
    );
}

#[test]
fn require_boot_nic_binding_turns_warning_into_error() {
    let mut state = inventory();
    state.enum_pci_devices.clear();
    state.critical_device_database.clear();
    let config = WindowsBootArmConfig {
        expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        require_boot_nic_binding: true,
        ..Default::default()
    };
    assert!(build_plan(&state, &config).is_err());
}

#[test]
fn planned_critical_device_database_satisfies_boot_nic_gate() {
    let mut state = inventory();
    state.selected_nic_services = vec!["rt640x64".into()];
    state.existing_services.push("rt640x64".into());
    state.driver_services.push("rt640x64".into());
    state.enum_pci_devices.clear();
    state.critical_device_database.clear();
    let config = WindowsBootArmConfig {
        expected_boot_nic_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        require_boot_nic_binding: true,
        critical_device_boot_nic: Some(BootNicCriticalDevice {
            service: "rt640x64".into(),
            class_guid: Some(NET_CLASS_GUID.into()),
            hardware_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        }),
        ..Default::default()
    };
    let plan = build_plan(&state, &config).unwrap();
    assert!(plan.changes.iter().any(|change| {
        change
            .key
            .contains("CriticalDeviceDatabase\\pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05")
    }));
    let report = plan.boot_nic_bindings.first().unwrap();
    assert!(report.planned_critical_device_database);
    assert_eq!(report.state, BootNicBindingState::Missing);
}

#[test]
fn shared_image_requires_and_arms_each_client_boot_nic() {
    let mut state = inventory();
    state.selected_nic_services = vec!["e2fexpress".into(), "NetKVM".into()];
    state.existing_services.push("NetKVM".into());
    state.driver_services.push("NetKVM".into());
    let first_id = "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05";
    let second_id = "PCI\\VEN_1AF4&DEV_1000";
    let config = WindowsBootArmConfig {
        expected_boot_nic_groups: vec![vec![first_id.into()], vec![second_id.into()]],
        require_boot_nic_binding: true,
        critical_device_boot_nics: vec![
            BootNicCriticalDevice {
                service: "e2fexpress".into(),
                class_guid: Some(NET_CLASS_GUID.into()),
                hardware_ids: vec![first_id.into()],
            },
            BootNicCriticalDevice {
                service: "NetKVM".into(),
                class_guid: Some(NET_CLASS_GUID.into()),
                hardware_ids: vec![second_id.into()],
            },
        ],
        ..Default::default()
    };

    let plan = build_plan(&state, &config).unwrap();
    for id in [first_id, second_id] {
        let key = id.replace('\\', "#").to_ascii_lowercase();
        assert!(plan.changes.iter().any(|change| {
            change
                .key
                .ends_with(&format!("CriticalDeviceDatabase\\{key}"))
                && change.name == "Service"
        }));
    }

    let mut incomplete = config.clone();
    incomplete.critical_device_boot_nics.pop();
    assert!(build_plan(&state, &incomplete)
        .unwrap_err()
        .to_string()
        .contains("no Enum/CriticalDeviceDatabase mapping"));

    state.selected_nic_services = vec!["e2fexpress".into()];
    assert!(build_plan(&state, &config)
        .unwrap_err()
        .to_string()
        .contains("not a selected NIC driver"));
}

#[test]
fn critical_device_database_entries_are_opt_in() {
    let mut state = inventory();
    state.selected_nic_services = vec!["rt640x64".into()];
    state.existing_services.push("rt640x64".into());
    state.driver_services.push("rt640x64".into());
    let config = WindowsBootArmConfig {
        critical_device_boot_nic: Some(BootNicCriticalDevice {
            service: "rt640x64".into(),
            class_guid: Some("{4d36e972-e325-11ce-bfc1-08002be10318}".into()),
            hardware_ids: vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        }),
        ..Default::default()
    };
    let plan = build_plan(&state, &config).unwrap();
    assert!(plan.changes.iter().any(|change| {
        change
            .key
            .contains("CriticalDeviceDatabase\\pci#ven_10ec&dev_8125&subsys_b0021f4c&rev_05")
    }));
}

#[test]
fn selected_driver_must_be_registered_as_a_driver() {
    let mut state = inventory();
    state.selected_nic_services = vec!["missingnic".into()];
    assert!(build_plan(&state, &WindowsBootArmConfig::default())
        .unwrap_err()
        .to_string()
        .contains("not registered"));
    state.selected_nic_services = vec!["MSiSCSI".into()];
    assert!(build_plan(&state, &WindowsBootArmConfig::default())
        .unwrap_err()
        .to_string()
        .contains("not a kernel"));
}

#[cfg(windows)]
#[test]
fn native_registry_arms_an_unbound_service_in_a_disposable_hive() {
    let armer = WindowsBootArmer::new().unwrap();
    let root = tempfile::tempdir().unwrap();
    let hive = root.path().join("SYSTEM");
    let fixture = format!(
        "HKCU\\Software\\DisklessManagerBootArmTest{}",
        std::process::id()
    );
    let setup = (|| -> Result<()> {
        for (key, name, value) in [
            (format!("{fixture}\\Select"), "Current", "1"),
            (
                format!("{fixture}\\ControlSet001\\Services\\TestNic"),
                "Type",
                "1",
            ),
            (
                format!("{fixture}\\ControlSet001\\Services\\TestNic"),
                "Start",
                "3",
            ),
            (
                format!("{fixture}\\ControlSet001\\Services\\TestNic"),
                "BootFlags",
                "4",
            ),
        ] {
            let output = armer.query(&[
                "add",
                &key,
                "/v",
                name,
                "/t",
                "REG_DWORD",
                "/d",
                value,
                "/f",
            ])?;
            anyhow::ensure!(output.status.success(), "{}", command_error(&output));
        }
        let output = armer.query(&["save", &fixture, hive.to_str().unwrap(), "/y"])?;
        anyhow::ensure!(output.status.success(), "{}", command_error(&output));
        Ok(())
    })();
    let cleanup = armer.query(&["delete", &fixture, "/f"]).unwrap();
    setup.unwrap();
    assert!(cleanup.status.success());

    let result = armer
        .arm_with_services(
            &hive,
            &WindowsBootArmConfig::default(),
            true,
            &["TestNic".into()],
        )
        .unwrap();
    assert!(result.plan.native_nic_services.is_empty());
    assert_eq!(result.plan.selected_nic_services, vec!["TestNic"]);
    let mount = format!("HKLM\\DISKLESS_VERIFY_{}", std::process::id());
    armer.load_hive(&mount, &hive).unwrap();
    let key = format!("{mount}\\ControlSet001\\Services\\TestNic");
    let start = armer.query_dword(&key, "Start");
    let flags = armer.query_dword(&key, "BootFlags");
    armer.unload_hive(&mount).unwrap();
    assert_eq!(start.unwrap(), Some(0));
    assert_eq!(flags.unwrap(), Some(5));
    let profile = super::super::windows_inf::InfBootService {
        name: "NewNic".into(),
        binary: r"\SystemRoot\System32\DriverStore\FileRepository\nic\newnic.sys".into(),
        group: Some("NDIS".into()),
        display_name: Some("Test adapter".into()),
        description: None,
        event_log: vec![
            (
                "EventMessageFile".into(),
                super::super::windows_inf::InfServiceValue::ExpandString(
                    r"%SystemRoot%\System32\netevent.dll".into(),
                ),
            ),
            (
                "TypesSupported".into(),
                super::super::windows_inf::InfServiceValue::Dword(7),
            ),
        ],
        error_control: 1,
        boot_flags: 4,
        dependencies: Vec::new(),
        parameters: vec![(
            "Parameters".into(),
            "Option".into(),
            super::super::windows_inf::InfServiceValue::Dword(3),
        )],
    };
    let result = armer
        .arm_with_profiles(
            &hive,
            &WindowsBootArmConfig::default(),
            true,
            &["NewNic".into()],
            &[profile],
        )
        .unwrap();
    assert!(result.plan.changes.iter().any(|c| c.name == "ImagePath"));
    armer.load_hive(&mount, &hive).unwrap();
    let key = format!("{mount}\\ControlSet001\\Services\\NewNic");
    let start = armer.query_dword(&key, "Start");
    let flags = armer.query_dword(&key, "BootFlags");
    let option = armer.query_dword(&format!("{key}\\Parameters"), "Option");
    let event_key = format!("{mount}\\ControlSet001\\Services\\EventLog\\System\\NewNic");
    let event_types = armer.query_dword(&event_key, "TypesSupported");
    let event_message = armer
        .query(&["query", &event_key, "/v", "EventMessageFile"])
        .unwrap();
    armer.unload_hive(&mount).unwrap();
    assert_eq!(start.unwrap(), Some(0));
    assert_eq!(flags.unwrap(), Some(5));
    assert_eq!(option.unwrap(), Some(3));
    assert_eq!(event_types.unwrap(), Some(7));
    assert!(String::from_utf8_lossy(&event_message.stdout).contains("REG_EXPAND_SZ"));
    assert!(String::from_utf8_lossy(&event_message.stdout)
        .contains(r"%SystemRoot%\System32\netevent.dll"));
}

/// The staging write is the contract that lets a cloned image start its
/// own Boot NIC before disk-based PnP. Exercise it through Windows' real
/// registry loader so a reg.exe-visible key shape regression (for example
/// the historic `Enum\PCI\PCI` nesting) fails here.
#[test]
fn offline_mounts_are_unique_within_one_process() {
    let first = super::offline_mount_name();
    let second = super::offline_mount_name();
    assert_ne!(first, second);
    assert!(first.starts_with("HKLM\\DISKLESS_MANAGER_OFFLINE_"));
}

#[cfg(windows)]
#[test]
fn native_registry_stages_the_exact_enum_pci_instance_of_a_new_client() {
    const NET_GUID: &str = "{4d36e972-e325-11ce-bfc1-08002be10318}";
    let device_id = r"VEN_1AF4&DEV_1000&SUBSYS_00011AF4&REV_00";
    let hardware_id = format!(r"PCI\{device_id}");
    let client_instance = format!(r"{hardware_id}\4&22222222&0&00E0");
    let sibling_instance = format!(r"{hardware_id}\4&33333333&0&00E0");
    let armer = WindowsBootArmer::new().unwrap();
    let root = tempfile::tempdir().unwrap();
    let hive = root.path().join("SYSTEM");
    let fixture = format!(
        "HKCU\\Software\\DisklessManagerInstanceStagingTest{}",
        std::process::id()
    );
    let setup = (|| -> Result<()> {
        let donor_key =
            format!("{fixture}\\ControlSet001\\Enum\\PCI\\{device_id}\\4&11111111&0&00E0");
        let class_key = format!("{fixture}\\ControlSet001\\Control\\Class\\{NET_GUID}\\0000");
        let service_key = format!("{fixture}\\ControlSet001\\Services\\TestNic");
        for (key, name, kind, value) in [
            (
                format!("{fixture}\\Select"),
                "Current",
                "REG_DWORD",
                "1".to_string(),
            ),
            (service_key.clone(), "Type", "REG_DWORD", "1".to_string()),
            (service_key.clone(), "Start", "REG_DWORD", "3".to_string()),
            (class_key.clone(), "Class", "REG_SZ", "Net".to_string()),
            (
                class_key.clone(),
                "Service",
                "REG_SZ",
                "TestNic".to_string(),
            ),
            (
                donor_key.clone(),
                "Service",
                "REG_SZ",
                "TestNic".to_string(),
            ),
            (
                donor_key.clone(),
                "Driver",
                "REG_SZ",
                format!("{NET_GUID}\\0000"),
            ),
            (
                donor_key.clone(),
                "ConfigFlags",
                "REG_DWORD",
                "1".to_string(),
            ),
        ] {
            let output = armer.query(&["add", &key, "/v", name, "/t", kind, "/d", &value, "/f"])?;
            anyhow::ensure!(output.status.success(), "{}", command_error(&output));
        }
        let output = armer.query(&["save", &fixture, hive.to_str().unwrap(), "/y"])?;
        anyhow::ensure!(output.status.success(), "{}", command_error(&output));
        Ok(())
    })();
    let cleanup = armer.query(&["delete", &fixture, "/f"]).unwrap();
    setup.unwrap();
    assert!(cleanup.status.success());

    let config = WindowsBootArmConfig {
        critical_device_boot_nic: Some(BootNicCriticalDevice {
            service: "TestNic".into(),
            class_guid: Some(NET_GUID.into()),
            hardware_ids: vec![hardware_id.clone()],
        }),
        expected_boot_nic_ids: vec![hardware_id.clone()],
        expected_boot_nic_instances: vec![client_instance.clone()],
        require_boot_nic_identity: true,
        ..Default::default()
    };
    let result = armer
        .arm_with_services(&hive, &config, true, &["TestNic".into()])
        .unwrap();
    assert!(result.applied);
    let staged_key = format!(r"ControlSet001\Enum\PCI\{device_id}\4&22222222&0&00E0");
    let staged_changes: Vec<_> = result
        .plan
        .changes
        .iter()
        .filter(|change| change.key == staged_key)
        .collect();
    assert_eq!(staged_changes.len(), 5, "{staged_changes:#?}");
    assert!(
        result
            .plan
            .changes
            .iter()
            .all(|change| !change.key.to_ascii_lowercase().contains(r"\enum\pci\pci")),
        "staged key must not repeat the PCI bus level: {:#?}",
        result.plan.changes
    );
    let binding = result
        .plan
        .boot_nic_bindings
        .first()
        .expect("the plan reports the expected Boot NIC group");
    assert_eq!(binding.state, BootNicBindingState::DeviceInstance);
    assert_eq!(binding.instance_ids, vec![client_instance.clone()]);

    let mount = format!("HKLM\\DISKLESS_VERIFY_INSTANCE_{}", std::process::id());
    armer.load_hive(&mount, &hive).unwrap();
    let key = format!(r"{mount}\{staged_key}");
    let value = |name: &str| -> String {
        let output = armer.query(&["query", &key, "/v", name]).unwrap();
        assert!(output.status.success(), "{}", command_error(&output));
        String::from_utf8_lossy(&output.stdout).to_string()
    };
    let service = value("Service");
    let driver = value("Driver");
    let class_guid = value("ClassGUID");
    let hardware_ids = value("HardwareID");
    let config_flags = armer.query_dword(&key, "ConfigFlags");
    let duplicated = armer.query(&["query", &format!(r"{mount}\ControlSet001\Enum\PCI\PCI")]);
    let donor_config_flags = armer.query_dword(
        &format!(r"{mount}\ControlSet001\Enum\PCI\{device_id}\4&11111111&0&00E0"),
        "ConfigFlags",
    );
    armer.unload_hive(&mount).unwrap();
    assert!(service.contains("REG_SZ") && service.contains("TestNic"));
    assert!(driver.contains("REG_SZ") && driver.contains(&format!(r"{NET_GUID}\0000")));
    assert!(class_guid.contains("REG_SZ") && class_guid.contains(NET_GUID));
    assert!(hardware_ids.contains("REG_MULTI_SZ") && hardware_ids.contains(hardware_id.as_str()));
    assert_eq!(config_flags.unwrap(), Some(0));
    assert!(
        !duplicated.unwrap().status.success(),
        "the hive must not contain an Enum\\PCI\\PCI level"
    );
    assert_eq!(donor_config_flags.unwrap(), Some(1));

    // The exact instance is now present, so re-arming must not rewrite it.
    let repeat = armer
        .arm_with_services(&hive, &config, true, &["TestNic".into()])
        .unwrap();
    assert!(
        repeat
            .plan
            .changes
            .iter()
            .all(|change| change.key != staged_key),
        "an already staged instance must not be staged again"
    );
    assert!(
        repeat
            .plan
            .warnings
            .iter()
            .all(|warning| !warning.contains("staged Boot NIC instance")),
        "an already staged instance must not be staged again: {:#?}",
        repeat.plan.warnings
    );

    // A sibling at another location is a different machine, so it must be
    // staged as its own instance instead of being treated as present.
    let sibling = WindowsBootArmConfig {
        expected_boot_nic_instances: vec![sibling_instance.clone()],
        ..config
    };
    let result = armer
        .arm_with_services(&hive, &sibling, true, &["TestNic".into()])
        .unwrap();
    let sibling_key = format!(r"ControlSet001\Enum\PCI\{device_id}\4&33333333&0&00E0");
    assert_eq!(
        result
            .plan
            .changes
            .iter()
            .filter(|change| change.key == sibling_key)
            .count(),
        5
    );
}
