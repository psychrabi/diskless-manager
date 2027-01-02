use anyhow::{bail, ensure, Context, Result};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::Command;

use crate::core::image::ImageFormat;

#[derive(Debug, Clone)]
pub struct ImageConversionInfo {
    pub format: ImageFormat,
    pub virtual_size: u64,
    pub actual_size: u64,
    pub backing_file: Option<String>,
}

pub trait ImageConversionBackend: Send + Sync {
    fn info(&self, source: &Path) -> Result<ImageConversionInfo>;

    fn convert_to_raw(&self, source: &Path, format: ImageFormat, destination: &Path) -> Result<()>;
}

#[derive(Debug, thiserror::Error)]
pub enum ImageSourceError {
    #[error("Consolidate the disk image into a standalone file before importing it")]
    ExternalReferences,
    #[error("Close or shut down the VM cleanly, then export the VHDX again")]
    ActiveVhdxLog,
    #[error("The VHDX headers cannot be validated. Export a new copy of the disk and retry")]
    InvalidVhdxHeaders,
    #[error("The disk image is invalid or uses an unsupported format")]
    Invalid,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct QemuImgBackend;

impl QemuImgBackend {
    pub const fn new() -> Self {
        Self
    }

    fn execute(source: File, args: &[&str]) -> Result<Vec<u8>> {
        let output = Command::new("qemu-img")
            .stdin(source)
            .args(args)
            .output()
            .context("failed to execute qemu-img")?;
        if !output.status.success() {
            bail!(ImageSourceError::Invalid);
        }
        Ok(output.stdout)
    }

    fn driver(format: &ImageFormat) -> String {
        match format {
            ImageFormat::Vhd => "vpc".to_owned(),
            format => format.to_string(),
        }
    }
}

// Choose a driver before opening the payload in QEMU. In particular, a text
// VMDK descriptor must never reach the VMDK driver through auto-probing.
fn checked_format(file: &File) -> Result<ImageFormat> {
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), ImageSourceError::Invalid);
    let mut header = [0; 512];
    let header_len = metadata.len().min(header.len() as u64) as usize;
    file.read_exact_at(&mut header[..header_len], 0)?;
    match &header[..4] {
        b"QFI\xfb" => {
            let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
            ensure!(
                matches!(version, 2 | 3) && header_len >= if version == 2 { 72 } else { 104 },
                ImageSourceError::Invalid
            );
            // QCOW2 backing filename offset/length and v3 external-data feature.
            ensure!(
                header[8..20] == [0; 12] && (version == 2 || header[79] & 4 == 0),
                ImageSourceError::ExternalReferences
            );
            check_qcow_extensions(file, &header, version, metadata.len())?;
            return Ok(ImageFormat::Qcow2);
        }
        b"KDMV" => {
            ensure!(header_len == 512, ImageSourceError::Invalid);
            // With zero capacity, QEMU interprets the embedded descriptor as
            // an extent list and can open other files during the initial probe.
            ensure!(
                header[12..20] != [0; 8],
                ImageSourceError::ExternalReferences
            );
            check_sparse_vmdk(file, &header, metadata.len())?;
            return Ok(ImageFormat::Vmdk);
        }
        b"COWD" => bail!(ImageSourceError::Invalid),
        _ => {}
    }
    if header.starts_with(b"vhdxfile") {
        check_vhdx(file, metadata.len())?;
        return Ok(ImageFormat::Vhdx);
    }
    if header[64..68] == [0x7f, 0x10, 0xda, 0xbe] {
        return Ok(ImageFormat::Vdi);
    }
    if metadata.len() >= 512 {
        let mut footer = [0; 512];
        file.read_exact_at(&mut footer, metadata.len() - 512)?;
        for candidate in [&header, &footer] {
            if candidate.starts_with(b"conectix") {
                ensure!(
                    matches!(candidate[60..64], [0, 0, 0, 2 | 3]),
                    ImageSourceError::ExternalReferences
                );
            }
        }
        if header.starts_with(b"conectix") || footer.starts_with(b"conectix") {
            return Ok(ImageFormat::Vhd);
        }
    }
    // A descriptor can start with a comment or with its version line.
    let mut probe = [0; 4096];
    let probe_len = metadata.len().min(probe.len() as u64) as usize;
    file.read_exact_at(&mut probe[..probe_len], 0)?;
    let descriptor = probe[..probe_len]
        .split(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .find(|line| !line.iter().all(u8::is_ascii_whitespace) && !line.starts_with(b"#"))
        .is_some_and(|line| {
            matches!(line, b"version=1" | b"version=2" | b"version=3")
                || line.starts_with(b"createType")
        });
    ensure!(
        !probe.starts_with(b"# Disk DescriptorFile") && !descriptor,
        ImageSourceError::ExternalReferences
    );
    Ok(ImageFormat::Raw)
}

