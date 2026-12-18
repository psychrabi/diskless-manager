use super::{configfs, IscsiLunSpec, IscsiTargetSpec, TargetCliProvisioner};

#[test]
fn both_backends_reject_invalid_lun_specs() {
    let image = tempfile::NamedTempFile::new().unwrap();
    let first = IscsiLunSpec::readonly_file(0, "installer", image.path());
    let second = IscsiLunSpec::readonly_file(1, "other", image.path());
    let valid = IscsiTargetSpec::with_luns(
        "iqn.2026-01.example:installer",
        vec![first.clone(), second.clone()],
    )
    .unwrap();
    let duplicate_number = IscsiLunSpec {
        lun: 0,
        ..second.clone()
    };
    let duplicate_backstore = IscsiLunSpec {
        backstore: first.backstore.clone(),
        ..second.clone()
    };
    let writable_file = IscsiLunSpec {
        readonly: false,
        ..second
    };

    for validate in [configfs::validate_spec, TargetCliProvisioner::validate_spec] {
        validate(&valid).unwrap();
        for (luns, expected) in [
            (
                vec![first.clone(), duplicate_number.clone()],
                "duplicate LUN",
            ),
            (
                vec![first.clone(), duplicate_backstore.clone()],
                "duplicate backstore",
            ),
            (
                vec![first.clone(), writable_file.clone()],
                "file LUN must be read-only",
            ),
        ] {
            let invalid = IscsiTargetSpec {
                luns,
                ..valid.clone()
            };
            let message = validate(&invalid).unwrap_err().to_string();
            assert!(message.contains(expected), "{message}");
        }
    }
}

#[test]
fn native_validation_still_requires_zvol_block_paths() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let spec = IscsiTargetSpec::new("iqn.2026-01.example:client", "client", file.path(), 0);
    let error = configfs::validate_spec(&spec).unwrap_err();
    assert!(error
        .to_string()
        .contains("device must be a ZFS block volume"));
}
