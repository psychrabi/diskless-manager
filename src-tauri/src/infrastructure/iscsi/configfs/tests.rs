use super::{
    engine::Engine,
    fs::{ConfigFs, KernelFs},
    *,
};
use crate::infrastructure::iscsi::IscsiLunSpec;
use std::{
    cell::RefCell,
    collections::BTreeSet,
    path::{Path, PathBuf},
};

// Ordinary directories do not create kernel attributes. This adapter emulates
// only that behavior; path traversal, writes, symlinks and removal use real I/O.
struct FixtureFs {
    implicit: RefCell<BTreeSet<PathBuf>>,
    fail: RefCell<Option<String>>,
}
impl FixtureFs {
    fn new() -> Self {
        Self {
            implicit: RefCell::new(BTreeSet::new()),
            fail: RefCell::new(None),
        }
    }
    fn attribute(&self, path: PathBuf, value: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
                self.implicit.borrow_mut().insert(parent.to_owned());
            }
        }
        std::fs::write(&path, value)?;
        self.implicit.borrow_mut().insert(path);
        Ok(())
    }
    fn maybe_fail(&self, path: &Path) -> Result<()> {
        if self
            .fail
            .borrow()
            .as_ref()
            .is_some_and(|s| path.to_string_lossy().contains(s))
        {
            bail!("injected filesystem failure");
        }
        Ok(())
    }
}
impl ConfigFs for FixtureFs {
    fn exists(&self, path: &Path) -> Result<bool> {
        if path.starts_with("/dev/zvol") {
            Ok(true)
        } else {
            KernelFs.exists(path)
        }
    }
    fn entries(&self, path: &Path) -> Result<Vec<PathBuf>> {
        KernelFs.entries(path)
    }
    fn read(&self, path: &Path) -> Result<String> {
        KernelFs.read(path)
    }
    fn write(&self, path: &Path, value: &str) -> Result<()> {
        self.maybe_fail(path)?;
        if path.file_name().and_then(|s| s.to_str()) == Some("control")
            && value.starts_with("readonly=")
        {
            self.attribute(
                path.with_file_name("info"),
                &value.replace("readonly=", "readonly: "),
            )?;
        }
        if path.file_name().and_then(|s| s.to_str()) == Some("control")
            && value.starts_with("fd_dev_name=")
        {
            let info = path.with_file_name("info");
            let previous = std::fs::read_to_string(&info).unwrap_or_default();
            let path = value.trim_start_matches("fd_dev_name=");
            let size = previous
                .split("Size: ")
                .nth(1)
                .unwrap_or_default()
                .split_whitespace()
                .next()
                .unwrap_or("0");
            // LIO separates the path and size with two spaces.
            self.attribute(info, &format!("File: {path}  Size: {size}\n"))?;
        }
        if path.file_name().and_then(|s| s.to_str()) == Some("control")
            && value.starts_with("fd_dev_size=")
        {
            let info = path.with_file_name("info");
            let previous = std::fs::read_to_string(&info).unwrap_or_default();
            let device = previous
                .split("File: ")
                .nth(1)
                .unwrap_or_default()
                .split("  Size:")
                .next()
                .unwrap_or_default();
            self.attribute(
                info,
                &format!(
                    "File: {device}  Size: {}\n",
                    value.trim_start_matches("fd_dev_size=")
                ),
            )?;
        }
        KernelFs.write(path, value)
    }
    fn mkdir(&self, path: &Path) -> Result<()> {
        self.maybe_fail(path)?;
        KernelFs.mkdir(path)?;
        let name = path.file_name().unwrap().to_string_lossy();
        if name == "tpgt_1" {
            for dir in ["lun", "acls", "np"] {
                let directory = path.join(dir);
                std::fs::create_dir(&directory)?;
                self.implicit.borrow_mut().insert(directory);
            }
            for (attr, value) in [
                ("enable", "0"),
                ("dynamic_sessions", ""),
                ("attrib/authentication", "0"),
                ("attrib/generate_node_acls", "0"),
                ("attrib/cache_dynamic_acls", "0"),
                ("attrib/demo_mode_write_protect", "1"),
                ("auth/userid", ""),
                ("auth/password", ""),
            ] {
                self.attribute(path.join(attr), value)?;
            }
        } else if path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            == Some("iscsi")
        {
            for dir in ["param", "fabric_statistics"] {
                let directory = path.join(dir);
                std::fs::create_dir(&directory)?;
                self.implicit.borrow_mut().insert(directory);
            }
        } else if name.starts_with("iblock_") || name.starts_with("fileio_") {
            self.attribute(path.join("hba_info"), "")?;
            self.attribute(path.join("hba_mode"), "0")?;
        } else if path
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("iblock_")
            || path
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("fileio_")
        {
            for attr in [
                "udev_path",
                "control",
                "info",
                "enable",
                "wwn/vpd_unit_serial",
            ] {
                self.attribute(path.join(attr), "")?;
            }
        } else if path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            == Some("acls")
        {
            for attr in ["auth/userid", "auth/password"] {
                self.attribute(path.join(attr), "")?;
            }
            self.attribute(path.join("attrib/nopin_response_timeout"), "30")?;
            self.attribute(path.join("info"), "No active iSCSI Session")?;
        } else if name.starts_with("lun_") {
            self.attribute(path.join("write_protect"), "0")?;
        }
        Ok(())
    }
    fn rmdir(&self, path: &Path) -> Result<()> {
        self.maybe_fail(path)?;
        let mut children: Vec<_> = self
            .implicit
            .borrow()
            .iter()
            .filter(|p| p.starts_with(path) && *p != path)
            .cloned()
            .collect();
        children.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        for child in children {
            if child.is_dir() {
                std::fs::remove_dir(&child)?;
            } else {
                std::fs::remove_file(&child)?;
            }
            self.implicit.borrow_mut().remove(&child);
        }
        KernelFs.rmdir(path)
    }
    fn link(&self, source: &Path, destination: &Path) -> Result<()> {
        self.maybe_fail(destination)?;
        KernelFs.link(source, destination)
    }
    fn link_target(&self, path: &Path) -> Result<Option<PathBuf>> {
        KernelFs.link_target(path)
    }
    fn unlink(&self, path: &Path) -> Result<()> {
        self.maybe_fail(path)?;
        KernelFs.unlink(path)
    }
    fn is_block(&self, path: &Path) -> Result<bool> {
        Ok(path.starts_with("/dev/zvol/"))
    }
}