fn read_span(file: &File, offset: u64, size: u64, length: u64, max: u64) -> Result<Vec<u8>> {
    ensure!(
        size <= max && offset.checked_add(size).is_some_and(|end| end <= length),
        ImageSourceError::Invalid
    );
    let mut data = vec![0; size as usize];
    file.read_exact_at(&mut data, offset)?;
    Ok(data)
}

fn le_u64(bytes: &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(
        bytes.try_into().context(ImageSourceError::Invalid)?,
    ))
}

fn le_u32(bytes: &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(
        bytes.try_into().context(ImageSourceError::Invalid)?,
    ))
}

fn be_u32(bytes: &[u8]) -> Result<u32> {
    Ok(u32::from_be_bytes(
        bytes.try_into().context(ImageSourceError::Invalid)?,
    ))
}

fn check_qcow_extensions(file: &File, header: &[u8; 512], version: u32, length: u64) -> Result<()> {
    let cluster_bits = be_u32(&header[20..24])?;
    ensure!((9..=21).contains(&cluster_bits), ImageSourceError::Invalid);
    let cluster_size = 1u64 << cluster_bits;
    let start = if version == 2 {
        72
    } else {
        u64::from(be_u32(&header[100..104])?)
    };
    ensure!(
        start >= if version == 2 { 72 } else { 104 } && start <= cluster_size,
        ImageSourceError::Invalid
    );
    let extensions = read_span(file, start, cluster_size - start, length, 1 << 21)?;
    let mut rest = extensions.as_slice();
    while let Some(record) = rest.get(..8) {
        let kind = be_u32(&record[..4])?;
        if kind == 0 {
            break;
        }
        ensure!(kind != 0x44415441, ImageSourceError::ExternalReferences);
        let length = u64::from(be_u32(&record[4..])?).div_ceil(8) * 8;
        ensure!(length <= (rest.len() - 8) as u64, ImageSourceError::Invalid);
        rest = &rest[8 + length as usize..];
    }
    Ok(())
}

