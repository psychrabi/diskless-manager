//! Offline Windows image network-driver injection.
//!
//! This module deliberately shells out to DISM rather than parsing or modifying
//! Windows images itself. The Linux PXE server therefore remains the owner of
//! the workflow while DISM remains the authoritative Windows image tool.

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

#[derive(Debug, Clone)]
pub struct WindowsDriverInjectionRequest {
    pub image_path: PathBuf,
    pub driver_root: PathBuf,
    pub mount_root: Option<PathBuf>,
    pub image_index: u32,
    pub recursive: bool,
    pub commit: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WindowsDriverInjectionResult {
    pub image_path: String,
    pub driver_root: String,
    pub mount_path: String,
    pub drivers_added: usize,
    pub committed: bool,
}

#[derive(Debug, Clone)]
pub struct WindowsDriverInjector {
    dism: PathBuf,
}

impl WindowsDriverInjector {
    pub fn new() -> Result<Self> {
        let dism = find_command("dism")
            .or_else(|| find_command("dism.exe"))
            .ok_or_else(|| anyhow::anyhow!("DISM was not found; Windows image injection must run on Windows or use a Windows DISM environment"))?;

        Ok(Self { dism })
    }

    pub(crate) fn add_update(&self, mount: &Path, package: &Path) -> Result<()> {
        run_dism(
            &self.dism,
            [
                format!("/Image:{}", mount.display()),
                "/Add-Package".into(),
                format!("/PackagePath:{}", package.display()),
                "/NoRestart".into(),
            ],
        )
        .context("failed to service offline Windows update")
    }

    pub fn with_dism(path: impl Into<PathBuf>) -> Self {
        Self { dism: path.into() }
    }

    pub fn inject(
        &self,
        request: WindowsDriverInjectionRequest,
    ) -> Result<WindowsDriverInjectionResult> {
        validate_request(&request)?;

        let temporary_mount = if request.mount_root.is_none() {
            Some(TempDir::new().context("failed to create temporary DISM mount directory")?)
        } else {
            None
        };

        let mount_path = request
            .mount_root
            .clone()
            .or_else(|| temporary_mount.as_ref().map(|dir| dir.path().to_path_buf()))
            .expect("mount path must exist");

        fs::create_dir_all(&mount_path)?;

        self.mount_index(&request.image_path, &mount_path, request.image_index)?;

        let (resolved_driver_root, _driver_root_temp) = resolve_driver_root(&request.driver_root)?;
        let result = self.add_drivers(&mount_path, &resolved_driver_root, request.recursive);

        let drivers_added = match result {
            Ok(count) => count,
            Err(error) => {
                let _ = self.discard_mount(&mount_path);
                return Err(error);
            }
        };

        if request.commit {
            self.commit_mount(&mount_path)?;
        } else {
            self.discard_mount(&mount_path)?;
        }

        Ok(WindowsDriverInjectionResult {
            image_path: request.image_path.display().to_string(),
            driver_root: request.driver_root.display().to_string(),
            mount_path: mount_path.display().to_string(),
            drivers_added,
            committed: request.commit,
        })
    }

    pub fn mount(&self, image_path: &Path, mount_path: &Path) -> Result<()> {
        self.mount_index(image_path, mount_path, 1)
    }

    pub fn mount_index(
        &self,
        image_path: &Path,
        mount_path: &Path,
        image_index: u32,
    ) -> Result<()> {
        if image_index == 0 {
            bail!("Windows image index must be greater than zero");
        }

        run_dism(
            &self.dism,
            [
                "/Mount-Image".to_string(),
                format!("/ImageFile:{}", image_path.display()),
                format!("/MountDir:{}", mount_path.display()),
                format!("/Index:{image_index}"),
            ],
        )
        .context("failed to mount Windows image")
    }