fn fixture() -> (tempfile::TempDir, Engine<FixtureFs>, IscsiTargetSpec) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("iscsi")).unwrap();
    std::fs::create_dir(dir.path().join("core")).unwrap();
    let engine = Engine::new(FixtureFs::new(), dir.path().into());
    let spec = IscsiTargetSpec::with_luns(
        "iqn.2024-01.com.diskless:test",
        vec![
            IscsiLunSpec::new(0, "block_test", "/dev/zvol/diskless/test"),
            IscsiLunSpec::new(1, "game_test", "/dev/zvol/diskless/game"),
        ],
    )
    .unwrap();
    (dir, engine, spec)
}

#[test]
fn named_acl_chap_survives_promotion_and_rotation() {
    let (dir, engine, mut spec) = fixture();
    spec.chap = Some(ChapCredentials {
        username: "chap-test".into(),
        password: "syntheticsecret1".into(),
    });
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    let tpg = dir
        .path()
        .join("iscsi/iqn.2024-01.com.diskless:test/tpgt_1");
    std::fs::write(tpg.join("dynamic_sessions"), "active session\n").unwrap();
    for initiator in ["iqn.test:first", "iqn.test:second"] {
        spec.initiator_iqn = Some(initiator.into());
        engine
            .execute(Operation::EnsureAcl(spec.clone()), &mut || Ok(()))
            .unwrap();
        let acl = tpg.join("acls").join(initiator);
        assert_eq!(
            std::fs::read_to_string(acl.join("auth/userid")).unwrap(),
            "chap-test"
        );
        assert_eq!(
            std::fs::read_to_string(acl.join("auth/password")).unwrap(),
            "syntheticsecret1"
        );
    }
    let rotated = ChapCredentials {
        username: "chap-test".into(),
        password: "syntheticsecret2".into(),
    };
    engine
        .execute(
            Operation::SetChap {
                target: spec.target_iqn.clone(),
                chap: Some(rotated),
            },
            &mut || Ok(()),
        )
        .unwrap();
    for directory in [
        &tpg,
        &tpg.join("acls/iqn.test:first"),
        &tpg.join("acls/iqn.test:second"),
    ] {
        assert_eq!(
            std::fs::read_to_string(directory.join("auth/password")).unwrap(),
            "syntheticsecret2"
        );
    }
    assert_eq!(
        std::fs::read_to_string(tpg.join("dynamic_sessions")).unwrap(),
        "active session\n"
    );
    assert_eq!(
        std::fs::read_to_string(tpg.join("attrib/generate_node_acls")).unwrap(),
        "0"
    );
    engine
        .execute(
            Operation::SetChap {
                target: spec.target_iqn,
                chap: None,
            },
            &mut || Ok(()),
        )
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(tpg.join("attrib/authentication")).unwrap(),
        "0"
    );
}