fn check_sparse_vmdk(file: &File, header: &[u8; 512], length: u64) -> Result<()> {
    const SECTOR: u64 = 512;
    ensure!(length % SECTOR == 0, ImageSourceError::Invalid);
    let capacity = le_u64(&header[12..20])?;
    let offset = le_u64(&header[28..36])?
        .checked_mul(SECTOR)
        .context(ImageSourceError::Invalid)?;
    let size = le_u64(&header[36..44])?
        .checked_mul(SECTOR)
        .context(ImageSourceError::Invalid)?;
    ensure!(
        offset >= SECTOR && size >= SECTOR,
        ImageSourceError::Invalid
    );
    let descriptor = read_span(file, offset, size, length, 1 << 20)?;
    let descriptor = descriptor
        .split(|byte| *byte == 0)
        .next()
        .context(ImageSourceError::Invalid)?;
    let descriptor = std::str::from_utf8(descriptor).context(ImageSourceError::Invalid)?;
    let mut kind = None;
    let mut parent_cid = None;
    let mut extent = false;
    for line in descriptor
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        if let Some((key, value)) = line.split_once('=') {
            match key.trim() {
                "createType" if kind.is_none() => kind = Some(value.trim()),
                "parentCID" if parent_cid.is_none() => parent_cid = Some(value.trim()),
                "version" | "CID" | "encoding" => {}
                "isNativeSnapshot" if value.trim() == "\"no\"" => {}
                key if key.starts_with("ddb.") => {}
                _ => bail!(ImageSourceError::ExternalReferences),
            }
        } else {
            let (prefix, filename) = line.split_once('"').context(ImageSourceError::Invalid)?;
            let filename = filename
                .strip_suffix('"')
                .context(ImageSourceError::Invalid)?;
            let fields = prefix.split_whitespace().collect::<Vec<_>>();
            // In these sparse variants the sole extent is the enclosing file.
            // Its embedded basename can differ after a file is renamed.
            ensure!(
                !extent
                    && fields.len() == 3
                    && fields[0] == "RW"
                    && fields[1].parse::<u64>().ok() == Some(capacity)
                    && fields[2] == "SPARSE"
                    && !filename.is_empty()
                    && !matches!(filename, "." | "..")
                    && !filename.contains(['/', '\\', ':', '"']),
                ImageSourceError::ExternalReferences
            );
            extent = true;
        }
    }
    ensure!(
        extent
            && matches!(kind, Some("\"monolithicSparse\"" | "\"streamOptimized\""))
            && parent_cid.is_some_and(|cid| cid.eq_ignore_ascii_case("ffffffff")),
        ImageSourceError::ExternalReferences
    );
    // Some stream-optimized writers put the authoritative header in a footer.
    if le_u64(&header[56..64])? == u64::MAX {
        let offset = length
            .checked_sub(1024)
            .context(ImageSourceError::Invalid)?;
        let footer = read_span(file, offset, 512, length, 512)?;
        ensure!(
            kind == Some("\"streamOptimized\"")
                && footer[..4] == *b"KDMV"
                && footer[4..44] == header[4..44]
                && le_u64(&footer[56..64])? != u64::MAX,
            ImageSourceError::Invalid
        );
    }
    // Older QEMU versions also look for a parent hint directly after the header.
    let early = read_span(
        file,
        SECTOR,
        (length - SECTOR).min(20 * SECTOR),
        length,
        20 * SECTOR,
    )?;
    ensure!(
        !early
            .windows(18)
            .any(|window| window == b"parentFileNameHint"),
        ImageSourceError::ExternalReferences
    );
    Ok(())
}

fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82f63b78 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn vhdx_header(file: &File, offset: u64, length: u64) -> Result<Option<(u64, Vec<u8>)>> {
    let mut header = read_span(file, offset, 4096, length, 4096)?;
    let expected = le_u32(&header[4..8])?;
    header[4..8].fill(0);
    if !header.starts_with(b"head") || header[66..68] != [1, 0] || crc32c(&header) != expected {
        return Ok(None);
    }
    header[4..8].copy_from_slice(&expected.to_le_bytes());
    Ok(Some((le_u64(&header[8..16])?, header)))
}

