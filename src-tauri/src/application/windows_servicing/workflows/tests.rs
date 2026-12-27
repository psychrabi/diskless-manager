use super::{
    assignment_preparation_scope, load_assignment_boot_inventory, load_managed_driver_inventory,
    managed_package_ids, reusable_revision_snapshot, AssignmentBootInventory, ManagedNicInventory,
};
use crate::infrastructure::pxe::{
    boot_arm_config_for_nics, boot_arm_policy_digest, build_windows_boot_arm_plan,
    critical_device_for_boot_nic, NetworkDriverPackage, RegistryArmChange, WindowsBootInventory,
    WindowsDriverInstallStrategy,
};
use sqlx::sqlite::SqlitePoolOptions;

// One driver family, two machines: the INF and hardware IDs match, but the
// PCI location and the Enum instance path do not.
const REALTEK_IDS: &str = "PCI\\VEN_10EC&DEV_8125";
const REALTEK_INSTANCE_A: &str = "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05\\4&11583659&0&10";
const REALTEK_INSTANCE_B: &str = "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05\\4&2A3B4C5D&0&00E0";

fn realtek_package() -> NetworkDriverPackage {
    serde_json::from_value(serde_json::json!({
        "id": "realtek",
        "name": "Realtek",
        "service_name": "rt640x64",
        "inf_files": ["rt640x64.inf"],
        "architectures": ["x64"],
        "hardware_ids": [REALTEK_IDS],
        "compatible_ids": [REALTEK_IDS],
        "catalog_files": ["rt640x64.cat"],
        "imported_at": "2026-01-01T00:00:00Z"
    }))
    .unwrap()
}

fn client_inventory(instance: &str) -> AssignmentBootInventory {
    AssignmentBootInventory {
        boot_nic_ids: vec![REALTEK_IDS.to_string()],
        architecture: "x64".to_string(),
        boot_nic_instance_ids: vec![instance.to_string()],
    }
}

#[test]
fn managed_selection_combines_inventory_and_explicit_packages_without_duplicates() {
    let catalog = [realtek_package()];
    let inventory = ["02:00:00:00:00:01", "02:00:00:00:00:02"]
        .into_iter()
        .map(|mac| ManagedNicInventory {
            mac: mac.into(),
            boot_nic_ids: vec![REALTEK_IDS.into()],
            architecture: "x64".into(),
        })
        .collect();
    let packages =
        managed_package_ids(&catalog, inventory, vec!["manual".into(), "realtek".into()]).unwrap();
    assert_eq!(
        packages.into_iter().collect::<Vec<_>>(),
        ["manual", "realtek"]
    );
    assert!(managed_package_ids(&catalog, Vec::new(), Vec::new()).is_err());
}

fn planned_revision(
    inventory: &AssignmentBootInventory,
    strategy: WindowsDriverInstallStrategy,
) -> crate::core::image::ImageDriverRevision {
    use crate::application::windows_servicing::plan_driver_revision_with_scope;
    let packages = vec![realtek_package()];
    let scope = assignment_preparation_scope(&packages, inventory, strategy).unwrap();
    plan_driver_revision_with_scope(
        "source",
        "source-snapshot",
        &scope.package_ids,
        strategy,
        &scope.boot_nic_ids,
        &boot_arm_policy_digest(&scope.boot_arm),
    )
}

/// Image state for the plan tests: one installed Realtek adapter from the
/// capture machine, so the plan has a network-class key to bind to. Neither
/// test client's own PCI location is in the image.
fn image_with_donor_adapter() -> WindowsBootInventory {
    let donor = "ven_10ec&dev_8125&subsys_b0021f4c&rev_05";
    let instance = format!("{donor}\\4&d1e2f3a4&0&30");
    let mut enum_pci_services = std::collections::BTreeMap::new();
    enum_pci_services.insert(instance.clone(), ["rt640x64".to_string()].into());
    let mut enum_pci_driver_classes = std::collections::BTreeMap::new();
    enum_pci_driver_classes.insert(
        instance.clone(),
        "{4d36e972-e325-11ce-bfc1-08002be10318}\\0001".to_string(),
    );
    WindowsBootInventory {
        active_control_set: "ControlSet001".into(),
        native_nic_services: vec!["rt640x64".into()],
        selected_nic_services: vec!["rt640x64".into()],
        existing_services: vec!["rt640x64".into(), "iScsiPrt".into(), "Tcpip".into()],
        driver_services: vec!["rt640x64".into(), "iScsiPrt".into()],
        driver_boot_flags: Default::default(),
        netadaptercx_nic_services: Default::default(),
        netadaptercx_has_group: false,
        hive_dirty: false,
        msiscsi_image_path: None,
        wfp_lwf_start: None,
        wfp_lwf_start_override: None,
        enum_pci_devices: vec![donor.into()],
        // The capture machine's PCI location, which is neither test
        // client's own instance.
        enum_pci_instance_paths: vec![instance],
        enum_pci_services,
        enum_pci_driver_classes,
        critical_device_database: Vec::new(),
    }
}