#[test]
fn named_acl_on_active_target_refuses_unnamed_initiators() {
    let (dir, engine, mut spec) = fixture();
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    spec.initiator_iqn = Some("iqn.2026-01.client:client.pc001".into());
    let tpg = dir
        .path()
        .join("iscsi/iqn.2024-01.com.diskless:test/tpgt_1");
    std::fs::write(tpg.join("dynamic_sessions"), "active session\n").unwrap();
    // Targets provisioned by earlier releases admitted every initiator.
    for attribute in ["generate_node_acls", "cache_dynamic_acls"] {
        std::fs::write(tpg.join("attrib").join(attribute), "1").unwrap();
    }
    engine
        .execute(Operation::EnsureAcl(spec.clone()), &mut || Ok(()))
        .unwrap();
    let acl = tpg.join("acls/iqn.2026-01.client:client.pc001");
    assert!(acl.join("lun_0/diskless").is_symlink());
    assert!(acl.join("lun_1/diskless").is_symlink());
    for attribute in ["generate_node_acls", "cache_dynamic_acls"] {
        assert_eq!(
            std::fs::read_to_string(tpg.join("attrib").join(attribute)).unwrap(),
            "0"
        );
    }
    assert_eq!(
        std::fs::read_to_string(tpg.join("dynamic_sessions")).unwrap(),
        "active session\n"
    );
    // An ACL created before this setting existed is updated on the next ensure.
    let timeout = acl.join("attrib/nopin_response_timeout");
    assert_eq!(std::fs::read_to_string(&timeout).unwrap(), "5");
    std::fs::write(&timeout, "30").unwrap();
    engine
        .execute(Operation::EnsureAcl(spec), &mut || Ok(()))
        .unwrap();
    assert_eq!(std::fs::read_to_string(&timeout).unwrap(), "5");
    assert!(engine
        .execute(
            Operation::Create(IscsiTargetSpec::new(
                "iqn.2024-01.com.diskless:test",
                "block_test",
                "/dev/zvol/diskless/test",
                0
            )),
            &mut || Ok(())
        )
        .is_err());
}

#[test]
fn only_chap_service_targets_admit_unnamed_initiators() {
    let chap = ChapCredentials {
        username: "servicing-test".into(),
        password: "syntheticsecret1".into(),
    };
    let client = || Some("iqn.2026-01.client:client.pc001".to_owned());
    for (initiator, chap, expected) in [
        (None, Some(chap.clone()), "1"),
        (None, None, "0"),
        (client(), Some(chap), "0"),
        (client(), None, "0"),
    ] {
        let (dir, engine, mut spec) = fixture();
        spec.initiator_iqn = initiator;
        spec.chap = chap;
        engine
            .execute(Operation::Create(spec), &mut || Ok(()))
            .unwrap();
        let attributes = dir
            .path()
            .join("iscsi/iqn.2024-01.com.diskless:test/tpgt_1/attrib");
        for attribute in ["generate_node_acls", "cache_dynamic_acls"] {
            assert_eq!(
                std::fs::read_to_string(attributes.join(attribute)).unwrap(),
                expected
            );
        }
    }
}

