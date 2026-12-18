//! Dedicated WinPE boot asset selection and validation.

use anyhow::{ensure, Context, Result};
use std::path::Path;
use tokio::io::AsyncReadExt;

/// Case-insensitive substring search over the raw bytes of a BCD store.
///
/// `bcdedit` paths (`\Boot\boot.wim`, `\Boot\boot.sdi`) are stored as
/// UTF-16LE (`REG_SZ`) in the BCD hive, sometimes also as plain ASCII in
/// extra data. Search both encodings, comparing ASCII letters
/// case-insensitively, so a misconfigured store is rejected before the
/// client PXEs into Windows Boot Manager's opaque `0xc000000f`.
fn bcd_contains(haystack: &[u8], needle: &str) -> bool {
    let needle = needle.to_ascii_lowercase();
    let needle_utf16: Vec<u8> = needle.chars().flat_map(|c| [c as u8, 0u8]).collect();
    let haystack_lower = haystack
        .iter()
        .map(|b| b.to_ascii_lowercase())
        .collect::<Vec<u8>>();
    haystack_lower
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
        || haystack_lower
            .windows(needle_utf16.len())
            .any(|w| w == needle_utf16.as_slice())
}

const MAX_BCD_BYTES: usize = 8 * 1024 * 1024;

fn check_bcd_bytes(bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() >= 64 && bytes.len() <= MAX_BCD_BYTES,
        "WinPE BCD size is implausible; expected a BCD store from the ADK copype media"
    );
    ensure!(
        !bcd_contains(bytes, "boot-installer.wim"),
        "WinPE BCD references boot-installer.wim, but session scripts inject the installer as boot.wim (initrd --name boot.wim); set the osloader device and osdevice to ramdisk=[boot]\\Boot\\boot.wim,{{ramdiskoptions}} and verify with bcdedit /store <BCD> /enum all (see installer/BUILD-WINPE.md)"
    );
    ensure!(
        bcd_contains(bytes, "boot.wim"),
        "WinPE BCD does not reference boot.wim; the osloader device and osdevice must be ramdisk=[boot]\\Boot\\boot.wim,{{ramdiskoptions}} with winpe Yes (see installer/BUILD-WINPE.md)"
    );
    ensure!(
        bcd_contains(bytes, "boot.sdi"),
        "WinPE BCD does not reference boot.sdi; {{ramdiskoptions}} must have ramdisksdipath \\Boot\\boot.sdi (see installer/BUILD-WINPE.md)"
    );
    Ok(())
}

fn check_wim_header(header: &[u8]) -> Result<()> {
    ensure!(
        header.len() >= 6 && &header[..6] == b"MSWIM\0",
        "boot.wim does not look like a WIM (missing MSWIM header); deploy the WinPE boot.wim built with the Windows ADK (copype media/sources/boot.wim), not an ISO or the Windows install.wim"
    );
    Ok(())
}

/// Select the on-disk WIM that the boot script will load as `boot.wim`.
pub(super) async fn boot_wim_name(root: &Path) -> Option<&'static str> {
    for name in ["boot.wim", "boot-installer.wim"] {
        if tokio::fs::metadata(root.join(name))
            .await
            .is_ok_and(|metadata| metadata.is_file())
        {
            return Some(name);
        }
    }
    None
}

