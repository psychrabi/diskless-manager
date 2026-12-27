//! Download only the common NIC packages pinned by Microsoft's Catalog update ID and CAB digest.
use super::driver_injection::{NetworkDriverInjectionPlugin, NetworkDriverPackage};
use anyhow::{bail, Context, Result};
use reqwest::{Client, Response, Url};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::time::Duration;
use uuid::Uuid;

const CATALOG: &str = "https://www.catalog.update.microsoft.com/DownloadDialog.aspx";
const CDN: &str = "https://catalog.s.download.windowsupdate.com/";
const MAX_CAB_BYTES: usize = 32 * 1024 * 1024;
const MAX_CATALOG_BYTES: usize = 1024 * 1024;

struct CatalogPackage {
    name: &'static str,
    update: &'static str,
    sha256: &'static str,
    path: &'static str,
}

const PACKAGES: &[CatalogPackage] = &[
    CatalogPackage {
        name: "Realtek RTL8111/8168 and RTL8125/8126/8127",
        update: "4a9f6718-a7f9-4e6e-9fa9-ed3daeae02c3",
        sha256: "b5b7ace9d8b7ab59811cbdf0f211e65761672bef1091928b92b53e8236e9ce83",
        path: "c/msdownload/update/driver/drvs/2026/12/9cef6314-6036-4d80-8392-3ddd30e69cd6_dd1f89c6e5a8f53d995230b582dc55ba87db855f.cab",
    },
    CatalogPackage {
        name: "Intel I217/I218/I219",
        update: "7aff23ed-4cc6-4572-bcb4-b3975f54d11b",
        sha256: "b4d8f496796667bfedc2fe196485904b37cfa0b3242b259c13ffa1e65cfe7fcf",
        path: "d/msdownload/update/driver/drvs/2026/10/ed9e2c55-ef69-4fd2-b58b-3d6a285e5e33_5a1c4f057b2fb26735579312e1cb773ded31cc9f.cab",
    },
    CatalogPackage {
        name: "Intel I225/I226 (Windows 10)",
        update: "0a3d1023-a4ed-4be8-a883-ddbe459562d4",
        sha256: "64f96b733c57317122433d6e956e19af9793a827a03f66cf22a1b465132b7070",
        path: "d/msdownload/update/driver/drvs/2025/03/feb4cd83-9ec0-45a9-b43c-710ae8d13101_ad2f08d91ffd5f98d85b806ee0030ccad3fb11c5.cab",
    },
    CatalogPackage {
        name: "Intel I225/I226 (Windows 11)",
        update: "fb91283a-9f24-4f9c-98ae-b905123a372c",
        sha256: "7abdc0ebcf2b7c9b3809d0336e265dabc038c020b6d4a40d43ed8de1d1bff70f",
        path: "c/msdownload/update/driver/drvs/2026/12/285abd66-6ec3-4f37-90d3-a47b89127382_e89f420c6713225bc8872336cfa31adf6681dce6.cab",
    },
];

#[derive(Debug, Default, Serialize)]
pub struct CatalogImport {
    pub packages: Vec<NetworkDriverPackage>,
    pub failures: Vec<String>,
}

/// One unavailable package leaves the other packages available for import.
pub async fn import_common(plugin: NetworkDriverInjectionPlugin) -> Result<CatalogImport> {
    let http = Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?;
    let mut result = CatalogImport::default();
    for package in PACKAGES {
        match import_one(&http, &plugin, package).await {
            Ok(imported) => result.packages.push(imported),
            Err(error) => result.failures.push(format!("{}: {error:#}", package.name)),
        }
    }
    Ok(result)
}