/// Staged registry changes the strategy's worker would write for one
/// client, built from that client's own preparation scope.
fn staged_identity_changes(
    inventory: &AssignmentBootInventory,
    strategy: WindowsDriverInstallStrategy,
) -> Vec<RegistryArmChange> {
    let packages = vec![realtek_package()];
    let scope = assignment_preparation_scope(&packages, inventory, strategy).unwrap();
    build_windows_boot_arm_plan(&image_with_donor_adapter(), &scope.boot_arm)
        .unwrap()
        .changes
}

fn staged_instance_keys(changes: &[RegistryArmChange]) -> Vec<String> {
    changes
        .iter()
        .filter(|change| change.key.contains("\\Enum\\PCI\\"))
        .map(|change| change.key.to_ascii_lowercase())
        .collect()
}

#[test]
fn boot_binding_prefers_the_matching_board_and_revision_over_a_generic_package() {
    let mut generic = realtek_package();
    generic.id = "a-generic".into();
    let mut board = realtek_package();
    board.id = "z-board".into();
    board.hardware_ids = vec![format!("{REALTEK_IDS}&SUBSYS_B0021F4C&REV_05")];
    board.compatible_ids.clear();
    board.service_name = Some("boardnic".into());
    let packages = [generic, board];
    let mut inventory = client_inventory(REALTEK_INSTANCE_A);
    inventory.boot_nic_ids = vec![
        packages[1].hardware_ids[0].clone(),
        format!("{REALTEK_IDS}&SUBSYS_B0021F4C"),
    ];
    let scope = assignment_preparation_scope(
        &packages,
        &inventory,
        WindowsDriverInstallStrategy::NexbootBootTime,
    )
    .unwrap();
    assert_eq!(
        scope.boot_arm.critical_device_boot_nics[0].service,
        "boardnic"
    );
    inventory.boot_nic_ids[0] = inventory.boot_nic_ids[0].replace("REV_05", "REV_06");
    inventory.boot_nic_instance_ids[0] = REALTEK_INSTANCE_A.replace("REV_05", "REV_06");
    let fallback = assignment_preparation_scope(
        &packages,
        &inventory,
        WindowsDriverInstallStrategy::NexbootBootTime,
    )
    .unwrap();
    assert_eq!(fallback.package_ids, ["a-generic"]);
    assert_eq!(
        fallback.boot_arm.critical_device_boot_nics[0].service,
        "rt640x64"
    );
}