fn check_vhdx(file: &File, length: u64) -> Result<()> {
    const METADATA: u128 = 0x6e880f055f57feb84b9a47908b7ca206;
    const FILE_PARAMETERS: u128 = 0x6be744aaf033b6b34d43fa36caa16737;
    const PARENT_LOCATOR: u128 = 0x0cab3448d8d3f7ab454db30ba8d35f2d;
    let guid = |bytes: &[u8]| -> Result<u128> {
        Ok(u128::from_le_bytes(
            bytes.try_into().context(ImageSourceError::Invalid)?,
        ))
    };
    let first = vhdx_header(file, 65536, length)?;
    let second = vhdx_header(file, 131072, length)?;
    let active = match (first, second) {
        (Some((seq1, header1)), Some((seq2, header2))) => match seq1.cmp(&seq2) {
            std::cmp::Ordering::Greater => header1,
            std::cmp::Ordering::Less => header2,
            std::cmp::Ordering::Equal if header1[..80] == header2[..80] => header1,
            std::cmp::Ordering::Equal => bail!(ImageSourceError::InvalidVhdxHeaders),
        },
        (Some((_, header)), None) | (None, Some((_, header))) => header,
        (None, None) => bail!(ImageSourceError::InvalidVhdxHeaders),
    };
    // An active log could change the metadata QEMU sees after opening.
    ensure!(active[48..64] == [0; 16], ImageSourceError::ActiveVhdxLog);
    let mut found = false;
    for offset in [196608, 262144] {
        let table = read_span(file, offset, 65536, length, 65536)?;
        if !table.starts_with(b"regi") {
            continue;
        }
        let count = le_u32(&table[8..12])? as usize;
        ensure!(count <= 2047, ImageSourceError::Invalid);
        for entry in table[16..].chunks_exact(32).take(count) {
            if guid(&entry[..16])? != METADATA {
                continue;
            }
            let offset = le_u64(&entry[16..24])?;
            let size = u64::from(le_u32(&entry[24..28])?);
            ensure!(size >= 65536, ImageSourceError::Invalid);
            let metadata = read_span(file, offset, 65536, length, 65536)?;
            ensure!(metadata.starts_with(b"metadata"), ImageSourceError::Invalid);
            let count = usize::from(u16::from_le_bytes([metadata[10], metadata[11]]));
            ensure!(count <= 2047, ImageSourceError::Invalid);
            let mut parameters = false;
            for item in metadata[32..].chunks_exact(32).take(count) {
                match guid(&item[..16])? {
                    PARENT_LOCATOR => bail!(ImageSourceError::ExternalReferences),
                    FILE_PARAMETERS => {
                        ensure!(
                            !parameters && le_u32(&item[20..24])? == 8,
                            ImageSourceError::Invalid
                        );
                        let start = u64::from(le_u32(&item[16..20])?);
                        ensure!(
                            start >= 65536 && start + 8 <= size,
                            ImageSourceError::Invalid
                        );
                        let start = offset
                            .checked_add(start)
                            .context(ImageSourceError::Invalid)?;
                        let values = read_span(file, start, 8, length, 8)?;
                        ensure!(
                            le_u32(&values[4..])? & 2 == 0,
                            ImageSourceError::ExternalReferences
                        );
                        parameters = true;
                    }
                    _ => {}
                }
            }
            ensure!(parameters, ImageSourceError::Invalid);
            found = true;
        }
    }
    ensure!(found, ImageSourceError::Invalid);
    Ok(())
}

impl ImageConversionBackend for QemuImgBackend {
    fn info(&self, source: &Path) -> Result<ImageConversionInfo> {
        let file = File::open(source)?;
        let format = checked_format(&file)?;
        let output = Self::execute(
            file,
            &[
                "info",
                "--output=json",
                "-f",
                &Self::driver(&format),
                "/proc/self/fd/0",
            ],
        )?;
        let value: serde_json::Value = serde_json::from_slice(&output)?;
        ensure!(
            value["format"] == Self::driver(&format),
            ImageSourceError::Invalid
        );
        ensure!(
            value.get("backing-filename").is_none()
                && value.get("full-backing-filename").is_none()
                && value.pointer("/format-specific/data/data-file").is_none(),
            ImageSourceError::ExternalReferences
        );
        if let Some(extents) = value
            .pointer("/format-specific/data/extents")
            .and_then(serde_json::Value::as_array)
        {
            ensure!(
                extents.len() == 1 && extents[0]["filename"] == "/proc/self/fd/0",
                ImageSourceError::ExternalReferences
            );
        }
        Ok(ImageConversionInfo {
            format,
            virtual_size: value["virtual-size"]
                .as_u64()
                .context(ImageSourceError::Invalid)?,
            actual_size: value["actual-size"].as_u64().unwrap_or_default(),
            backing_file: None,
        })
    }

    fn convert_to_raw(&self, source: &Path, format: ImageFormat, destination: &Path) -> Result<()> {
        let file = File::open(source)?;
        ensure!(checked_format(&file)? == format, ImageSourceError::Invalid);
        let destination = destination.to_str().context("invalid image destination")?;
        Self::execute(
            file,
            &[
                "convert",
                "-n",
                "-f",
                &Self::driver(&format),
                "-O",
                "raw",
                "/proc/self/fd/0",
                destination,
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspect(bytes: &[u8]) -> Result<ImageFormat> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), bytes)?;
        checked_format(file.as_file())
    }