#[test]
fn failed_named_acl_mapping_keeps_promoted_live_acl_for_retry() {
    let (dir, engine, mut spec) = fixture();
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    spec.initiator_iqn = Some("iqn.2026-01.client:client.pc001".into());
    let tpg = dir
        .path()
        .join("iscsi/iqn.2024-01.com.diskless:test/tpgt_1");
    std::fs::write(tpg.join("dynamic_sessions"), "active session\n").unwrap();
    std::fs::write(tpg.join("attrib/generate_node_acls"), "1").unwrap();
    *engine.fs.fail.borrow_mut() = Some("lun_1/write_protect".into());
    assert!(engine
        .execute(Operation::EnsureAcl(spec.clone()), &mut || Ok(()))
        .is_err());
    let acl = tpg.join("acls/iqn.2026-01.client:client.pc001");
    assert!(
        acl.exists(),
        "live ACL must never be deleted during rollback"
    );
    assert_eq!(
        std::fs::read_to_string(tpg.join("attrib/generate_node_acls")).unwrap(),
        "1",
        "an incomplete client ACL must not lock the client out"
    );
    assert_eq!(
        std::fs::read_to_string(tpg.join("dynamic_sessions")).unwrap(),
        "active session\n"
    );
    *engine.fs.fail.borrow_mut() = None;
    engine
        .execute(Operation::EnsureAcl(spec), &mut || Ok(()))
        .unwrap();
    assert!(acl.join("lun_1/diskless").is_symlink());
}

#[test]
fn fileio_iso_is_mapped_readonly_and_dynamic_acls_are_write_protected() {
    let (dir, engine, mut spec) = fixture();
    let iso = dir.path().join("installer.iso");
    std::fs::write(&iso, b"test iso").unwrap();
    spec.luns = vec![
        IscsiLunSpec::new(0, "block_test", "/dev/zvol/diskless/test"),
        IscsiLunSpec::readonly_file(1, "installer_iso", &iso),
    ];
    spec.initiator_iqn = Some("iqn.test:client".into());

    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();

    let core = dir.path().join("core");
    let fileio = std::fs::read_dir(core)
        .unwrap()
        .map(Result::unwrap)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("fileio_")
        })
        .unwrap();
    let info = std::fs::read_to_string(fileio.join("installer_iso/info")).unwrap();
    assert!(info.contains(iso.to_str().unwrap()));
    assert!(info.contains("Size: 8"));
    let tpg = dir
        .path()
        .join("iscsi/iqn.2024-01.com.diskless:test/tpgt_1");
    assert_eq!(
        std::fs::read_to_string(tpg.join("attrib/demo_mode_write_protect")).unwrap(),
        "0"
    );
    assert_eq!(
        std::fs::read_to_string(tpg.join("acls/iqn.test:client/lun_1/write_protect")).unwrap(),
        "1"
    );
    assert_eq!(std::fs::read(&iso).unwrap(), b"test iso");
}

#[test]
fn named_file_lun_inspection_rejects_missing_wrong_or_writable_mappings() {
    use std::os::unix::fs::symlink;
    for scenario in [
        "valid",
        "missing",
        "wrong_lun",
        "wrong_backstore",
        "writable",
    ] {
        let (dir, engine, mut spec) = fixture();
        let iso = dir.path().join("installer.iso");
        std::fs::write(&iso, b"test iso").unwrap();
        spec.luns = vec![
            IscsiLunSpec::new(0, "block_test", "/dev/zvol/diskless/test"),
            IscsiLunSpec::readonly_file(1, "installer_iso", &iso),
        ];
        spec.initiator_iqn = Some("iqn.test:client".into());
        engine
            .execute(Operation::Create(spec.clone()), &mut || Ok(()))
            .unwrap();
        let tpg = dir
            .path()
            .join("iscsi/iqn.2024-01.com.diskless:test/tpgt_1");
        let mapping = tpg.join("acls/iqn.test:client/lun_1");
        if scenario == "missing" {
            std::fs::remove_dir_all(&mapping).unwrap();
        } else if scenario == "writable" {
            std::fs::write(mapping.join("write_protect"), "0").unwrap();
        } else if scenario == "wrong_lun" {
            std::fs::remove_file(mapping.join("diskless")).unwrap();
            symlink(tpg.join("lun/lun_0"), mapping.join("diskless")).unwrap();
        } else if scenario == "wrong_backstore" {
            let other = dir.path().join("core/fileio_9/other");
            std::fs::create_dir_all(&other).unwrap();
            std::fs::write(other.join("info"), "File: /tmp/other.iso  Size: 10").unwrap();
            let lun = tpg.join("lun/lun_1");
            std::fs::remove_file(lun.join("diskless")).unwrap();
            symlink(other, lun.join("diskless")).unwrap();
        }
        let result = engine.execute(Operation::VerifyFileMappings(spec), &mut || Ok(()));
        assert_eq!(result.is_ok(), scenario == "valid", "{scenario}");
    }
}

