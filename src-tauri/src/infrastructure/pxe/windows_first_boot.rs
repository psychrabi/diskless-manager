//! Offline check of the disk that finished a Windows first boot with an answer
//! file. The cleanup inside Windows removes that file; this is the server's own
//! check before the disk becomes an image that every client can read.

use super::windows_linux_registry::{LinuxRegistryHive, RegistryHiveSnapshot};
use super::windows_super_candidate::{with_windows_volume, VolumeAccess};
use super::windows_volume_safety::{checked_system_hive, hive_dirty};
use crate::infrastructure::image::ImageBackend;
use anyhow::{ensure, Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Ends every password element of an answer file, in lower case. The server no
/// longer has the password here, so a log with only the bare value is not found.
const PASSWORD_TAG: &[u8] = b"password>";
/// Where Windows Setup writes answer files and logs, which the cleanup removes.
const PANTHER: &[&str] = &["Windows", "Panther"];
/// Folders that are searched here, whoever wrote the files.
const SETUP_FOLDERS: [&[&str]; 2] = [PANTHER, &["Windows", "System32", "Sysprep"]];

/// There is, or was, an answer file that the cleanup inside Windows does not
/// touch because neither the installer nor Windows Setup wrote it there. It can
/// hold the account password, and comes back when the draft boots again.
#[derive(Debug, thiserror::Error)]
#[error("an answer file is in a place that the cleanup does not touch")]
pub(crate) struct AnswerFileLeftAlone;

/// Fail unless the detached `volume` holds a cleanly shut down Windows without
/// an answer file. Mounts it read-only.
pub(crate) fn verify_first_boot_disk(backend: &dyn ImageBackend, volume: &str) -> Result<()> {
    backend.settle_device_changes(&[volume])?;
    let found = with_windows_volume(backend, volume, VolumeAccess::ReadOnly, |root| {
        ensure_first_boot_finished(root)?;
        Ok(true)
    })?;
    ensure!(found, "no Windows installation was found on the disk");
    Ok(())
}

fn ensure_first_boot_finished(root: &Path) -> Result<()> {
    let root = root.canonicalize()?;
    let hive = checked_system_hive(&root)?;
    ensure!(
        !hive_dirty(&hive)?,
        "Windows was not shut down cleanly: its SYSTEM hive is dirty"
    );
    let system = LinuxRegistryHive::new()?.read(&hive)?;
    ensure_not_refused(&system)?;
    ensure_no_answer_file_setting(&system)?;
    ensure_no_answer_files(&root)
}

/// `answer-file-cleanup.ps1` leaves this value behind when it refuses a path.
fn ensure_not_refused(system: &RegistryHiveSnapshot) -> Result<()> {
    let refused = system.values.iter().any(|(key, values)| {
        key.ends_with(r"\services\disklessanswercleanup") && values.contains_key("refused")
    });
    if refused {
        return Err(AnswerFileLeftAlone.into());
    }
    Ok(())
}

fn ensure_no_answer_file_setting(system: &RegistryHiveSnapshot) -> Result<()> {
    let value = system
        .values
        .get("setup")
        .and_then(|values| values.get("unattendfile"));
    ensure!(value.is_none(), "Windows still refers to an answer file");
    Ok(())
}

fn ensure_no_answer_files(root: &Path) -> Result<()> {
    for entry in entries(root)? {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        let text = [".xml", ".log", ".txt", ".ini"]
            .iter()
            .any(|extension| name.ends_with(extension));
        if text && entry.file_type()?.is_file() {
            ensure_no_password_element(&entry.path()).context(AnswerFileLeftAlone)?;
        }
    }
    for folder in SETUP_FOLDERS {
        let cleaned = folder == PANTHER;
        let Some(folder) = resolve(root, folder)? else {
            continue;
        };
        let mut pending = vec![folder];
        while let Some(folder) = pending.pop() {
            for entry in entries(&folder)? {
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    pending.push(entry.path());
                } else if kind.is_file() {
                    let name = entry.file_name().to_string_lossy().to_lowercase();
                    if cleaned {
                        ensure_not_answer_file(&entry.path(), &name)?;
                    } else {
                        // Some Windows media bring an answer file of their own
                        // here. Without a password it is an ordinary file.
                        ensure_no_password_element(&entry.path()).context(AnswerFileLeftAlone)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn ensure_not_answer_file(path: &Path, name: &str) -> Result<()> {
    ensure!(
        !(name.contains("unattend") && name.ends_with(".xml")),
        "the answer file '{}' is still present",
        path.display()
    );
    ensure_no_password_element(path)
}

fn ensure_no_password_element(path: &Path) -> Result<()> {
    let file =
        std::fs::File::open(path).with_context(|| format!("cannot check '{}'", path.display()))?;
    ensure!(
        !holds_password_tag(file).with_context(|| format!("cannot check '{}'", path.display()))?,
        "'{}' still holds a password element of the answer file",
        path.display()
    );
    Ok(())
}

/// Search UTF-8 and UTF-16 text: without its zero bytes, UTF-16 reads the same.
fn holds_password_tag(mut input: impl Read) -> Result<bool> {
    let mut buffer = vec![0; 1 << 20];
    let mut text = Vec::new();
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            return Ok(false);
        }
        text.extend(
            buffer[..read]
                .iter()
                .filter(|byte| **byte != 0)
                .map(u8::to_ascii_lowercase),
        );
        if text
            .windows(PASSWORD_TAG.len())
            .any(|part| part == PASSWORD_TAG)
        {
            return Ok(true);
        }
        // Keep what may be the start of a tag in the next block.
        text.drain(..text.len().saturating_sub(PASSWORD_TAG.len() - 1));
    }
}

/// Windows ignores the case of names, and this mount does not.
fn resolve(root: &Path, names: &[&str]) -> Result<Option<PathBuf>> {
    let mut path = root.to_owned();
    for name in names {
        let found = entries(&path)?
            .into_iter()
            .find(|entry| entry.file_name().eq_ignore_ascii_case(name));
        match found {
            Some(entry) if entry.file_type()?.is_dir() => path = entry.path(),
            Some(entry) => anyhow::bail!("'{}' is not a folder", entry.path().display()),
            None => return Ok(None),
        }
    }
    Ok(Some(path))
}

fn entries(folder: &Path) -> Result<Vec<std::fs::DirEntry>> {
    std::fs::read_dir(folder)
        .and_then(Iterator::collect)
        .with_context(|| format!("cannot list '{}'", folder.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::pxe::windows_boot_arming::RegistryArmValue;

    fn windows(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = root.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        root
    }

    #[test]
    fn a_cleaned_disk_passes() {
        let root = windows(&[
            ("Windows/Panther/setupact.log", b"Password policy applied"),
            ("Windows/System32/Sysprep/sysprep.exe", b"MZ"),
            ("pagefile.sys", b"<Password>not a setup file</Password>"),
        ]);
        ensure_no_answer_files(root.path()).unwrap();
        ensure_no_answer_files(windows(&[("Windows/notepad.exe", b"MZ")]).path()).unwrap();
    }

    #[test]
    fn every_known_place_of_an_answer_file_is_refused() {
        let utf16: Vec<u8> = "<Password><Value>x</Value></Password>"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let element = b"<AdministratorPassword>x</AdministratorPassword>";
        for (name, content) in [
            ("Windows/Panther/unattend.xml", b"".as_slice()),
            ("Windows/panther/Unattend/Unattend.xml", b""),
            (
                "Windows/System32/sysprep/Panther/unattend-original.xml",
                element,
            ),
            ("Windows/System32/Sysprep/autounattend.xml", element),
            ("AutoUnattend.xml", element),
            ("answers.xml", element),
            ("Windows/Panther/setupact.log", element),
            ("Windows/Panther/UnattendGC/setuperr.log", &utf16),
        ] {
            let root = windows(&[(name, content)]);
            let error = ensure_no_answer_files(root.path()).unwrap_err();
            // Only the cleanup's own folder can be clean after another boot.
            let cleaned = name.to_lowercase().starts_with("windows/panther/");
            assert_eq!(error.is::<AnswerFileLeftAlone>(), !cleaned, "{name}");
        }
    }

    #[test]
    fn an_answer_file_of_the_media_without_a_password_passes() {
        let media =
            b"<unattend><HideOnlineAccountScreens>true</HideOnlineAccountScreens></unattend>";
        let root = windows(&[
            ("Windows/System32/Sysprep/autounattend.xml", media),
            ("AutoUnattend.xml", media),
        ]);
        ensure_no_answer_files(root.path()).unwrap();
    }

    #[test]
    fn an_element_split_between_two_reads_is_found() {
        let (first, second) = b"log <Password>".split_at(8);
        assert!(holds_password_tag(first.chain(second)).unwrap());
        assert!(!holds_password_tag(first.chain(b"Policy".as_slice())).unwrap());
    }

    #[test]
    fn an_unclean_windows_is_refused() {
        let root = windows(&[("Windows/System32/config/SYSTEM", b"")]);
        let hive = root.path().join("Windows/System32/config/SYSTEM");
        crate::infrastructure::pxe::windows_volume_safety::tests::hive(&hive, true);
        let error = ensure_first_boot_finished(root.path()).unwrap_err();
        assert!(error.to_string().contains("hive is dirty"), "{error:#}");
        crate::infrastructure::pxe::windows_volume_safety::tests::hive(&hive, false);
        std::fs::write(root.path().join("hiberfil.sys"), b"HIBR").unwrap();
        let error = ensure_first_boot_finished(root.path()).unwrap_err();
        assert!(error.to_string().contains("hibernat"), "{error:#}");
    }

    #[test]
    fn a_path_the_cleanup_refused_is_reported_as_such() {
        let mut system = RegistryHiveSnapshot::default();
        let service = system
            .values
            .entry(r"controlset001\services\disklessanswercleanup".into())
            .or_default();
        service.insert("account".into(), RegistryArmValue::String("lab".into()));
        ensure_not_refused(&system).unwrap();
        for values in system.values.values_mut() {
            values.insert("refused".into(), RegistryArmValue::Dword(1));
        }
        assert!(ensure_not_refused(&system)
            .unwrap_err()
            .is::<AnswerFileLeftAlone>());
    }

    /// `PWSH=/path/to/pwsh cargo test the_cleanup_script -- --ignored`
    #[test]
    #[ignore = "needs PowerShell"]
    fn the_cleanup_script_removes_only_fixed_files() {
        let scripts =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/infrastructure/pxe/installer");
        let status = std::process::Command::new(std::env::var("PWSH").unwrap_or("pwsh".into()))
            .args(["-NoProfile", "-File"])
            .arg(scripts.join("answer-file-cleanup.tests.ps1"))
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn a_registered_answer_file_is_refused() {
        let mut system = RegistryHiveSnapshot::default();
        let setup = system.values.entry("setup".into()).or_default();
        setup.insert("oobeinprogress".into(), RegistryArmValue::Dword(0));
        ensure_no_answer_file_setting(&system).unwrap();
        let setup = system.values.entry("setup".into()).or_default();
        setup.insert(
            "unattendfile".into(),
            RegistryArmValue::String(r"C:\answers.txt".into()),
        );
        assert!(ensure_no_answer_file_setting(&system).is_err());
    }
}