    #[test]
    fn rejects_external_metadata_before_qemu_opens_an_image() {
        let mut qcow = [0; 512];
        qcow[..8].copy_from_slice(b"QFI\xfb\0\0\0\x03");
        qcow[15] = 104;
        let backing_file = inspect(&qcow).unwrap_err();
        qcow[15] = 0;
        qcow[79] = 4;
        let external_data = inspect(&qcow).unwrap_err();
        qcow[79] = 0;
        qcow[23] = 9;
        qcow[103] = 104;
        qcow[104..108].copy_from_slice(b"DATA");
        let external_extension = inspect(&qcow).unwrap_err();

        let mut vmdk = [0; 512];
        vmdk[..4].copy_from_slice(b"KDMV");
        vmdk[28] = 1;
        let embedded_descriptor = inspect(&vmdk).unwrap_err();
        vmdk[12] = 1;
        vmdk[28] = 24;
        vmdk[36] = 1;
        let mut sparse_child = vec![0; 25 * 512];
        sparse_child[..512].copy_from_slice(&vmdk);
        let hint = b"parentFileNameHint=\"outside.vmdk\"";
        sparse_child[24 * 512..24 * 512 + hint.len()].copy_from_slice(hint);
        let sparse_parent = inspect(&sparse_child).unwrap_err();
        let text_descriptor = inspect(b"# Disk DescriptorFile\ncreateType = \"monolithicFlat\"\nRW 4096 FLAT \"external.raw\" 0").unwrap_err();

        let mut vhd = [0; 512];
        vhd[..8].copy_from_slice(b"conectix");
        vhd[63] = 4;
        let differencing_vhd = inspect(&vhd).unwrap_err();

        for error in [
            backing_file,
            external_data,
            external_extension,
            embedded_descriptor,
            sparse_parent,
            text_descriptor,
            differencing_vhd,
        ] {
            assert!(matches!(
                error.downcast_ref::<ImageSourceError>(),
                Some(ImageSourceError::ExternalReferences)
            ));
        }
    }

    #[test]
    fn rejects_conflicting_vmdk_footer_and_vhdx_parent_flag() {
        let mut vmdk = vec![0; 2048];
        vmdk[..4].copy_from_slice(b"KDMV");
        vmdk[12] = 1;
        vmdk[28] = 1;
        vmdk[36] = 1;
        vmdk[56..64].fill(255);
        let text = b"version=1\nCID=12345678\nparentCID=ffffffff\ncreateType=\"streamOptimized\"\nRW 1 SPARSE \"disk.vmdk\"\n";
        vmdk[512..512 + text.len()].copy_from_slice(text);
        vmdk.copy_within(..512, 1024);
        vmdk[1024 + 28] = 2;
        assert!(inspect(&vmdk).is_err());

        let mut vhdx = vhdx_fixture();
        set_vhdx_header(&mut vhdx, 65536, 1, false);
        assert_eq!(inspect(&vhdx).unwrap(), ImageFormat::Vhdx);
        vhdx[393216 + 4] = 2;
        assert!(matches!(
            inspect(&vhdx)
                .unwrap_err()
                .downcast_ref::<ImageSourceError>(),
            Some(ImageSourceError::ExternalReferences)
        ));
    }

    fn vhdx_fixture() -> Vec<u8> {
        let mut vhdx = vec![0; 393216 + 8];
        vhdx[..8].copy_from_slice(b"vhdxfile");
        let table = 196608;
        vhdx[table..table + 4].copy_from_slice(b"regi");
        vhdx[table + 8] = 1;
        vhdx[table + 16..table + 32]
            .copy_from_slice(&0x6e880f055f57feb84b9a47908b7ca206u128.to_le_bytes());
        vhdx[table + 32..table + 40].copy_from_slice(&327680u64.to_le_bytes());
        vhdx[table + 40..table + 44].copy_from_slice(&65544u32.to_le_bytes());
        let metadata = 327680;
        vhdx[metadata..metadata + 8].copy_from_slice(b"metadata");
        vhdx[metadata + 10] = 1;
        vhdx[metadata + 32..metadata + 48]
            .copy_from_slice(&0x6be744aaf033b6b34d43fa36caa16737u128.to_le_bytes());
        vhdx[metadata + 48..metadata + 52].copy_from_slice(&65536u32.to_le_bytes());
        vhdx[metadata + 52] = 8;
        vhdx
    }