#[test]
fn clients_that_share_a_nic_family_get_distinct_prepared_revisions() {
    let packages = vec![realtek_package()];
    let client_a = assignment_preparation_scope(
        &packages,
        &client_inventory(REALTEK_INSTANCE_A),
        WindowsDriverInstallStrategy::NexbootBootTime,
    )
    .unwrap();
    let client_b = assignment_preparation_scope(
        &packages,
        &client_inventory(REALTEK_INSTANCE_B),
        WindowsDriverInstallStrategy::NexbootBootTime,
    )
    .unwrap();

    // Same driver family, same package set, same hardware IDs.
    assert_eq!(client_a.package_ids, client_b.package_ids);
    assert_eq!(client_a.boot_nic_ids, client_b.boot_nic_ids);
    // Each scope carries its own machine identity.
    assert_eq!(
        client_a.boot_arm.expected_boot_nic_instances,
        vec![REALTEK_INSTANCE_A.to_string()]
    );
    assert_eq!(
        client_b.boot_arm.expected_boot_nic_instances,
        vec![REALTEK_INSTANCE_B.to_string()]
    );
    assert!(boot_arm_policy_digest(&client_a.boot_arm).contains("nic_instances=pci\\ven_10ec"));
    assert_ne!(
        boot_arm_policy_digest(&client_a.boot_arm),
        boot_arm_policy_digest(&client_b.boot_arm),
        "the client's own device instance must be part of the boot contract"
    );

    for strategy in [
        WindowsDriverInstallStrategy::NexbootBootTime,
        WindowsDriverInstallStrategy::OfflineDism,
    ] {
        let revision_a = planned_revision(&client_inventory(REALTEK_INSTANCE_A), strategy);
        let revision_b = planned_revision(&client_inventory(REALTEK_INSTANCE_B), strategy);
        assert_ne!(
            revision_a.driver_set_hash, revision_b.driver_set_hash,
            "two clients on one image must not share an armed revision ({strategy:?})"
        );
    }
}

/// Both preparation strategies must hand the client a revision that stages
/// that client's own device instance. The assertion reads the registry
/// changes the strategy's worker would write, not only the revision hash.
#[test]
fn both_strategies_stage_each_clients_own_device_instance() {
    // The instance path already carries the `PCI\` bus prefix.
    let instance_a = format!(
        "controlset001\\enum\\pci\\{}",
        REALTEK_INSTANCE_A
            .strip_prefix("PCI\\")
            .unwrap()
            .to_ascii_lowercase()
    );
    let instance_b = format!(
        "controlset001\\enum\\pci\\{}",
        REALTEK_INSTANCE_B
            .strip_prefix("PCI\\")
            .unwrap()
            .to_ascii_lowercase()
    );
    for strategy in [
        WindowsDriverInstallStrategy::NexbootBootTime,
        WindowsDriverInstallStrategy::OfflineDism,
    ] {
        let changes_a = staged_identity_changes(&client_inventory(REALTEK_INSTANCE_A), strategy);
        let changes_b = staged_identity_changes(&client_inventory(REALTEK_INSTANCE_B), strategy);
        let keys_a = staged_instance_keys(&changes_a);
        let keys_b = staged_instance_keys(&changes_b);
        assert!(
            keys_a.iter().any(|key| key.ends_with(&instance_a)),
            "{strategy:?} did not stage client A's device instance: {keys_a:?}"
        );
        assert!(
            !keys_a.iter().any(|key| key.ends_with(&instance_b)),
            "{strategy:?} staged another client's device instance for A"
        );
        assert!(
            keys_b.iter().any(|key| key.ends_with(&instance_b)),
            "{strategy:?} did not stage client B's device instance: {keys_b:?}"
        );
        assert!(
            !keys_b.iter().any(|key| key.ends_with(&instance_a)),
            "{strategy:?} staged another client's device instance for B"
        );
        // The staged instance carries the driver binding that makes it
        // bootable, taken from the image's own installed adapter.
        for changes in [&changes_a, &changes_b] {
            let names: Vec<&str> = changes
                .iter()
                .filter(|change| change.key.contains("\\Enum\\PCI\\"))
                .map(|change| change.name.as_str())
                .collect();
            assert!(names.contains(&"HardwareID"), "{names:?}");
            assert!(names.contains(&"Service"), "{names:?}");
            assert!(names.contains(&"ClassGUID"), "{names:?}");
            assert!(names.contains(&"Driver"), "{names:?}");
        }
    }
}

