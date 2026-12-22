//! Pinned UltraVNC server files for the WinPE and client consoles.
//!
//! The server downloads one exact UltraVNC release, accepts it only when the
//! archive matches the pinned SHA-256, and extracts the amd64 server files into
//! `<boot root>/tools/ultravnc/<version>/`. WinPE receives them through wimboot
//! and booted Windows clients download them through the API. No credential is
//! ever stored with these files; each console writes its own configuration.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

pub const ULTRAVNC_VERSION: &str = "1.8.3.2";
const ARCHIVE_URL: &str = "https://uvnc.eu/download/1800/UltraVNC_1832.zip";
const ARCHIVE_SHA256: &str = "8984e920169238de2a878ca3af71b7b8ac4feb3bbe295916dcd3ff1219456aad";
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MANIFEST: &str = "manifest.json";

/// amd64 server files taken from the archive's `x64/` directory. The console
/// runs `winvnc.exe`; the libraries are the screen hooks and the desktop
/// duplication engine it loads at runtime.
pub const ULTRAVNC_FILES: &[&str] = &[
    "winvnc.exe",
    "vnchooks.dll",
    "ddengine64.dll",
    "logging.dll",
    "logmessages.dll",
    "authadmin.dll",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UltraVncFile {
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UltraVncManifest {
    pub version: String,
    pub files: Vec<UltraVncFile>,
}

/// Directory holding the extracted files, relative to the HTTP boot root.
pub fn relative_dir() -> String {
    format!("tools/ultravnc/{ULTRAVNC_VERSION}")
}

fn version_dir(root: &Path) -> PathBuf {
    root.join(relative_dir())
}

/// The extracted release, or `None` when it is missing or incomplete.
///
/// Every listed file must exist with its recorded size; a partial directory is
/// treated as absent so a caller never serves half a console.
pub fn installed(root: &Path) -> Result<Option<UltraVncManifest>> {
    let dir = version_dir(root);
    let manifest = match std::fs::read(dir.join(MANIFEST)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("failed to read the UltraVNC manifest"),
    };
    let manifest: UltraVncManifest =
        serde_json::from_slice(&manifest).context("invalid UltraVNC manifest")?;
    if manifest.version != ULTRAVNC_VERSION || manifest.files.len() != ULTRAVNC_FILES.len() {
        return Ok(None);
    }
    for file in &manifest.files {
        ensure!(
            ULTRAVNC_FILES.contains(&file.name.as_str()),
            "UltraVNC manifest lists an unexpected file"
        );
        match std::fs::symlink_metadata(dir.join(&file.name)) {
            Ok(metadata) if metadata.is_file() && metadata.len() == file.size => {}
            _ => return Ok(None),
        }
    }
    Ok(Some(manifest))
}

/// Path of one published file, or `None` for a name outside the release.
pub fn file_path(root: &Path, name: &str) -> Option<PathBuf> {
    ULTRAVNC_FILES
        .contains(&name)
        .then(|| version_dir(root).join(name))
}

/// Download, verify and extract the pinned release unless it is present.
pub async fn ensure(root: PathBuf) -> Result<UltraVncManifest> {
    let check = root.clone();
    if let Some(manifest) = tokio::task::spawn_blocking(move || installed(&check)).await?? {
        return Ok(manifest);
    }
    let archive = download(ARCHIVE_URL).await?;
    tokio::task::spawn_blocking(move || install_archive(&root, &archive, ARCHIVE_SHA256)).await?
}

async fn download(url: &str) -> Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()?;
    let mut response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to download UltraVNC from {url}"))?
        .error_for_status()
        .with_context(|| format!("UltraVNC download from {url} was refused"))?;
    let mut archive = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        archive.extend_from_slice(&chunk);
        ensure!(
            archive.len() as u64 <= MAX_ARCHIVE_BYTES,
            "UltraVNC archive exceeds {MAX_ARCHIVE_BYTES} bytes"
        );
    }
    Ok(archive)
}

