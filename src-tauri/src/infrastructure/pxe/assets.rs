//! Explicit administrator downloads. Only compiled-in sources are accepted.
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::io::AsyncWriteExt;

const BUNDLE: &str = "https://github.com/ipxe/ipxe/releases/download/v2.0.0/ipxeboot.tar.gz";
const BUNDLE_HASH: &str = "01a526d4cc791fc30362259c609d6c506cc64a7bdff51b9a5eb788354e17eee1";
const SHIMS: [(&str, &str, &str); 2] = [
    (
        "x86_64-sb",
        "x64",
        "5eecca2780bd49c900565e124516a1bd666ec5e012825f34991b6ba1ef2fa6cf",
    ),
    (
        "arm64-sb",
        "aa64",
        "31c6d8ef9ed24dc810dd7b951cf86b2e9036a02dea8a32548c0e1c0ae4d6f1c9",
    ),
];

#[derive(Deserialize)]
struct Distribution {
    id: String,
    kernel: String,
    initrd: String,
}

fn catalog() -> Result<Vec<Distribution>> {
    Ok(serde_json::from_str(include_str!(
        "../../../../src/schema/liveCatalog.json"
    ))?)
}

async fn download(url: &str, file: &Path, max_bytes: u64, pin: Option<&str>) -> Result<String> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(300))
        .build()?;
    // Mirror DNS may return multiple edges. Retry connection failures before
    // creating a file, never an HTTP refusal or a failed digest.
    let response = match client.get(url).send().await {
        Err(error) if error.is_connect() || error.is_timeout() => client.get(url).send().await?,
        result => result?,
    };
    let mut response = response.error_for_status()?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "unexpected HTTP response"
    );
    let mut out = tokio::fs::File::create_new(file).await?;
    let mut hash = Sha256::new();
    let mut size = 0;
    while let Some(chunk) = response.chunk().await? {
        size += chunk.len() as u64;
        ensure!(size <= max_bytes, "download exceeds size limit");
        hash.update(&chunk);
        out.write_all(&chunk).await?;
    }
    ensure!(size > 0, "empty boot asset");
    out.sync_all().await?;
    let digest = format!("{:x}", hash.finalize());
    if let Some(pin) = pin {
        ensure!(digest == pin, "boot asset SHA-256 mismatch");
    }
    Ok(digest)
}

fn directory(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        fs::create_dir(path)?;
    }
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "expected a directory without symlinks"
    );
    Ok(())
}

// Never replace an operator's existing loader. Check every destination first.
fn publish_loaders(stage: &Path, root: &Path, names: &[String]) -> Result<()> {
    for name in names {
        let dest = root.join(name);
        if let Some(parent) = dest.parent() {
            directory(parent)?;
        }
        if dest.try_exists()? {
            ensure!(
                dest.symlink_metadata()?.is_file()
                    && fs::metadata(&dest)?.len() == fs::metadata(stage.join(name))?.len()
                    && fs::read(&dest)? == fs::read(stage.join(name))?,
                "existing loader differs at {}. Back it up and move it before retrying",
                dest.display()
            );
        }
    }
    for name in names {
        let dest = root.join(name);
        if !dest.try_exists()? {
            let src = stage.join(name);
            fs::set_permissions(&src, fs::Permissions::from_mode(0o644))?;
            fs::hard_link(src, dest)?;
        }
    }
    Ok(())
}

/// The UI installs into a versioned directory so custom boot files stay intact.
pub const LOADER_DIR: &str = "ipxe-2.0.0";

pub async fn install_managed_loaders(root: PathBuf) -> Result<()> {
    let dir = root.join(LOADER_DIR);
    directory(&dir)?;
    install_loaders(dir).await
}

pub fn known_distribution(id: &str) -> bool {
    catalog().is_ok_and(|entries| entries.iter().any(|entry| entry.id == id))
}