    pub fn add_drivers(
        &self,
        mount_path: &Path,
        driver_root: &Path,
        recursive: bool,
    ) -> Result<usize> {
        let inf_files = collect_inf_files_with_recursion(driver_root, recursive)?;
        if inf_files.is_empty() {
            bail!("no INF files found under {}", driver_root.display());
        }

        // DISM accepts repeated /Driver: arguments, so inject a batch per
        // process instead of re-opening the mounted image once per INF.
        // Chunking keeps the command line well below the platform limit.
        const MAX_BATCH_CHARS: usize = 16_000;
        let mut batches: Vec<Vec<&Path>> = Vec::new();
        let mut current: Vec<&Path> = Vec::new();
        let mut current_chars = 0usize;
        for inf in &inf_files {
            let chars = inf.as_os_str().to_string_lossy().len() + "/Driver:".len();
            if !current.is_empty() && current_chars + chars > MAX_BATCH_CHARS {
                batches.push(std::mem::take(&mut current));
                current_chars = 0;
            }
            current.push(inf);
            current_chars += chars;
        }
        if !current.is_empty() {
            batches.push(current);
        }

        let image = format!("/Image:{}", mount_path.display());
        let mut count = 0usize;
        for batch in batches {
            let mut args = vec![image.clone(), "/Add-Driver".to_string()];
            args.extend(batch.iter().map(|inf| format!("/Driver:{}", inf.display())));
            run_dism(&self.dism, args).with_context(|| {
                format!(
                    "failed to inject {} driver(s) starting with {}",
                    batch.len(),
                    batch[0].display()
                )
            })?;
            count += batch.len();
        }

        Ok(count)
    }

    pub fn commit_mount(&self, mount_path: &Path) -> Result<()> {
        run_dism(
            &self.dism,
            [
                "/Unmount-Image".to_string(),
                format!("/MountDir:{}", mount_path.display()),
                "/Commit".to_string(),
            ],
        )
        .context("failed to commit Windows image")
    }

    pub fn discard_mount(&self, mount_path: &Path) -> Result<()> {
        run_dism(
            &self.dism,
            [
                "/Unmount-Image".to_string(),
                format!("/MountDir:{}", mount_path.display()),
                "/Discard".to_string(),
            ],
        )
        .context("failed to discard Windows image changes")
    }
}

fn validate_request(request: &WindowsDriverInjectionRequest) -> Result<()> {
    if request.image_index == 0 {
        bail!("Windows image index must be greater than zero");
    }
    if !request.image_path.is_file() {
        bail!(
            "Windows image does not exist: {}",
            request.image_path.display()
        );
    }
    if !request.driver_root.is_dir()
        && !(request.driver_root.is_file() && has_zip_extension(&request.driver_root))
    {
        bail!(
            "driver root does not exist or is not a directory/zip: {}",
            request.driver_root.display()
        );
    }
    if request
        .mount_root
        .as_ref()
        .is_some_and(|path| path.exists() && !path.is_dir())
    {
        bail!(
            "mount path is not a directory: {}",
            request
                .mount_root
                .as_ref()
                .expect("mount root was validated as present")
                .display()
        );
    }
    Ok(())
}

pub(super) fn collect_inf_files_with_recursion(
    root: &Path,
    recursive: bool,
) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect_files(root, recursive, &mut |path| {
        if path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case("inf"))
        {
            files.push(path.to_path_buf());
        }
    })?;
    files.sort();
    Ok(files)
}

fn collect_files(root: &Path, recursive: bool, callback: &mut impl FnMut(&Path)) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.is_dir() {
            if recursive {
                collect_files(&path, recursive, callback)?;
            }
        } else {
            callback(&path);
        }
    }
    Ok(())
}

/// Accepts a driver directory or a .zip bundle. Zip bundles are extracted to a
/// temporary directory that the caller must keep alive for the returned path.
pub(super) fn resolve_driver_root(driver_root: &Path) -> Result<(PathBuf, Option<TempDir>)> {
    if driver_root.is_dir() {
        return Ok((driver_root.to_path_buf(), None));
    }
    if driver_root.is_file() && has_zip_extension(driver_root) {
        let temp = tempfile::tempdir().context("failed to create driver extraction directory")?;
        extract_driver_archive(driver_root, temp.path())?;
        return Ok((temp.path().to_path_buf(), Some(temp)));
    }
    bail!(
        "driver root does not exist or is not a directory/zip: {}",
        driver_root.display()
    )
}

fn has_zip_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("zip"))
}