#[test]
fn block_only_reconcile_keeps_dynamic_acls_protected_while_fileio_lun_remains() {
    let (dir, engine, mut spec) = fixture();
    let iso = dir.path().join("installer.iso");
    std::fs::write(&iso, b"test iso").unwrap();
    spec.luns = vec![
        IscsiLunSpec::new(0, "block_test", "/dev/zvol/diskless/test"),
        IscsiLunSpec::readonly_file(1, "installer_iso", &iso),
    ];
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();

    spec.luns = vec![IscsiLunSpec::new(
        0,
        "block_test",
        "/dev/zvol/diskless/test",
    )];
    engine
        .execute(Operation::Create(spec), &mut || Ok(()))
        .unwrap();

    let attribute = dir
        .path()
        .join("iscsi/iqn.2024-01.com.diskless:test/tpgt_1/attrib/demo_mode_write_protect");
    assert_eq!(std::fs::read_to_string(attribute).unwrap(), "0");
}

#[test]
fn preexisting_acl_with_writable_fileio_mapping_fails_closed() {
    let (dir, engine, mut spec) = fixture();
    let iso = dir.path().join("installer.iso");
    std::fs::write(&iso, b"test iso").unwrap();
    spec.luns = vec![IscsiLunSpec::readonly_file(1, "installer_iso", &iso)];
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();

    let tpg = dir
        .path()
        .join("iscsi/iqn.2024-01.com.diskless:test/tpgt_1");
    let acl = tpg.join("acls/iqn.test:second");
    engine.fs.mkdir(&acl).unwrap();
    let mapping = acl.join("lun_1");
    engine.fs.mkdir(&mapping).unwrap();
    std::os::unix::fs::symlink(tpg.join("lun/lun_1"), mapping.join("diskless")).unwrap();
    std::fs::write(mapping.join("write_protect"), "0").unwrap();

    assert!(engine
        .execute(Operation::Create(spec), &mut || Ok(()))
        .is_err());
}

#[test]
fn fileio_rejects_symlinks_and_directories_before_target_creation() {
    let (dir, engine, mut spec) = fixture();
    let source = dir.path().join("source.iso");
    let link = dir.path().join("linked.iso");
    std::fs::write(&source, b"fake ISO").unwrap();
    std::os::unix::fs::symlink(&source, &link).unwrap();
    for path in [&link, dir.path()] {
        spec.luns = vec![IscsiLunSpec::readonly_file(1, "installer_iso", path)];
        assert!(engine
            .execute(Operation::Create(spec.clone()), &mut || Ok(()))
            .is_err());
        assert!(!dir
            .path()
            .join("iscsi/iqn.2024-01.com.diskless:test")
            .exists());
    }
}

#[test]
fn failed_fileio_acl_creation_rolls_back_lio_objects_without_deleting_iso() {
    let (dir, engine, mut spec) = fixture();
    let iso = dir.path().join("installer.iso");
    std::fs::write(&iso, b"fake ISO").unwrap();
    spec.luns = vec![IscsiLunSpec::readonly_file(1, "installer_iso", &iso)];
    spec.initiator_iqn = Some("iqn.test:client".into());
    *engine.fs.fail.borrow_mut() = Some("lun_1/write_protect".into());

    assert!(engine
        .execute(Operation::Create(spec), &mut || Ok(()))
        .is_err());
    assert_eq!(std::fs::read(&iso).unwrap(), b"fake ISO");
    assert!(std::fs::read_dir(dir.path().join("core"))
        .unwrap()
        .next()
        .is_none());
}