/// `offline_dism` must refuse an image that has no installed adapter to
/// bind the client's instance to, instead of publishing a revision that
/// cannot start that NIC before the iSCSI root.
#[test]
fn offline_dism_refuses_an_image_without_a_driver_binding_for_the_instance() {
    let packages = vec![realtek_package()];
    let mut image = image_with_donor_adapter();
    image.enum_pci_services.clear();
    image.enum_pci_driver_classes.clear();
    image.enum_pci_devices.clear();
    image.enum_pci_instance_paths.clear();

    let scope = assignment_preparation_scope(
        &packages,
        &client_inventory(REALTEK_INSTANCE_A),
        WindowsDriverInstallStrategy::OfflineDism,
    )
    .unwrap();
    assert!(scope.boot_arm.require_boot_nic_identity);
    let error = build_windows_boot_arm_plan(&image, &scope.boot_arm).unwrap_err();
    assert!(
        format!("{error:#}").contains("no installed rt640x64 adapter"),
        "{error:#}"
    );

    // The WinPE adaptation strategy writes the identity from the live
    // adapter, so it plans without a donor instead of failing.
    let scope = assignment_preparation_scope(
        &packages,
        &client_inventory(REALTEK_INSTANCE_A),
        WindowsDriverInstallStrategy::NexbootBootTime,
    )
    .unwrap();
    assert!(!scope.boot_arm.require_boot_nic_identity);
    assert!(scope.boot_arm.require_boot_nic_binding);
    assert!(build_windows_boot_arm_plan(&image, &scope.boot_arm).is_ok());
}

/// A client with no recorded device instance must get an actionable
/// failure, never a driver-family-only revision.
#[test]
fn preparation_refuses_a_client_without_a_recorded_device_instance() {
    let packages = vec![realtek_package()];
    let mut inventory = client_inventory(REALTEK_INSTANCE_A);
    inventory.boot_nic_instance_ids.clear();
    for strategy in [
        WindowsDriverInstallStrategy::NexbootBootTime,
        WindowsDriverInstallStrategy::OfflineDism,
    ] {
        let error = assignment_preparation_scope(&packages, &inventory, strategy).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("no Boot NIC device instance is recorded")
                && message.contains("WinPE inventory boot"),
            "{message}"
        );
    }
}

#[test]
fn preparation_refuses_another_clients_device_instance() {
    let packages = vec![realtek_package()];
    let mut inventory = client_inventory(REALTEK_INSTANCE_A);
    inventory.boot_nic_instance_ids = vec!["PCI\\VEN_8086&DEV_15F3\\3&11583659&0&FE".to_string()];
    let error = assignment_preparation_scope(
        &packages,
        &inventory,
        WindowsDriverInstallStrategy::OfflineDism,
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("does not match any armed Boot NIC hardware ID"),
        "{error:#}"
    );
}

#[test]
fn preparation_requires_a_driver_package_for_the_assigning_client() {
    let packages = vec![realtek_package()];
    let mut inventory = client_inventory(REALTEK_INSTANCE_A);
    inventory.boot_nic_ids = vec!["PCI\\VEN_9999&DEV_9999".to_string()];
    let error = assignment_preparation_scope(
        &packages,
        &inventory,
        WindowsDriverInstallStrategy::OfflineDism,
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("VEN_9999&DEV_9999"),
        "{error:#}"
    );
}

/// The hash scope orders and normalizes IDs so a re-read of the same
/// inventory is stable, and a changed adapter or policy is not.
#[test]
fn prepared_revision_is_scoped_to_the_shared_boot_nic_set() {
    use crate::application::windows_servicing::plan_driver_revision_with_scope;
    use crate::infrastructure::pxe::WindowsDriverInstallStrategy;

    let packages = vec!["realtek".to_string()];
    let first = plan_driver_revision_with_scope(
        "img",
        "snap",
        &packages,
        WindowsDriverInstallStrategy::OfflineDism,
        &[
            "PCI\\VEN_8086&DEV_15F3".into(),
            "PCI\\VEN_10EC&DEV_8125&SUBSYS_7D991462&REV_05".into(),
            "PCI\\VEN_10EC&DEV_8125".into(),
        ],
        "",
    );
    let same = plan_driver_revision_with_scope(
        "img",
        "snap",
        &packages,
        WindowsDriverInstallStrategy::OfflineDism,
        &[
            "pci\\ven_10ec&dev_8125".into(),
            "PCI\\VEN_10EC&DEV_8125&SUBSYS_7D991462&REV_05".into(),
            "PCI\\VEN_8086&DEV_15F3".into(),
        ],
        "",
    );
    let other = plan_driver_revision_with_scope(
        "img",
        "snap",
        &packages,
        WindowsDriverInstallStrategy::OfflineDism,
        &["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".into()],
        "",
    );
    let other_policy = plan_driver_revision_with_scope(
        "img",
        "snap",
        &packages,
        WindowsDriverInstallStrategy::OfflineDism,
        &[
            "PCI\\VEN_10EC&DEV_8125&SUBSYS_7D991462&REV_05".into(),
            "PCI\\VEN_10EC&DEV_8125".into(),
        ],
        "disk_timeout=1;task_offload=1;crash_dump=0;paging_files=0;wfp_lwf=1;cddb=",
    );
    assert_eq!(first.driver_set_hash, same.driver_set_hash);
    assert_ne!(first.driver_set_hash, other.driver_set_hash);
    assert_ne!(
        first.driver_set_hash, other_policy.driver_set_hash,
        "a different boot-arm policy must not reuse the same revision"
    );
}