    fn set_vhdx_header(bytes: &mut [u8], offset: usize, sequence: u64, has_log: bool) {
        let header = &mut bytes[offset..offset + 4096];
        header.fill(0);
        header[..4].copy_from_slice(b"head");
        header[8..16].copy_from_slice(&sequence.to_le_bytes());
        header[48] = u8::from(has_log);
        header[66] = 1;
        let checksum = crc32c(header);
        header[4..8].copy_from_slice(&checksum.to_le_bytes());
    }

    #[test]
    fn vhdx_checks_only_the_highest_valid_sequence_for_an_active_log() {
        assert_eq!(crc32c(b"123456789"), 0xe3069283);
        let mut vhdx = vhdx_fixture();
        assert!(inspect(&vhdx).is_err());
        set_vhdx_header(&mut vhdx, 65536, 1, true);
        set_vhdx_header(&mut vhdx, 131072, 2, false);
        assert_eq!(inspect(&vhdx).unwrap(), ImageFormat::Vhdx);
        set_vhdx_header(&mut vhdx, 65536, 3, true);
        assert!(matches!(
            inspect(&vhdx)
                .unwrap_err()
                .downcast_ref::<ImageSourceError>(),
            Some(ImageSourceError::ActiveVhdxLog)
        ));
        vhdx[65536 + 100] = 1;
        assert_eq!(inspect(&vhdx).unwrap(), ImageFormat::Vhdx);
    }

    #[test]
    fn accepts_vmware_descriptor_metadata_for_a_standalone_vmdk() {
        let mut image = [0; 1024];
        image[..4].copy_from_slice(b"KDMV");
        image[12] = 1;
        image[28] = 1;
        image[36] = 1;
        let descriptor = b"version=1\nencoding=\"UTF-8\"\nCID=12345678\nparentCID=ffffffff\nisNativeSnapshot=\"no\"\ncreateType=\"monolithicSparse\"\nRW 1 SPARSE \"disk.vmdk\"\n";
        image[512..512 + descriptor.len()].copy_from_slice(descriptor);
        assert_eq!(inspect(&image).unwrap(), ImageFormat::Vmdk);
        let snapshot = image.windows(4).position(|part| part == b"\"no\"").unwrap();
        image[snapshot..snapshot + 4].copy_from_slice(b"\"on\"");
        assert!(matches!(
            inspect(&image)
                .unwrap_err()
                .downcast_ref::<ImageSourceError>(),
            Some(ImageSourceError::ExternalReferences)
        ));
    }

    #[test]
    #[ignore = "requires qemu-img installed"]
    fn converts_generated_images_in_all_supported_upload_formats() {
        let directory = tempfile::tempdir().unwrap();
        let backend = QemuImgBackend::new();
        for (driver, format) in [
            ("raw", ImageFormat::Raw),
            ("qcow2", ImageFormat::Qcow2),
            ("vmdk", ImageFormat::Vmdk),
            ("vpc", ImageFormat::Vhd),
            ("vhdx", ImageFormat::Vhdx),
        ] {
            let source = directory.path().join(driver);
            assert!(Command::new("qemu-img")
                .args(["create", "-q", "-f", driver])
                .arg(&source)
                .arg("4M")
                .status()
                .unwrap()
                .success());
            let info = backend.info(&source).unwrap();
            assert_eq!(info.format, format);
            let output = directory.path().join("output");
            let destination = File::create(&output).unwrap();
            destination.set_len(info.virtual_size).unwrap();
            drop(destination);
            backend.convert_to_raw(&source, format, &output).unwrap();
            assert_eq!(std::fs::metadata(output).unwrap().len(), info.virtual_size);
        }
    }

    #[test]
    fn raw_and_self_contained_headers_select_explicit_drivers() {
        assert_eq!(inspect(&[0; 512]).unwrap(), ImageFormat::Raw);
        let mut qcow = [0; 512];
        qcow[..8].copy_from_slice(b"QFI\xfb\0\0\0\x03");
        qcow[23] = 9;
        qcow[103] = 104;
        assert_eq!(inspect(&qcow).unwrap(), ImageFormat::Qcow2);
        let mut vhd = [0; 512];
        vhd[..8].copy_from_slice(b"conectix");
        vhd[63] = 3;
        assert_eq!(inspect(&vhd).unwrap(), ImageFormat::Vhd);
        assert!(inspect(b"vhdxfile").is_err());
    }
}