#[test]
fn named_acl_rejects_wrong_backstore_and_readonly_without_changing_live_target() {
    let (dir, engine, mut spec) = fixture();
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    spec.initiator_iqn = Some("iqn.2026-01.client:client.pc001".into());
    let tpg = dir
        .path()
        .join("iscsi/iqn.2024-01.com.diskless:test/tpgt_1");
    std::fs::write(tpg.join("dynamic_sessions"), "active session\n").unwrap();
    let correct = spec.clone();
    spec.luns[0].backstore = "other".into();
    assert!(engine
        .execute(Operation::EnsureAcl(spec.clone()), &mut || Ok(()))
        .is_err());
    assert!(!tpg.join("acls/iqn.2026-01.client:client.pc001").exists());
    spec = correct.clone();
    spec.luns[0].readonly = true;
    assert!(engine
        .execute(Operation::EnsureAcl(spec), &mut || Ok(()))
        .is_err());
    assert!(!tpg.join("acls/iqn.2026-01.client:client.pc001").exists());
    engine
        .execute(Operation::EnsureAcl(correct.clone()), &mut || Ok(()))
        .unwrap();
    std::fs::write(
        tpg.join("acls/iqn.2026-01.client:client.pc001/lun_0/write_protect"),
        "1",
    )
    .unwrap();
    assert!(engine
        .execute(Operation::EnsureAcl(correct), &mut || Ok(()))
        .is_err());
    assert_eq!(
        std::fs::read_to_string(tpg.join("dynamic_sessions")).unwrap(),
        "active session\n"
    );
}

#[test]
fn native_create_is_idempotent_and_preserves_existing_resources() {
    let (_dir, engine, spec) = fixture();
    let Reply::Created(created) = engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(created.luns_created, [0, 1]);
    assert_eq!(created.backstores_created, ["block_test", "game_test"]);
    let Reply::State(state) = engine
        .execute(Operation::Inspect(spec.clone()), &mut || {
            panic!("inspection must not save")
        })
        .unwrap()
    else {
        panic!()
    };
    assert!(state.is_ready());
    let Reply::Created(second) = engine
        .execute(Operation::Create(spec), &mut || Ok(()))
        .unwrap()
    else {
        panic!()
    };
    assert!(second.is_empty());
}

#[test]
fn failed_second_backstore_rolls_back_only_new_objects() {
    let (dir, engine, mut spec) = fixture();
    let game = spec.luns.pop().unwrap();
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    let original = dir
        .path()
        .join("core/iblock_0/block_test/wwn/vpd_unit_serial");
    let serial = std::fs::read_to_string(&original).unwrap();
    spec.luns.push(game);
    *engine.fs.fail.borrow_mut() = Some("game_test/enable".into());
    assert!(engine
        .execute(Operation::Create(spec), &mut || Ok(()))
        .is_err());
    assert_eq!(std::fs::read_to_string(original).unwrap(), serial);
    assert!(!dir.path().join("core/iblock_1").exists());
    assert!(dir
        .path()
        .join("iscsi/iqn.2024-01.com.diskless:test/tpgt_1/lun/lun_0/diskless")
        .exists());
}