/// Validate the dedicated WinPE assets before publishing an installation session.
/// A legacy filename is accepted only if the current WIM is absent or not a file.
pub(super) async fn validate(root: &Path) -> Result<()> {
    for name in ["wimboot", "BCD", "boot.sdi", "installer-v1.json"] {
        ensure!(
            tokio::fs::metadata(root.join(name))
                .await
                .is_ok_and(|m| m.is_file() && m.len() > 0),
            "dedicated WinPE installer prerequisite missing: {name}; see installer/BUILD-WINPE.md"
        );
    }
    let wim_name = boot_wim_name(root).await.context(
        "dedicated WinPE installer prerequisite missing: boot.wim (legacy boot-installer.wim is also accepted); see installer/BUILD-WINPE.md",
    )?;
    // Read one byte beyond the limit to catch oversized stores without loading
    // them into memory, including if the file grows during validation.
    let mut bcd = Vec::new();
    tokio::fs::File::open(root.join("BCD"))
        .await?
        .take(MAX_BCD_BYTES as u64 + 1)
        .read_to_end(&mut bcd)
        .await?;
    check_bcd_bytes(&bcd).context("WinPE BCD validation failed")?;

    let mut wim = tokio::fs::File::open(root.join(wim_name)).await.context(
        "WinPE installer WIM cannot be opened; deploy boot.wim (or the legacy boot-installer.wim)",
    )?;
    ensure!(
        wim.metadata().await?.len() >= 1024 * 1024,
        "{wim_name} is implausibly small; expected the ADK copype media/sources/boot.wim"
    );
    let mut header = [0; 6];
    wim.read_exact(&mut header)
        .await
        .context("WinPE installer WIM validation failed")?;
    check_wim_header(&header).context("WinPE installer WIM validation failed")?;

    let manifest: serde_json::Value =
        serde_json::from_slice(&tokio::fs::read(root.join("installer-v1.json")).await?)?;
    ensure!(
        manifest["architecture"] == "amd64"
            && manifest["powershell"] == true
            && manifest["storage_wmi"] == true,
        "WinPE installer manifest must attest amd64, PowerShell and StorageWMI"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{boot_wim_name, check_bcd_bytes, check_wim_header, validate, MAX_BCD_BYTES};

    fn utf16le_store(s: &str) -> Vec<u8> {
        let mut bytes = s.chars().flat_map(|c| [c as u8, 0u8]).collect::<Vec<_>>();
        bytes.resize(128, 0);
        bytes
    }

    #[test]
    fn bcd_checks_reject_the_0xc000000f_shapes() {
        assert!(check_bcd_bytes(&utf16le_store("\\Boot\\boot.wim\\Boot\\boot.sdi")).is_ok());
        // Store names the on-disk file instead of the injected name.
        assert!(
            check_bcd_bytes(&utf16le_store("\\Boot\\boot-installer.wim\\Boot\\boot.sdi")).is_err()
        );
        // Store missing the WIM.
        assert!(check_bcd_bytes(&utf16le_store("\\Boot\\boot.sdi")).is_err());
        // Store missing the SDI.
        assert!(check_bcd_bytes(&utf16le_store("\\Boot\\boot.wim")).is_err());
        // Empty/garbage store.
        assert!(check_bcd_bytes(b"synthetic").is_err());
    }

    #[test]
    fn wim_header_must_be_a_wim() {
        assert!(check_wim_header(b"MSWIM\0\x00\x00").is_ok());
        assert!(check_wim_header(b"synthetic").is_err());
        assert!(check_wim_header(&[]).is_err());
    }

    #[tokio::test]
    async fn validation_checks_the_same_wim_as_boot_rendering() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        for name in ["wimboot", "boot.sdi"] {
            tokio::fs::write(root.join(name), b"synthetic")
                .await
                .unwrap();
        }
        let bcd = root.join("BCD");
        tokio::fs::write(&bcd, utf16le_store(r"\Boot\BOOT.WIM\Boot\BOOT.SDI"))
            .await
            .unwrap();
        tokio::fs::write(
            root.join("installer-v1.json"),
            br#"{"architecture":"amd64","powershell":true,"storage_wmi":true}"#,
        )
        .await
        .unwrap();
        let mut wim = b"MSWIM\0".to_vec();
        wim.resize(1024 * 1024, 0);
        tokio::fs::write(root.join("boot-installer.wim"), wim)
            .await
            .unwrap();

        assert_eq!(boot_wim_name(root).await, Some("boot-installer.wim"));
        validate(root).await.unwrap();
        tokio::fs::write(root.join("boot.wim"), b"invalid")
            .await
            .unwrap();
        assert_eq!(boot_wim_name(root).await, Some("boot.wim"));
        assert!(validate(root)
            .await
            .unwrap_err()
            .to_string()
            .contains("boot.wim is implausibly small"));
        tokio::fs::remove_file(root.join("boot.wim")).await.unwrap();

        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(bcd)
            .await
            .unwrap();
        file.set_len(MAX_BCD_BYTES as u64 + 1).await.unwrap();
        let error = validate(root).await.unwrap_err();
        assert!(format!("{error:#}").contains("WinPE BCD size is implausible"));
    }
}