/// Verify the archive digest, then publish the files with one rename so
/// readers see either no release or a complete one.
fn install_archive(root: &Path, archive: &[u8], expected_sha256: &str) -> Result<UltraVncManifest> {
    let digest = format!("{:x}", Sha256::digest(archive));
    if digest != expected_sha256 {
        bail!(
            "UltraVNC archive digest {digest} does not match the pinned {expected_sha256}; refusing to install it"
        );
    }
    let parent = root.join("tools/ultravnc");
    std::fs::create_dir_all(&parent).context("failed to create the UltraVNC directory")?;
    let staging = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(&parent)
        .context("failed to create the UltraVNC staging directory")?;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))
        .context("UltraVNC download is not a zip archive")?;
    let mut files = Vec::with_capacity(ULTRAVNC_FILES.len());
    for name in ULTRAVNC_FILES {
        let mut entry = zip
            .by_name(&format!("x64/{name}"))
            .with_context(|| format!("UltraVNC archive has no x64/{name}"))?;
        ensure!(
            entry.size() <= MAX_FILE_BYTES,
            "UltraVNC file {name} is implausibly large"
        );
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        (&mut entry)
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("failed to extract UltraVNC file {name}"))?;
        ensure!(
            bytes.len() as u64 <= MAX_FILE_BYTES,
            "UltraVNC file {name} is implausibly large"
        );
        std::fs::write(staging.path().join(name), &bytes)
            .with_context(|| format!("failed to stage UltraVNC file {name}"))?;
        files.push(UltraVncFile {
            name: (*name).to_string(),
            sha256: format!("{:x}", Sha256::digest(&bytes)),
            size: bytes.len() as u64,
        });
    }
    let manifest = UltraVncManifest {
        version: ULTRAVNC_VERSION.to_string(),
        files,
    };
    std::fs::write(
        staging.path().join(MANIFEST),
        serde_json::to_vec_pretty(&manifest)?,
    )
    .context("failed to write the UltraVNC manifest")?;
    let target = version_dir(root);
    if target.exists() {
        // An incomplete earlier extraction; a complete one returned above.
        std::fs::remove_dir_all(&target)
            .context("failed to remove an incomplete UltraVNC directory")?;
    }
    let staged = staging.keep();
    if let Err(error) = std::fs::rename(&staged, &target) {
        // A concurrent install may have published first.
        let cleanup = std::fs::remove_dir_all(&staged);
        if let Some(existing) = installed(root)? {
            if let Err(cleanup) = cleanup {
                tracing::warn!(path = %staged.display(), %cleanup, "failed to remove UltraVNC staging directory");
            }
            return Ok(existing);
        }
        return Err(error).context("failed to publish the UltraVNC files");
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn winpe_opens_the_console_port_without_the_netsh_context_it_lacks() {
        let script = include_str!("installer/install.ps1");
        // WinPE's netsh has no advfirewall context, so that rule never applied.
        assert!(!script.contains("netsh.exe advfirewall"));
        let rule = script
            .split_once("New-Object -ComObject HNetCfg.FWRule")
            .and_then(|(_, rest)| rest.split_once(".Rules.Add($Rule)"))
            .expect("the installer adds a firewall rule")
            .0;
        assert!(rule.contains("$Rule.LocalPorts = '5900'"));
        assert!(rule.contains("$Rule.RemoteAddresses = $Portal"));
    }

    #[test]
    fn winpe_copies_the_injected_console_files() {
        // A moved wimboot file can no longer be opened, so UltraVNC never ran.
        let script = include_str!("installer/install.ps1");
        assert!(script.contains("Copy-Item -LiteralPath $File.FullName"));
        assert!(!script.contains("Move-Item -LiteralPath $File.FullName"));
    }

    fn archive(files: &[&str]) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut bytes);
            for name in files {
                zip.start_file(
                    format!("x64/{name}"),
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(format!("synthetic {name}").as_bytes())
                    .unwrap();
            }
            zip.finish().unwrap();
        }
        bytes.into_inner()
    }

    fn digest(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    #[test]
    fn verified_archive_is_published_with_a_manifest() {
        let root = tempfile::tempdir().unwrap();
        let zip = archive(ULTRAVNC_FILES);
        let manifest = install_archive(root.path(), &zip, &digest(&zip)).unwrap();

        assert_eq!(manifest.files.len(), ULTRAVNC_FILES.len());
        assert_eq!(installed(root.path()).unwrap(), Some(manifest.clone()));
        let winvnc = &manifest.files[0];
        assert_eq!(winvnc.name, "winvnc.exe");
        assert_eq!(winvnc.sha256, digest(b"synthetic winvnc.exe"));
        assert!(file_path(root.path(), "winvnc.exe").unwrap().is_file());
        assert!(file_path(root.path(), "../manifest.json").is_none());
    }

    #[test]
    fn archive_with_another_digest_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let zip = archive(ULTRAVNC_FILES);
        let error = install_archive(root.path(), &zip, &"0".repeat(64)).unwrap_err();
        assert!(error.to_string().contains("does not match"), "{error:#}");
        assert_eq!(installed(root.path()).unwrap(), None);
    }

    #[test]
    fn archive_missing_a_server_file_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let zip = archive(&ULTRAVNC_FILES[..2]);
        assert!(install_archive(root.path(), &zip, &digest(&zip)).is_err());
        assert_eq!(installed(root.path()).unwrap(), None);
    }

    #[test]
    fn a_truncated_file_makes_the_release_absent() {
        let root = tempfile::tempdir().unwrap();
        let zip = archive(ULTRAVNC_FILES);
        install_archive(root.path(), &zip, &digest(&zip)).unwrap();
        std::fs::write(file_path(root.path(), "vnchooks.dll").unwrap(), b"").unwrap();
        assert_eq!(installed(root.path()).unwrap(), None);
    }
}