#[test]
fn assignment_arms_multiple_client_boot_nics_in_one_image() {
    let packages: Vec<NetworkDriverPackage> = serde_json::from_value(serde_json::json!([
        {
            "id": "realtek",
            "name": "Realtek",
            "service_name": "rt640x64",
            "inf_files": ["rt640x64.inf"],
            "architectures": ["x64"],
            "hardware_ids": ["PCI\\VEN_10EC&DEV_8125"],
            "compatible_ids": ["PCI\\VEN_10EC&DEV_8125"],
            "catalog_files": ["rt640x64.cat"],
            "imported_at": "2026-01-01T00:00:00Z"
        },
        {
            "id": "intel",
            "name": "Intel",
            "service_name": "e2fexpress",
            "inf_files": ["e2fexpress.inf"],
            "architectures": ["x64"],
            "hardware_ids": ["PCI\\VEN_8086&DEV_15F3"],
            "catalog_files": ["e2fexpress.cat"],
            "imported_at": "2026-01-01T00:00:00Z"
        }
    ]))
    .unwrap();
    let groups = vec![
        vec![
            "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05".to_string(),
            "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C".to_string(),
            "PCI\\VEN_10EC&DEV_8125".to_string(),
        ],
        vec!["PCI\\VEN_8086&DEV_15F3".to_string()],
    ];
    let selected = vec!["intel".to_string(), "realtek".to_string()];
    let config = boot_arm_config_for_nics(&packages, &selected, &groups).unwrap();
    assert_eq!(config.expected_boot_nic_groups.len(), 2);
    assert!(config.require_boot_nic_binding);
    assert!(
        config.disable_task_offload,
        "assignments must service with TCP task offload disabled"
    );
    assert!(
        config.stabilize_nic_driver_defaults,
        "assignments must service NIC stability defaults"
    );
    assert_eq!(config.critical_device_boot_nics.len(), 2);
    assert!(config
        .critical_device_boot_nics
        .iter()
        .any(|entry| entry.service == "rt640x64"
            && entry
                .hardware_ids
                .contains(&"PCI\\VEN_10EC&DEV_8125".to_string())
            && entry.hardware_ids.len() == 3));
    assert!(config
        .critical_device_boot_nics
        .iter()
        .any(|entry| entry.service == "e2fexpress"
            && entry.hardware_ids == ["PCI\\VEN_8086&DEV_15F3"]));
    let mut duplicate_groups = groups.clone();
    duplicate_groups.push(groups[0].clone());
    let deduplicated = boot_arm_config_for_nics(&packages, &selected, &duplicate_groups).unwrap();
    assert_eq!(
        deduplicated.expected_boot_nic_groups,
        config.expected_boot_nic_groups
    );
    assert_eq!(
        crate::infrastructure::pxe::boot_arm_policy_digest(&deduplicated),
        crate::infrastructure::pxe::boot_arm_policy_digest(&config)
    );

    let instance_id = "PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05\\4&11583659&0&10";
    let critical = critical_device_for_boot_nic(
        &packages,
        &["realtek".to_string()],
        &[instance_id.to_string()],
    )
    .unwrap();
    assert!(!critical.hardware_ids[0].contains("11583659"));
    let adaptation = boot_arm_config_for_nics(
        &packages,
        &["realtek".to_string()],
        &[vec![instance_id.to_string()]],
    )
    .unwrap();
    assert_eq!(
        adaptation.expected_boot_nic_ids,
        vec!["PCI\\VEN_10EC&DEV_8125&SUBSYS_B0021F4C&REV_05"]
    );

    let mut subsystem_only = packages;
    subsystem_only[0].hardware_ids = vec![groups[0][1].clone()];
    let critical = critical_device_for_boot_nic(&subsystem_only, &selected, &groups[0]).unwrap();
    assert_eq!(critical.hardware_ids, groups[0]);

    subsystem_only[0].compatible_ids.clear();
    let critical = critical_device_for_boot_nic(&subsystem_only, &selected, &groups[0]).unwrap();
    assert_eq!(critical.hardware_ids, groups[0][..2]);
}