fn extract_driver_archive(source: &Path, destination: &Path) -> Result<()> {
    let file =
        fs::File::open(source).with_context(|| format!("failed to open {}", source.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).context("driver archive is not a valid ZIP file")?;
    let mut total_bytes: u64 = 0;
    const MAX_ENTRIES: usize = 10_000;
    const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;
    const MAX_ENTRY_BYTES: u64 = 128 * 1024 * 1024;

    if archive.len() > MAX_ENTRIES {
        bail!(
            "driver archive has too many entries ({} > {})",
            archive.len(),
            MAX_ENTRIES
        );
    }

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(enclosed) = entry.enclosed_name().map(|path| path.to_path_buf()) else {
            bail!(
                "unsafe path in driver archive: {}",
                entry
                    .name()
                    .context("driver archive has an unreadable entry name")?
                    .replace('\\', "/")
            );
        };
        if entry.is_symlink() {
            bail!("symlink in driver archive: {}", enclosed.display());
        }

        let out_path = destination.join(&enclosed);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)?;
            continue;
        }

        let remaining_total = MAX_TOTAL_BYTES.saturating_sub(total_bytes);
        let limit = MAX_ENTRY_BYTES.min(remaining_total);
        if limit == 0 {
            bail!("driver archive exceeds extraction size limit");
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut output = fs::File::create(&out_path)
            .with_context(|| format!("failed to create {}", out_path.display()))?;
        let written = io::copy(&mut (&mut entry).take(limit + 1), &mut output)
            .with_context(|| format!("failed to extract {}", enclosed.display()))?;
        if written > limit {
            bail!(
                "driver archive entry too large or exceeds extraction limit: {}",
                enclosed.display()
            );
        }
        total_bytes = total_bytes.saturating_add(written);
    }
    Ok(())
}

fn run_dism<I>(dism: &Path, args: I) -> Result<()>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = args.into_iter().collect();
    let output = Command::new(dism)
        .args(&args)
        .output()
        .with_context(|| format!("failed to execute {}", dism.display()))?;

    if !output.status.success() {
        bail!(
            "DISM failed (exit {}): {} {}",
            output.status,
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(())
}

fn find_command(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn offline_update_uses_one_package_argument_and_propagates_dism_failure() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("dism");
        fs::write(
            &fake,
            r#"#!/bin/sh
[ "$1" = "/Image:offline mount" ] && [ "$2" = "/Add-Package" ] &&
[ "$3" = "/PackagePath:updates folder/kb.msu" ] && [ "$4" = "/NoRestart" ]
"#,
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let dism = WindowsDriverInjector::with_dism(fake);
        dism.add_update(
            Path::new("offline mount"),
            Path::new("updates folder/kb.msu"),
        )
        .unwrap();
        assert!(dism
            .add_update(Path::new("offline mount"), Path::new("wrong.cab"))
            .is_err());
    }

    #[test]
    fn windows_driver_search_respects_recursive_option() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("nested")).unwrap();
        fs::write(root.path().join("one.inf"), "").unwrap();
        fs::write(root.path().join("nested/two.INF"), "").unwrap();
        assert_eq!(
            collect_inf_files_with_recursion(root.path(), false)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            collect_inf_files_with_recursion(root.path(), true)
                .unwrap()
                .len(),
            2
        );
    }

    fn write_test_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        for (name, contents) in entries {
            zip.start_file(*name, options).unwrap();
            std::io::Write::write_all(&mut zip, contents).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn resolve_driver_root_accepts_directory() {
        let root = tempfile::tempdir().unwrap();
        let (resolved, temp) = resolve_driver_root(root.path()).unwrap();
        assert_eq!(resolved, root.path());
        assert!(temp.is_none());
    }

    #[test]
    fn resolve_driver_root_extracts_zip_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("drivers.zip");
        write_test_zip(
            &zip_path,
            &[
                ("driver_package/net.inf", b"[Version]\r\nClass=Net\r\n"),
                ("driver_package/net.sys", b"driver"),
            ],
        );
        let (resolved, temp) = resolve_driver_root(&zip_path).unwrap();
        assert!(temp.is_some());
        assert!(resolved.join("driver_package/net.inf").is_file());
        let infs = collect_inf_files_with_recursion(&resolved, true).unwrap();
        assert_eq!(infs.len(), 1);
    }

    #[test]
    fn resolve_driver_root_rejects_zip_slip() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("evil.zip");
        write_test_zip(&zip_path, &[("../escape.inf", b"bad")]);
        let err = resolve_driver_root(&zip_path).unwrap_err().to_string();
        assert!(err.contains("unsafe path") || err.contains("driver archive"));
    }
}