#[test]
fn save_failure_rolls_back_created_resources_and_saves_rollback() {
    let (dir, engine, spec) = fixture();
    let mut saves = 0;
    let result = engine.execute(Operation::Create(spec), &mut || {
        saves += 1;
        if saves == 1 {
            bail!("save failure");
        }
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(saves, 2);
    assert_eq!(
        std::fs::read_dir(dir.path().join("core")).unwrap().count(),
        0
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("iscsi")).unwrap().count(),
        0
    );
}

#[test]
fn existing_wildcard_portal_satisfies_portal_requirement() {
    let (dir, engine, spec) = fixture();
    // Simulate targetcli's auto_add_default_portal on a pre-existing target.
    let tpg = dir
        .path()
        .join("iscsi")
        .join(&spec.target_iqn)
        .join("tpgt_1");
    std::fs::create_dir_all(tpg.join("np/[::0]:3260")).unwrap();
    std::fs::create_dir(tpg.join("lun")).unwrap();
    std::fs::write(tpg.join("dynamic_sessions"), "").unwrap();
    std::fs::create_dir(tpg.join("acls")).unwrap();
    for attr in [
        "attrib/authentication",
        "attrib/generate_node_acls",
        "attrib/cache_dynamic_acls",
        "attrib/demo_mode_write_protect",
        "auth/userid",
        "auth/password",
        "enable",
    ] {
        let path = tpg.join(attr);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }
    let Reply::Created(created) = engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap()
    else {
        panic!()
    };
    assert!(!created.portal_created);
    assert!(!tpg.join("np/0.0.0.0:3260").exists());
    let Reply::State(state) = engine
        .execute(Operation::Inspect(spec), &mut || {
            panic!("inspection must not save")
        })
        .unwrap()
    else {
        panic!()
    };
    assert!(state.portal_exists);
}

#[test]
fn save_delegates_persistence_to_caller() {
    let (_dir, engine, _spec) = fixture();
    let mut saves = 0;
    let reply = engine
        .execute(Operation::Save, &mut || {
            saves += 1;
            Ok(())
        })
        .unwrap();
    assert!(matches!(reply, Reply::Unit));
    assert_eq!(saves, 1);
}

#[test]
fn removing_missing_target_is_idempotent_and_persists_state() {
    let (_dir, engine, spec) = fixture();
    let mut saves = 0;
    let reply = engine
        .execute(
            Operation::RemoveTarget {
                target: spec.target_iqn,
            },
            &mut || {
                saves += 1;
                Ok(())
            },
        )
        .unwrap();

    assert!(matches!(reply, Reply::Unit));
    assert_eq!(saves, 1);
}

#[test]
fn traversal_and_device_escape_are_rejected_before_mutation() {
    let (dir, engine, spec) = fixture();
    for bad in ["../outside", "a/b", ".", "..", "bad\nname"] {
        let mut invalid = spec.clone();
        invalid.target_iqn = bad.into();
        assert!(engine
            .execute(Operation::Create(invalid), &mut || panic!())
            .is_err());
    }
    let mut invalid = spec;
    invalid.luns[0].block_device = "/dev/zvol/../../sda".into();
    assert!(engine
        .execute(Operation::Create(invalid), &mut || panic!())
        .is_err());
    assert_eq!(
        std::fs::read_dir(dir.path().join("iscsi")).unwrap().count(),
        0
    );
}

#[test]
fn mismatched_backstore_and_active_sessions_fail_closed() {
    let (dir, engine, spec) = fixture();
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    let mut invalid = spec.clone();
    invalid.luns[0].readonly = true;
    assert!(engine
        .execute(Operation::Create(invalid), &mut || Ok(()))
        .is_err());
    std::fs::write(
        dir.path()
            .join("iscsi")
            .join(&spec.target_iqn)
            .join("tpgt_1/dynamic_sessions"),
        "iqn.active",
    )
    .unwrap();
    assert!(engine
        .execute(
            Operation::RemoveOwned {
                target: spec.target_iqn,
                backstores: vec!["block_test".into()]
            },
            &mut || panic!()
        )
        .is_err());
    assert!(dir.path().join("core/iblock_0/block_test").exists());
}

#[test]
fn owned_removal_preserves_game_disk_and_target() {
    let (dir, engine, spec) = fixture();
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    engine
        .execute(
            Operation::RemoveOwned {
                target: spec.target_iqn.clone(),
                backstores: vec!["block_test".into()],
            },
            &mut || Ok(()),
        )
        .unwrap();
    assert!(!dir.path().join("core/iblock_0").exists());
    assert!(dir.path().join("core/iblock_1/game_test").exists());
    let Reply::Luns(luns) = engine
        .execute(
            Operation::List {
                target: spec.target_iqn,
            },
            &mut || panic!(),
        )
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(luns.len(), 1);
    assert_eq!(luns[0].backstore, "game_test");
}

#[test]
fn owned_removal_cleans_explicit_acl_mappings() {
    let (dir, engine, spec) = fixture();
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    let tpg = dir
        .path()
        .join("iscsi")
        .join(&spec.target_iqn)
        .join("tpgt_1");
    let acl_lun = tpg.join("acls/iqn.client/lun_0");
    std::fs::create_dir_all(&acl_lun).unwrap();
    std::fs::write(tpg.join("acls/iqn.client/info"), "No active iSCSI Session").unwrap();
    std::os::unix::fs::symlink(tpg.join("lun/lun_0"), acl_lun.join("diskless")).unwrap();

    engine
        .execute(
            Operation::RemoveOwned {
                target: spec.target_iqn.clone(),
                backstores: vec!["block_test".into()],
            },
            &mut || Ok(()),
        )
        .unwrap();

    assert!(!acl_lun.exists());
    assert!(tpg.join("acls/iqn.client").exists());
}

#[test]
fn partial_owned_removal_is_persisted_and_remaining_resources_are_retained() {
    let (dir, engine, spec) = fixture();
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    *engine.fs.fail.borrow_mut() = Some("block_test".into());
    let mut saves = 0;

    let result = engine.execute(
        Operation::RemoveOwned {
            target: spec.target_iqn.clone(),
            backstores: vec!["block_test".into()],
        },
        &mut || {
            saves += 1;
            Ok(())
        },
    );

    assert!(result.is_err());
    assert_eq!(saves, 1);
    assert!(dir.path().join("core/iblock_0/block_test").exists());
}

#[test]
#[ignore = "requires root, initialized LIO, and DISKLESS_TEST_ZVOL pointing to a disposable, unexported ZFS volume"]
fn real_lio_create_inspect_and_remove() {
    use std::io::Write;

    let device = std::env::var("DISKLESS_TEST_ZVOL").expect("set disposable test ZVOL");
    let name = format!("diskless_test_{}", uuid::Uuid::new_v4().simple());
    let mut spec =
        IscsiTargetSpec::new(format!("iqn.2024-01.com.diskless:{name}"), &name, device, 0);
    let mut iso = tempfile::NamedTempFile::new().unwrap();
    iso.write_all(b"synthetic installer media").unwrap();
    spec.luns
        .push(IscsiLunSpec::readonly_file(1, "installer_test", iso.path()));
    spec.initiator_iqn = Some("iqn.2026-01.client:client.selftest".into());
    spec.portal_address = "127.0.0.1".into();
    spec.portal_port = 43260;
    validate_spec(&spec).unwrap();
    let _lock = super::lock("/run/targetcli.lock").unwrap();
    let engine = Engine::new(KernelFs, ROOT.into());
    // Deliberately do not persist ephemeral integration-test resources.
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    engine
        .execute(Operation::VerifyFileMappings(spec.clone()), &mut || Ok(()))
        .unwrap();
    let inspected = engine.execute(Operation::Inspect(spec.clone()), &mut || Ok(()));
    let cleanup = engine.execute(
        Operation::RemoveOwned {
            target: spec.target_iqn.clone(),
            backstores: vec![name, "installer_test".into()],
        },
        &mut || Ok(()),
    );
    let removed = engine.execute(
        Operation::RemoveTarget {
            target: spec.target_iqn,
        },
        &mut || Ok(()),
    );
    cleanup.unwrap();
    removed.unwrap();
    let Reply::State(state) = inspected.unwrap() else {
        panic!()
    };
    assert!(state.is_ready());
}

#[test]
fn target_removal_allows_kernel_attributes_but_preserves_other_portal_groups() {
    let (dir, engine, spec) = fixture();
    engine
        .execute(Operation::Create(spec.clone()), &mut || Ok(()))
        .unwrap();
    let target = dir.path().join("iscsi").join(&spec.target_iqn);
    assert!(target.join("fabric_statistics").exists());
    std::fs::create_dir(target.join("tpgt_2")).unwrap();
    assert!(engine
        .execute(
            Operation::RemoveTarget {
                target: spec.target_iqn.clone()
            },
            &mut || Ok(())
        )
        .is_err());
    assert!(target.join("tpgt_1").exists());
    std::fs::remove_dir(target.join("tpgt_2")).unwrap();
    engine
        .execute(
            Operation::RemoveTarget {
                target: spec.target_iqn,
            },
            &mut || Ok(()),
        )
        .unwrap();
    assert!(!target.exists());
}

#[test]
fn hidden_cli_rejects_malformed_oversized_and_wrong_version_requests() {
    let malformed = b"chap-secret=synthetic-test-secret";
    let error = match super::decode_request(malformed) {
        Ok(_) => panic!("malformed request unexpectedly decoded"),
        Err(error) => error,
    };
    assert_eq!(error.to_string(), "invalid iSCSI request");
    assert!(!error.to_string().contains("synthetic-test-secret"));
    assert!(super::decode_request(&vec![b' '; (super::MAX_REQUEST + 1) as usize]).is_err());
    assert!(super::decode_request(br#"{"version":99,"operation":"probe"}"#).is_err());
    assert!(super::decode_request(br#"{"version":1,"operation":"probe","extra":true}"#).is_err());
    assert!(super::decode_request(br#"{"version":1,"operation":"probe"}"#).is_ok());
}