#[test]
fn ambiguous_driver_service_metadata_never_maps_a_boot_nic_to_the_first_service() {
    let packages: Vec<NetworkDriverPackage> = serde_json::from_value(serde_json::json!([
        {
            "id":"combined", "name":"Combined NIC pack", "service_name":"net_a",
            "service_names":["net_a", "net_b"],
            "associated_service_names":["net_a", "net_b"],
            "inf_files":["combined.inf"], "architectures":["x64"],
            "hardware_ids":["PCI\\VEN_1234&DEV_0001", "PCI\\VEN_1234&DEV_0002"],
            "catalog_files":["combined.cat"], "imported_at":"2026-01-01T00:00:00Z"
        }
    ]))
    .unwrap();

    assert!(critical_device_for_boot_nic(
        &packages,
        &["combined".into()],
        &["PCI\\VEN_1234&DEV_0001".into()]
    )
    .is_none());
}

#[tokio::test]
async fn assignment_prefers_verified_client_report_to_stale_preboot_inventory() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE clients (id TEXT PRIMARY KEY, mac TEXT NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE windows_driver_reports (client_id TEXT, boot_nic_ids TEXT, architecture TEXT, boot_nic_instance_id TEXT, reported_at TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE windows_nic_inventory (mac TEXT, boot_nic_ids TEXT, architecture TEXT, boot_nic_instance_id TEXT, observed_at TEXT)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO clients (id, mac) VALUES ('client-1', '02:00:00:00:00:01')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO windows_driver_reports (client_id, boot_nic_ids, architecture, boot_nic_instance_id, reported_at) VALUES ('client-1', ?, 'x64', ?, ?)")
        .bind(serde_json::json!(["PCI\\VEN_1234&DEV_0002"]).to_string())
        .bind("PCI\\VEN_1234&DEV_0002\\3&11583659&0&FE")
        .bind("2026-12-10T08:00:00+00:00")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO windows_nic_inventory (mac, boot_nic_ids, architecture, observed_at) VALUES ('02:00:00:00:00:01', '[\"PCI\\\\VEN_1234&DEV_0001\"]', 'x64', ?)")
        .bind("2026-12-09T08:00:00+00:00")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO windows_nic_inventory (mac, boot_nic_ids, architecture) VALUES ('02:00:00:00:00:99', '[\"PCI\\\\VEN_9999&DEV_9999\"]', 'x64')")
        .execute(&pool)
        .await
        .unwrap();

    let inventory = load_assignment_boot_inventory(&pool, "02-00-00-00-00-01")
        .await
        .unwrap()
        .unwrap();

    assert_eq!(inventory.boot_nic_ids, vec!["PCI\\VEN_1234&DEV_0002"]);
    assert_eq!(inventory.architecture, "x64");
    // The verified report's own device instance travels with the
    // inventory, so preparation can arm this machine and not its family.
    assert_eq!(
        inventory.boot_nic_instance_ids,
        vec!["PCI\\VEN_1234&DEV_0002\\3&11583659&0&FE".to_string()]
    );

    let managed_inventory = load_managed_driver_inventory(&pool).await.unwrap();
    assert_eq!(managed_inventory.len(), 2);
    assert_eq!(managed_inventory[0].mac, "02:00:00:00:00:01");
    assert_eq!(
        managed_inventory[0].boot_nic_ids,
        vec!["PCI\\VEN_1234&DEV_0002"]
    );
    assert_eq!(managed_inventory[1].mac, "02:00:00:00:00:99");
    assert_eq!(
        managed_inventory[1].boot_nic_ids,
        vec!["PCI\\VEN_9999&DEV_9999"]
    );
}

/// A WinPE inventory captured after the last Windows report describes the
/// machine's current adapter and must win, or re-preparing after an
/// adapter change arms the old PCI location and fails at boot.
#[tokio::test]
async fn assignment_prefers_newer_preboot_inventory_to_stale_client_report() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE clients (id TEXT PRIMARY KEY, mac TEXT NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE windows_driver_reports (client_id TEXT, boot_nic_ids TEXT, architecture TEXT, boot_nic_instance_id TEXT, reported_at TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE windows_nic_inventory (mac TEXT, boot_nic_ids TEXT, architecture TEXT, boot_nic_instance_id TEXT, observed_at TEXT)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO clients (id, mac) VALUES ('client-1', '02:00:00:00:00:01')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO windows_driver_reports (client_id, boot_nic_ids, architecture, boot_nic_instance_id, reported_at) VALUES ('client-1', ?, 'x64', ?, ?)")
        .bind(serde_json::json!(["PCI\\VEN_1234&DEV_0001"]).to_string())
        .bind("PCI\\VEN_1234&DEV_0001\\3&11583659&0&AA")
        .bind("2026-12-09T08:00:00+00:00")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO windows_nic_inventory (mac, boot_nic_ids, architecture, boot_nic_instance_id, observed_at) VALUES ('02:00:00:00:00:01', ?, 'x64', ?, ?)")
        .bind(serde_json::json!(["PCI\\VEN_1234&DEV_0002"]).to_string())
        .bind("PCI\\VEN_1234&DEV_0002\\3&11583659&0&FE")
        .bind("2026-12-10T08:00:00+00:00")
        .execute(&pool)
        .await
        .unwrap();

    let inventory = load_assignment_boot_inventory(&pool, "02-00-00-00-00-01")
        .await
        .unwrap()
        .unwrap();

    assert_eq!(inventory.boot_nic_ids, vec!["PCI\\VEN_1234&DEV_0002"]);
    assert_eq!(
        inventory.boot_nic_instance_ids,
        vec!["PCI\\VEN_1234&DEV_0002\\3&11583659&0&FE".to_string()]
    );
}

/// Two clients that share one Windows image and one NIC family still get
/// separate revisions, because each revision carries that client's own PCI
/// location. Re-preparing one client must reuse its own revision and leave
/// the other client's revision untouched.
#[tokio::test]
async fn two_clients_on_one_image_get_separate_revisions_without_cross_invalidation() {
    two_clients_on_one_image_keep_separate_revisions(WindowsDriverInstallStrategy::NexbootBootTime)
        .await;
}

/// The same isolation must hold for `offline_dism`, which stages the
/// device instance from the image instead of from a live adapter.
#[tokio::test]
async fn two_clients_on_one_image_get_separate_revisions_offline_dism() {
    two_clients_on_one_image_keep_separate_revisions(WindowsDriverInstallStrategy::OfflineDism)
        .await;
}

async fn two_clients_on_one_image_keep_separate_revisions(strategy: WindowsDriverInstallStrategy) {
    use crate::application::windows_servicing::{
        ensure_managed_revision_with_scope, publish_managed_revision,
    };
    use crate::core::image::{DriverRevisionStatus, Image, ImageFormat, ImageKind, OsType};
    use crate::persistence::repositories::image::ImageRepository;

    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    let repository = ImageRepository::new(pool.clone());
    let now = chrono::Utc::now();
    for image in [
        Image {
            id: "source".into(),
            name: "tank/image/windows".into(),
            kind: ImageKind::Master,
            os_type: OsType::Windows,
            size_gb: 50,
            path: "/dev/zvol/tank/image/windows".into(),
            format: ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: None,
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: now,
            updated_at: now,
        },
        Image {
            id: "published".into(),
            name: "tank/image/published".into(),
            kind: ImageKind::Master,
            os_type: OsType::Windows,
            size_gb: 50,
            path: "/dev/zvol/tank/image/published".into(),
            format: ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: None,
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: now,
            updated_at: now,
        },
        Image {
            id: "published-snapshot".into(),
            name: "serviced-adaptation".into(),
            kind: ImageKind::Snapshot,
            os_type: OsType::Windows,
            size_gb: 50,
            path: "/dev/zvol/tank/image/published".into(),
            format: ImageFormat::Raw,
            status: "ready".into(),
            description: None,
            parent_id: Some("published".into()),
            source_snapshot: None,
            checksum: None,
            is_default: false,
            created_at: now,
            updated_at: now,
        },
    ] {
        repository.insert(&image).await.unwrap();
    }

    let packages = vec![realtek_package()];
    let client_a =
        assignment_preparation_scope(&packages, &client_inventory(REALTEK_INSTANCE_A), strategy)
            .unwrap();
    let client_b =
        assignment_preparation_scope(&packages, &client_inventory(REALTEK_INSTANCE_B), strategy)
            .unwrap();
    // Each client's worker stages its own device instance for this
    // strategy, so the published revision is valid for that machine.
    for (scope, instance) in [
        (&client_a, REALTEK_INSTANCE_A),
        (&client_b, REALTEK_INSTANCE_B),
    ] {
        let changes = build_windows_boot_arm_plan(&image_with_donor_adapter(), &scope.boot_arm)
            .unwrap()
            .changes;
        let keys = staged_instance_keys(&changes);
        // The instance path already carries the `PCI\` bus prefix.
        let own = format!(
            "controlset001\\enum\\pci\\{}",
            instance.strip_prefix("PCI\\").unwrap().to_ascii_lowercase()
        );
        let other = if instance == REALTEK_INSTANCE_A {
            REALTEK_INSTANCE_B
        } else {
            REALTEK_INSTANCE_A
        };
        let other = format!(
            "controlset001\\enum\\pci\\{}",
            other.strip_prefix("PCI\\").unwrap().to_ascii_lowercase()
        );
        assert!(keys.iter().any(|key| key.ends_with(&own)), "{keys:?}");
        assert!(!keys.iter().any(|key| key.ends_with(&other)), "{keys:?}");
    }
    let revision_a = ensure_managed_revision_with_scope(
        &pool,
        "source",
        "source-snapshot",
        &client_a.package_ids,
        strategy,
        &client_a.boot_nic_ids,
        &boot_arm_policy_digest(&client_a.boot_arm),
    )
    .await
    .unwrap();
    let revision_b = ensure_managed_revision_with_scope(
        &pool,
        "source",
        "source-snapshot",
        &client_b.package_ids,
        strategy,
        &client_b.boot_nic_ids,
        &boot_arm_policy_digest(&client_b.boot_arm),
    )
    .await
    .unwrap();
    assert_eq!(revision_a.status, DriverRevisionStatus::Preparing);
    assert_eq!(revision_b.status, DriverRevisionStatus::Preparing);
    assert_ne!(
        revision_a.id, revision_b.id,
        "clients at different PCI locations must not share a prepared revision"
    );
    assert_ne!(revision_a.driver_set_hash, revision_b.driver_set_hash);

    // Publish only client A's revision. It then reuses its own published
    // image, while client B stays a separate, still-preparing revision.
    publish_managed_revision(&pool, &revision_a.id, "published")
        .await
        .unwrap();
    let reprepared_a = ensure_managed_revision_with_scope(
        &pool,
        "source",
        "source-snapshot",
        &client_a.package_ids,
        strategy,
        &client_a.boot_nic_ids,
        &boot_arm_policy_digest(&client_a.boot_arm),
    )
    .await
    .unwrap();
    assert_eq!(reprepared_a.id, revision_a.id);
    assert_eq!(reprepared_a.status, DriverRevisionStatus::AwaitingTest);
    assert_eq!(
        reusable_revision_snapshot(&pool, &reprepared_a.id)
            .await
            .unwrap(),
        ("tank/image/published".into(), "serviced-adaptation".into())
    );

    let stored = repository.list_driver_revisions("source").await.unwrap();
    let stored_b = stored
        .iter()
        .find(|revision| revision.id == revision_b.id)
        .unwrap();
    assert_eq!(
        stored_b.status,
        DriverRevisionStatus::Preparing,
        "re-preparing client A must not complete or invalidate client B"
    );
    assert_eq!(stored_b.revision_image_id, None);
    assert_eq!(stored_b.driver_set_hash, revision_b.driver_set_hash);
    let found_b = repository
        .find_driver_revision_by_hash("source", "source-snapshot", &revision_b.driver_set_hash)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found_b.id, revision_b.id);
}