async fn import_one(
    http: &Client,
    plugin: &NetworkDriverInjectionPlugin,
    package: &CatalogPackage,
) -> Result<NetworkDriverPackage> {
    let id = Uuid::parse_str(package.update)?;
    let lookup = plugin.clone();
    if let Some(existing) = tokio::task::spawn_blocking(move || {
        Ok::<_, anyhow::Error>(lookup.list()?.into_iter().find(|driver| {
            driver.id == id.to_string() && lookup.package_directory(&driver.id).is_ok()
        }))
    })
    .await??
    {
        return Ok(existing);
    }
    let direct = format!("{CDN}{}", package.path);
    let bytes = match tokio::time::timeout(Duration::from_secs(60), async {
        match fetch_verified(http, &direct, package.sha256).await {
            Ok(bytes) => Ok(bytes),
            Err(direct_error) => {
                let ids = serde_json::json!([{
                    "size": 0, "languages": "", "uidInfo": package.update, "updateID": package.update,
                }]).to_string();
                let response = http.post(CATALOG).form(&[("updateIDs", ids)]).send().await
                    .with_context(|| format!("Catalog lookup after direct download failed ({direct_error:#})"))?;
                let page = String::from_utf8(response_bytes(response, MAX_CATALOG_BYTES).await?)?;
                let url = catalog_cab_url(&page).context("Microsoft Catalog returned no approved CAB URL")?;
                fetch_verified(http, url, package.sha256).await
            }
        }
    }).await {
        Ok(result) => result?,
        Err(_) => bail!("Microsoft Catalog download timed out"),
    };
    let plugin = plugin.clone();
    tokio::task::spawn_blocking(move || plugin.import_verified_cab(id, &bytes)).await?
}

fn catalog_cab_url(page: &str) -> Option<&str> {
    page.split(['\'', '"']).find(|candidate| {
        Url::parse(candidate).is_ok_and(|url| {
            url.scheme() == "https"
                && matches!(
                    url.host_str(),
                    Some("catalog.s.download.windowsupdate.com" | "download.windowsupdate.com")
                )
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path().ends_with(".cab")
        })
    })
}

async fn fetch_verified(http: &Client, url: &str, expected: &str) -> Result<Vec<u8>> {
    let bytes = response_bytes(http.get(url).send().await?, MAX_CAB_BYTES).await?;
    verify_cab(&bytes, expected)?;
    Ok(bytes)
}

fn verify_cab(bytes: &[u8], expected: &str) -> Result<()> {
    if !bytes.starts_with(b"MSCF") || format!("{:x}", Sha256::digest(bytes)) != expected {
        bail!("download does not match the pinned Microsoft CAB");
    }
    Ok(())
}

async fn response_bytes(response: Response, limit: usize) -> Result<Vec<u8>> {
    let mut response = response.error_for_status()?;
    if !response.status().is_success() {
        bail!("Microsoft returned HTTP {}", response.status());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - bytes.len() {
            bail!("Microsoft response exceeds the download size limit");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "downloads pinned CABs from Microsoft and needs 7z and an ISO builder"]
    async fn microsoft_packages_import_into_an_isolated_catalog() {
        let root = tempfile::tempdir().unwrap();
        let plugin = NetworkDriverInjectionPlugin::new(root.path());
        let result = import_common(plugin.clone()).await.unwrap();
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert_eq!(result.packages.len(), PACKAGES.len());
        let repeated = import_common(plugin.clone()).await.unwrap();
        assert_eq!(repeated.packages.len(), PACKAGES.len());
        assert_eq!(plugin.list().unwrap().len(), PACKAGES.len());
    }

    #[test]
    fn catalog_links_and_cab_bytes_must_match_the_pins() {
        let allowed = "https://catalog.s.download.windowsupdate.com/c/file.cab";
        let html = format!("'http://download.windowsupdate.com/file.cab' 'https://download.windowsupdate.com.evil.example/file.cab' '{allowed}'");
        assert_eq!(catalog_cab_url(&html), Some(allowed));
        assert!(catalog_cab_url("'https://evil.example/file.cab'").is_none());
        let bytes = b"MSCF synthetic archive";
        let digest = format!("{:x}", Sha256::digest(bytes));
        assert!(verify_cab(bytes, &digest).is_ok());
        assert!(verify_cab(b"MSCF tampered", &digest).is_err());
    }
}