/// Install the pinned BIOS, IA32, x64 and ARM64 release into the selected root.
pub async fn install_loaders(root: PathBuf) -> Result<()> {
    let stage = tempfile::tempdir_in(&root)?;
    let bundle = stage.path().join("bundle");
    download(BUNDLE, &bundle, 32 << 20, Some(BUNDLE_HASH)).await?;
    let mut shims = Vec::new();
    for (dir, arch, pin) in SHIMS {
        let shim = format!("{dir}/snponly-shim{arch}.efi");
        tokio::fs::create_dir(stage.path().join(dir)).await?;
        download(
            &format!(
                "https://github.com/ipxe/shim/releases/download/ipxe-16.1/ipxe-shim{arch}.efi"
            ),
            &stage.path().join(&shim),
            4 << 20,
            Some(pin),
        )
        .await?;
        shims.push(shim);
    }
    tokio::task::spawn_blocking(move || {
        let mut names = Vec::new();
        for (source, name) in [
            ("x86_64/undionly.kpxe", "undionly.kpxe"),
            ("i386/ipxe.efi", "ipxe.efi"),
            ("x86_64-sb/snponly.efi", "x86_64-sb/snponly.efi"),
            ("arm64-sb/snponly.efi", "arm64-sb/snponly.efi"),
        ] {
            let output = std::process::Command::new("tar")
                .arg("-xOzf")
                .arg(&bundle)
                .arg(format!("ipxeboot/{source}"))
                .output()?;
            ensure!(
                output.status.success() && !output.stdout.is_empty(),
                "cannot extract {source}"
            );
            fs::write(stage.path().join(name), output.stdout)?;
            names.push(name.to_owned());
        }
        names.extend(shims);
        publish_loaders(stage.path(), &root, &names)
    })
    .await?
}

// The manifest detects accidental corruption. It is not a signature.
fn verify_cache(dest: &Path) -> Result<()> {
    ensure!(dest.symlink_metadata()?.is_dir(), "Invalid cache directory");
    let mut expected = String::new();
    for file in ["kernel", "initrd"] {
        let path = dest.join(file);
        let metadata = path.symlink_metadata()?;
        ensure!(
            metadata.is_file() && (1..=512 << 20).contains(&metadata.len()),
            "Invalid cached {file}"
        );
        let mut hash = Sha256::new();
        std::io::copy(&mut fs::File::open(path)?, &mut hash)?;
        expected.push_str(&format!("{:x}  {file}\n", hash.finalize()));
    }
    let sums = dest.join("SHA256SUMS");
    let meta = sums.symlink_metadata()?;
    ensure!(
        meta.is_file()
            && meta.len() == expected.len() as u64
            && fs::read_to_string(sums)? == expected,
        "Cached boot file checksum mismatch"
    );
    Ok(())
}

/// Cache a complete kernel/initrd pair, publishing only after both finish.
pub async fn cache_distribution(root: PathBuf, id: &str) -> Result<()> {
    let entry = catalog()?
        .into_iter()
        .find(|item| item.id == id)
        .context("unknown distribution ID")?;
    let cache = root.join("live-cache");
    directory(&cache)?;
    let dest = cache.join(id);
    if dest.try_exists()? {
        return tokio::task::spawn_blocking(move || verify_cache(&dest))
            .await?
            .context(
                "Cached files could not be verified. Move the damaged entry aside before retrying",
            );
    }
    let stage = tempfile::tempdir_in(&cache)?;
    let mut manifest = String::new();
    for (name, url) in [("kernel", entry.kernel), ("initrd", entry.initrd)] {
        let file = stage.path().join(name);
        let hash = download(&url, &file, 512 << 20, None).await?;
        tokio::fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).await?;
        manifest.push_str(&format!("{hash}  {name}\n"));
    }
    tokio::fs::write(stage.path().join("SHA256SUMS"), manifest).await?;
    tokio::fs::set_permissions(stage.path(), fs::Permissions::from_mode(0o755)).await?;
    tokio::fs::rename(stage.path(), dest).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cached_pair_can_be_reused_but_corruption_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("live-cache/alpine-arm64");
        fs::create_dir_all(&dest).unwrap();
        let mut sums = String::new();
        for name in ["kernel", "initrd"] {
            fs::write(dest.join(name), name).unwrap();
            sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(name)));
        }
        fs::write(dest.join("SHA256SUMS"), sums).unwrap();
        cache_distribution(root.path().into(), "alpine-arm64")
            .await
            .unwrap();
        fs::write(dest.join("kernel"), b"modified").unwrap();
        assert!(cache_distribution(root.path().into(), "alpine-arm64")
            .await
            .is_err());
    }

    #[test]
    fn loader_conflicts_do_not_publish_partial_sets() {
        let root = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir_in(root.path()).unwrap();
        let names = vec!["first".to_owned(), "second".to_owned()];
        for name in &names {
            fs::write(stage.path().join(name), b"new").unwrap();
        }
        fs::write(root.path().join("second"), b"old").unwrap();
        assert!(publish_loaders(stage.path(), root.path(), &names).is_err());
        assert!(!root.path().join("first").exists());
        assert_eq!(fs::read(root.path().join("second")).unwrap(), b"old");
    }

    #[test]
    fn catalog_has_safe_distinct_paths_and_https_sources() {
        let mut ids = std::collections::HashSet::new();
        for entry in catalog().unwrap() {
            assert!(entry
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)));
            assert!(ids.insert(entry.id));
            assert!(entry.kernel.starts_with("https://") && entry.initrd.starts_with("https://"));
        }
    }
}
