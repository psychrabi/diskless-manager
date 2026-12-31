//! The Windows editions held by an installer ISO.
//!
//! Setup media stores every edition as a numbered image in one
//! `sources/install.wim`. Their names are in the uncompressed XML metadata of
//! that file, so listing them reads a few kilobytes.

use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    process::Command,
};

const MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WindowsEdition {
    /// Number of the image in `install.wim`, starting at 1.
    pub index: u32,
    pub name: String,
}

/// List the editions of a cataloged Windows ISO. Blocking: the ISO is mounted
/// read-only for the duration of the call.
pub fn windows_editions(iso: &Path) -> Result<Vec<WindowsEdition>> {
    // Kept out of TempDir's recursive removal, which must never enter a mount.
    let directory = tempfile::Builder::new()
        .prefix("diskless-windows-iso-")
        .tempdir()
        .context("could not create a mount point for the Windows ISO")?
        .keep();
    let mounted = run(Command::new("mount")
        .args(["-t", "udf,iso9660", "-o", "ro,loop,nosuid,nodev,noexec"])
        .arg(iso)
        .arg(&directory))
    .context("could not open the Windows ISO");
    let editions = mounted.and_then(|()| {
        let editions = File::open(directory.join("sources/install.wim"))
            .context("the ISO has no sources/install.wim")
            .and_then(|mut wim| read_editions(&mut wim));
        run(Command::new("umount").arg(&directory)).context("could not close the Windows ISO")?;
        editions
    });
    if let Err(error) = std::fs::remove_dir(&directory) {
        tracing::warn!(path = %directory.display(), %error, "could not remove the Windows ISO mount point");
    }
    editions
}

fn run(command: &mut Command) -> Result<()> {
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn read_editions(wim: &mut (impl Read + Seek)) -> Result<Vec<WindowsEdition>> {
    let mut header = [0u8; 96];
    wim.read_exact(&mut header)
        .context("install.wim is truncated")?;
    ensure!(
        header.starts_with(b"MSWIM\0\0\0"),
        "install.wim is not a Windows image file"
    );
    // The XML resource entry: 7-byte size, 1 flag byte, 8-byte offset.
    let number = |at: usize| {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&header[at..at + 8]);
        u64::from_le_bytes(bytes)
    };
    let size = number(72) & 0x00ff_ffff_ffff_ffff;
    ensure!(
        size > 0 && size <= MAX_METADATA_BYTES,
        "install.wim has unusable metadata"
    );
    wim.seek(SeekFrom::Start(number(80)))?;
    let mut metadata = Vec::new();
    wim.take(size).read_to_end(&mut metadata)?;
    ensure!(
        metadata.len() as u64 == size,
        "install.wim metadata is truncated"
    );
    let units: Vec<u16> = metadata
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let editions = parse_editions(&String::from_utf16_lossy(&units));
    ensure!(!editions.is_empty(), "install.wim lists no Windows edition");
    Ok(editions)
}

fn parse_editions(xml: &str) -> Vec<WindowsEdition> {
    xml.split("<IMAGE ")
        .skip(1)
        .filter_map(|image| {
            let (attributes, body) = image.split_once('>')?;
            let index = attributes
                .split_once("INDEX=\"")?
                .1
                .split_once('"')?
                .0
                .parse()
                .ok()?;
            let body = body.split("</IMAGE>").next()?;
            let name = element(body, "DISPLAYNAME")
                .or_else(|| element(body, "NAME"))
                .unwrap_or_else(|| format!("Edition {index}"));
            Some(WindowsEdition { index, name })
        })
        .collect()
}

fn element(xml: &str, name: &str) -> Option<String> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    let (value, _) = rest.split_once(&format!("</{name}>"))?;
    let value = value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn wim(xml: &str) -> Vec<u8> {
        let metadata: Vec<u8> = std::iter::once(0xfeff)
            .chain(xml.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut file = vec![0u8; 300];
        file[..8].copy_from_slice(b"MSWIM\0\0\0");
        file[72..80].copy_from_slice(&(metadata.len() as u64).to_le_bytes());
        file[79] = 0x02; // The flag byte is not part of the size.
        file[80..88].copy_from_slice(&300u64.to_le_bytes());
        file.extend(metadata);
        file
    }

    #[test]
    fn lists_every_edition_with_its_image_number() {
        let file = wim(concat!(
            "<WIM><TOTALBYTES>9</TOTALBYTES>",
            "<IMAGE INDEX=\"1\"><WINDOWS><EDITIONID>Core</EDITIONID></WINDOWS>",
            "<NAME>Windows 11 Home</NAME><DISPLAYNAME>Windows 11 Home</DISPLAYNAME></IMAGE>",
            "<IMAGE INDEX=\"6\"><NAME>Pro &amp; tools</NAME></IMAGE>",
            "<IMAGE INDEX=\"7\"></IMAGE></WIM>",
        ));
        let editions = read_editions(&mut Cursor::new(file)).unwrap();
        let listed: Vec<_> = editions
            .iter()
            .map(|edition| (edition.index, edition.name.as_str()))
            .collect();
        assert_eq!(
            listed,
            [(1, "Windows 11 Home"), (6, "Pro & tools"), (7, "Edition 7")]
        );
    }

    #[test]
    fn rejects_files_without_usable_metadata() {
        let valid = wim("<WIM><IMAGE INDEX=\"1\"><NAME>Pro</NAME></IMAGE></WIM>");
        let mut foreign = valid.clone();
        foreign[0] = b'X';
        let mut oversized = valid.clone();
        oversized[72..79].fill(0xff);
        let truncated = valid[..valid.len() - 2].to_vec();
        for file in [foreign, oversized, truncated, vec![0; 20], wim("<WIM/>")] {
            assert!(read_editions(&mut Cursor::new(file)).is_err());
        }
    }

    /// Needs root: `DISKLESS_WINDOWS_ISO=/path/to.iso`.
    #[test]
    #[ignore = "mounts a real Windows ISO and needs root"]
    fn real_iso_lists_its_editions() {
        let iso = std::env::var("DISKLESS_WINDOWS_ISO").expect("DISKLESS_WINDOWS_ISO");
        let editions = windows_editions(Path::new(&iso)).unwrap();
        println!("{editions:?}");
        assert!(!editions.is_empty());
    }
}
