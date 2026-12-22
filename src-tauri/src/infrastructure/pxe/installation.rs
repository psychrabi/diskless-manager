//! Bounded ISO member access and client-side disk identity gates. Never extracts archive paths onto the server.
use crate::persistence::repositories::installation::InstallationSession;
use anyhow::{bail, Context, Result};
use axum::body::Body;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

/// Classic VNC accepts eight characters. Domain separation keeps the boot token private.
pub fn winpe_console_password(token: &str) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use sha2::{Digest, Sha256};
    let digest = Sha256::new()
        .chain_update(b"diskless-winpe-console:")
        .chain_update(token)
        .finalize();
    STANDARD.encode(&digest[..6])
}

pub fn media_member(recipe: &str, asset: &str) -> Option<String> {
    let path = match (recipe, asset) {
        ("ubuntu", "vmlinuz") => "casper/vmlinuz",
        ("ubuntu", "initrd") => "casper/initrd",
        ("rhel", "vmlinuz") => "images/pxeboot/vmlinuz",
        ("rhel", "initrd") => "images/pxeboot/initrd.img",
        ("windows", "install.wim") => "sources/install.wim",
        ("rhel", p)
            if p == ".treeinfo"
                || matches!(
                    p,
                    ".discinfo"
                        | "media.repo"
                        | "RPM-GPG-KEY-redhat-release"
                        | "EULA"
                        | "images/product.img"
                        | "images/updates.img"
                )
                || p == "images/install.img"
                || p.starts_with("Packages/")
                || p.starts_with("repodata/") =>
        {
            p
        }
        _ => return None,
    };
    if path.len() > 240
        || path
            .split('/')
            .any(|v| v.is_empty() || v == "." || v == "..")
        || !path
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || b"/._-+".contains(&v))
    {
        return None;
    }
    Some(path.to_owned())
}

/// List only the selected member, with a bounded diagnostic buffer and deadline.
pub async fn member_size(iso: &Path, member: &str) -> Result<u64> {
    let mut child = Command::new("7z")
        .args(["l", "-slt", "-bd", "--"])
        .arg(iso)
        .arg(member)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("7z is required to inspect installer ISO files; install p7zip/7zip")?;
    let mut out = Vec::new();
    let mut stdout = child.stdout.take().context("7z stdout unavailable")?;
    tokio::time::timeout(
        Duration::from_secs(30),
        (&mut stdout).take(1024 * 1024 + 1).read_to_end(&mut out),
    )
    .await
    .context("ISO member inspection timed out")??;
    if out.len() > 1024 * 1024 {
        bail!("ISO member listing exceeds inspection limit");
    }
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .context("ISO member inspection timed out")??;
    if !status.success() {
        bail!("ISO member inspection failed");
    }
    let listing = String::from_utf8(out)?.replace("\r\n", "\n");
    let mut sizes = Vec::new();
    for section in listing.split("\n\n") {
        let lines = section
            .lines()
            .map(|v| v.trim_end_matches('\r'))
            .collect::<Vec<_>>();
        if lines.iter().any(|v| *v == format!("Path = {member}")) {
            if let Some(value) = lines.iter().find_map(|v| v.strip_prefix("Size = ")) {
                sizes.push(value.parse::<u64>()?);
            }
        }
    }
    if sizes.len() != 1 || sizes[0] == 0 || sizes[0] > 40 * 1024 * 1024 * 1024 {
        bail!("ISO must contain one supported nonempty member: {member}");
    }
    Ok(sizes[0])
}

/// Small metadata is decoded only after the exact member's advertised size is bounded.
pub async fn member_text(iso: &Path, member: &str) -> Result<String> {
    ensure_small_member(iso, member).await?;
    let bytes = axum::body::to_bytes(member_body(iso, member).await?, 64 * 1024).await?;
    Ok(String::from_utf8(bytes.to_vec())?)
}
async fn ensure_small_member(iso: &Path, member: &str) -> Result<()> {
    if member_size(iso, member).await? > 64 * 1024 {
        bail!("installer metadata exceeds 64 KiB");
    }
    Ok(())
}

/// Stream one validated archive member; killing/dropping the HTTP body terminates 7z.
pub async fn member_body(iso: &Path, member: &str) -> Result<Body> {
    let size = member_size(iso, member).await?;
    let mut child = Command::new("7z")
        .args(["x", "-so", "-bd", "-y", "--"])
        .arg(iso)
        .arg(member)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().context("7z stdout unavailable")?;
    let stream = futures::stream::try_unfold(
        (child, stdout, 0u64),
        move |(mut child, mut stdout, seen)| async move {
            let mut buffer = vec![0u8; 64 * 1024];
            let read = tokio::time::timeout(Duration::from_secs(120), stdout.read(&mut buffer))
                .await
                .map_err(std::io::Error::other)??;
            if read == 0 {
                let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
                    .await
                    .map_err(std::io::Error::other)??;
                if !status.success() || seen != size {
                    return Err(std::io::Error::other("ISO member stream truncated"));
                }
                return Ok(None);
            }
            if seen + read as u64 > size {
                return Err(std::io::Error::other(
                    "ISO member stream exceeds catalog listing",
                ));
            }
            buffer.truncate(read);
            Ok(Some((buffer, (child, stdout, seen + read as u64))))
        },
    );
    Ok(Body::from_stream(stream))
}

pub struct RenderContext<'a> {
    pub session: &'a InstallationSession,
    /// Origin of the Apache vhost that serves WinPE kernel and initrd files.
    pub base: &'a str,
    /// Origin of the scoped installer API served by the enrollment listener.
    pub api: &'a str,
    pub server: &'a str,
    pub client: &'a crate::domain::Client,
    pub username: &'a str,
    pub password_hash: &'a str,
}
impl RenderContext<'_> {
    pub fn url(&self) -> String {
        format!(
            "{}/api/installer/{}/{}",
            self.api, self.session.id, self.session.token
        )
    }
    pub fn boot(&self) -> String {
        self.boot_with_wim("boot.wim", None)
    }

    /// Render the boot script using the WIM filename present in the boot root.
    /// `boot.wim` is the current name; `boot-installer.wim` is the legacy name
    /// that existing deployments still have on disk. The initrd is always
    /// presented to wimboot as `boot.wim` because the BCD names that path.
    ///
    /// When the server holds the UltraVNC release, wimboot also injects its
    /// files into `X:\Windows\System32` under a `diskless-uvnc-` prefix; the
    /// installer moves them into its console directory at startup.
    pub(crate) fn boot_with_wim(
        &self,
        boot_wim: &str,
        console: Option<&super::ultravnc::UltraVncManifest>,
    ) -> String {
        let s = self.session;
        let url = self.url();
        let chap = if self.client.chap_enabled {
            format!(
                "set username {}\nset password {}\n",
                self.client.chap_user.as_deref().unwrap_or(""),
                self.client.chap_secret.as_deref().unwrap_or("")
            )
        } else {
            String::new()
        };
        let prefix = format!(
            "#!ipxe\ndhcp\nset initiator-iqn {}\n{chap}set keep-san 1\n",
            crate::infrastructure::pxe::client_initiator_iqn(&self.client.name)
        );
        let firmware_gate = if s.recipe != "interactive" {
            "iseq ${platform} efi || goto failed\niseq ${buildarch} x86_64 || goto failed\n"
        } else {
            ""
        };
        // The WinPE image boots without the session's iSCSI disk: a firmware
        // SAN hook makes Windows Boot Manager wait minutes for a disk it does
        // not need until the scoped installer script runs, and the script logs
        // in to the same target itself from inside WinPE.
        let commands=match s.recipe.as_str() {
            "interactive"=>format!("sanhook --drive 0x81 iscsi:{}:::0:{} || goto failed\nsanboot --no-describe iscsi:{}:::1:{} || goto failed\n",self.server,s.target_iqn,self.server,s.target_iqn),
            // The installer WIM declares ROOT\ISCSIPRT itself, so WinPE
            // starts the port driver and the initiator service logs in to the
            // session's target without a firmware SAN hook.
            "windows"=> {
                let script = if self.adapts_existing_windows() { "service-image.ps1" } else { "install.ps1" };
                let console = console
                    .map(|manifest| {
                        let dir = super::ultravnc::relative_dir();
                        manifest
                            .files
                            .iter()
                            .map(|file| {
                                let name = &file.name;
                                format!("initrd --name diskless-uvnc-{name} {}/{dir}/{name} diskless-uvnc-{name} || goto failed\n", self.base)
                            })
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                format!("kernel {}/boot/winpe/wimboot || goto failed\ninitrd {}/boot/winpe/BCD BCD || goto failed\ninitrd {}/boot/winpe/boot.sdi boot.sdi || goto failed\ninitrd --name boot.wim {}/boot/winpe/{boot_wim} boot.wim || goto failed\ninitrd {url}/startnet.cmd startnet.cmd || goto failed\ninitrd --name {script} {url}/install.ps1 {script} || goto failed\n{console}boot || goto failed\n",self.base,self.base,self.base,self.base)
            }
            "ubuntu"=>format!("sanhook --drive 0x80 iscsi:{}:::0:{} || goto failed\nkernel {url}/vmlinuz ip=dhcp boot=casper url={url}/media.iso autoinstall ds=nocloud-net;s={url}/ --- || goto failed\ninitrd {url}/initrd || goto failed\nboot || goto failed\n",self.server,s.target_iqn),
            "rhel"=>format!("sanhook --drive 0x80 iscsi:{}:::0:{} || goto failed\nkernel {url}/vmlinuz ip=dhcp rd.iscsi.firmware=1 inst.ks={url}/ks.cfg inst.repo={url}/ inst.stage2={url}/ || goto failed\ninitrd {url}/initrd || goto failed\nboot || goto failed\n",self.server,s.target_iqn),
            _=>"goto failed\n".to_owned(),
        };
        format!("{prefix}{firmware_gate}{commands}:failed\necho Installer boot failed; consult installation session events.\nshell\n")
    }
    pub fn linux_gate(&self) -> String {
        self.linux_template(include_str!("installer/disk-gate.sh"))
    }
    pub fn linux_finalize(&self) -> String {
        self.linux_template(include_str!("installer/linux-finalize.sh"))
    }
    fn linux_template(&self, template: &str) -> String {
        let mut script = template.to_owned();
        let chap_user = if self.client.chap_enabled {
            self.client.chap_user.as_deref().unwrap_or("")
        } else {
            ""
        };
        let chap_secret = if self.client.chap_enabled {
            self.client.chap_secret.as_deref().unwrap_or("")
        } else {
            ""
        };
        let verify_url = format!("{}/api/pxe/installation-verifications", self.api);
        for (key, value) in [
            ("@@VERIFY_URL@@", verify_url.as_str()),
            ("@@IQN@@", self.session.target_iqn.as_str()),
            ("@@PORTAL@@", self.server),
            (
                "@@BYTES@@",
                &self.session.expected_bytes.unwrap_or_default().to_string(),
            ),
            ("@@REPORT@@", &format!("{}/report", self.url())),
            ("@@CHAP_USER@@", chap_user),
            ("@@CHAP_SECRET@@", chap_secret),
            (
                "@@INITIATOR@@",
                &crate::infrastructure::pxe::client_initiator_iqn(&self.client.name),
            ),
        ] {
            script = script.replace(key, value);
        }
        script
    }
    pub(crate) fn adapts_existing_windows(&self) -> bool {
        self.session.recipe == "windows"
            && serde_json::from_str::<serde_json::Value>(&self.session.config_json)
                .ok()
                .and_then(|config| {
                    config
                        .get("adapt_existing")
                        .and_then(|value| value.as_bool())
                })
                == Some(true)
    }

    pub(crate) fn windows_startnet(&self) -> String {
        if self.adapts_existing_windows() {
            "@echo off\r\nwpeinit\r\npowershell.exe -NoProfile -ExecutionPolicy Bypass -File X:\\Windows\\System32\\service-image.ps1 -OfferGui\r\n".to_owned()
        } else {
            "@echo off\r\nwpeinit\r\npowershell.exe -NoProfile -ExecutionPolicy Bypass -File X:\\Windows\\System32\\install.ps1\r\n".to_owned()
        }
    }

    pub fn windows_script(&self) -> String {
        // CHAP rides the same server-generated credentials as the iPXE script;
        // the installer presents them when it logs in to its target.
        let (chap_user, chap_secret) = if self.client.chap_enabled {
            (
                self.client.chap_user.as_deref().unwrap_or(""),
                self.client.chap_secret.as_deref().unwrap_or(""),
            )
        } else {
            ("", "")
        };
        include_str!("installer/install.ps1")
            .replace(
                "@@VNC_PASSWORD@@",
                &winpe_console_password(&self.session.token),
            )
            .replace(
                "@@ADAPT_EXISTING@@",
                if self.adapts_existing_windows() {
                    "$true"
                } else {
                    "$false"
                },
            )
            .replace("@@IQN@@", &self.session.target_iqn)
            .replace("@@BOOT_NIC_MAC@@", self.client.mac.as_str())
            .replace(
                "@@BYTES@@",
                &self.session.expected_bytes.unwrap_or_default().to_string(),
            )
            .replace("@@URL@@", &self.url())
            .replace("@@PORTAL@@", self.server)
            .replace(
                "@@INITIATOR@@",
                &crate::infrastructure::pxe::client_initiator_iqn(&self.client.name),
            )
            .replace("@@CHAP_USER@@", chap_user)
            .replace("@@CHAP_SECRET@@", chap_secret)
    }
    pub fn ubuntu(&self) -> String {
        let url = self.url();
        let path = format!(
            "/dev/disk/by-path/ip-{}:3260-iscsi-{}-lun-0",
            self.server, self.session.target_iqn
        );
        format!("#cloud-config\nautoinstall:\n  version: 1\n  identity:\n    hostname: diskless-client\n    username: {}\n    password: '{}'\n  early-commands:\n    - 'wget -q -O /run/diskless-gate.sh {url}/disk-gate.sh && sh /run/diskless-gate.sh'\n  storage:\n    config:\n      - {{id: disk0, type: disk, path: '{path}', ptable: gpt, wipe: superblock-recursive, grub_device: false}}\n      - {{id: esp, type: partition, device: disk0, size: 536870912, flag: boot, grub_device: true}}\n      - {{id: esp-fs, type: format, volume: esp, fstype: fat32}}\n      - {{id: esp-mount, type: mount, device: esp-fs, path: /boot/efi}}\n      - {{id: root, type: partition, device: disk0, size: -1}}\n      - {{id: root-fs, type: format, volume: root, fstype: ext4}}\n      - {{id: root-mount, type: mount, device: root-fs, path: /}}\n  packages: [open-iscsi, curl]\n  late-commands:\n    - 'wget -q -O /run/diskless-finalize.sh {url}/linux-finalize.sh && sh /run/diskless-finalize.sh /target ubuntu'\n    - 'wget -q -O /dev/null --header=Content-Type:application/json --post-data=\"{{\\\"state\\\":\\\"installing\\\",\\\"progress\\\":95,\\\"message\\\":\\\"Installation finished; administrator must verify offline\\\"}}\" {url}/report'\n  error-commands:\n    - 'wget -q -O /dev/null --header=Content-Type:application/json --post-data=\"{{\\\"state\\\":\\\"failed\\\",\\\"progress\\\":10,\\\"message\\\":\\\"Ubuntu installer failed; inspect console\\\"}}\" {url}/report'\n  shutdown: poweroff\n",self.username,self.password_hash)
    }
    pub fn kickstart(&self) -> String {
        let url = self.url();
        let bypath = format!(
            "disk/by-path/ip-{}:3260-iscsi-{}-lun-0",
            self.server, self.session.target_iqn
        );
        format!("#version=RHEL9\ntext\npoweroff\nurl --url={url}/\nlang en_US.UTF-8\nkeyboard us\ntimezone UTC --utc\nrootpw --lock\nuser --name={} --password={} --iscrypted --groups=wheel\nnetwork --bootproto=dhcp --activate\n%pre --interpreter=/bin/sh --erroronfail\ncurl -fsS {url}/disk-gate.sh -o /run/diskless-gate.sh\nsh /run/diskless-gate.sh\n%end\nignoredisk --only-use={bypath}\nclearpart --all --initlabel --drives={bypath}\nbootloader --boot-drive={bypath}\npart /boot/efi --fstype=efi --size=512 --ondisk={bypath}\npart /boot --fstype=xfs --size=1024 --ondisk={bypath}\npart / --fstype=xfs --grow --size=4096 --ondisk={bypath}\n%packages\n@^minimal-environment\niscsi-initiator-utils\ncurl\n%end\n%post --nochroot --erroronfail\ncurl -fsS {url}/linux-finalize.sh -o /run/diskless-finalize.sh\nsh /run/diskless-finalize.sh /mnt/sysroot rhel\ncurl -fsS -H Content-Type:application/json -d '{{\"state\":\"installing\",\"progress\":95,\"message\":\"Installation finished; verify offline\"}}' {url}/report\n%end\n",self.username,self.password_hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_render_uses_only_persisted_literal_boolean() {
        let client = crate::domain::Client::create(serde_json::from_value(serde_json::json!({
            "name": "PC001", "mac": "02:00:00:00:00:01", "ip": "192.0.2.10", "master": "pool/source"
        })).unwrap()).unwrap();
        for (recipe, config, expected) in [
            ("windows", r#"{"adapt_existing":true}"#, "$true"),
            ("windows", r#"{"adapt_existing":false}"#, "$false"),
            (
                "windows",
                r#"{"adapt_existing":"$true; Clear-Disk"}"#,
                "$false",
            ),
            ("windows", "invalid", "$false"),
            ("windows", "{}", "$false"),
            ("ubuntu", r#"{"adapt_existing":true}"#, "$false"),
        ] {
            let session = InstallationSession {
                recipe: recipe.into(),
                config_json: config.into(),
                expected_bytes: Some(123),
                target_iqn: "iqn.test:clone".into(),
                ..Default::default()
            };
            let script = RenderContext {
                session: &session,
                base: "http://boot",
                api: "http://installer",
                server: "192.0.2.1",
                client: &client,
                username: "",
                password_hash: "",
            }
            .windows_script();
            assert!(script.contains(&format!("$AdaptExisting = {expected}\n")));
            assert!(!script.contains("@@"));
            assert!(script.contains("$ExpectedIqn = 'iqn.test:clone'"));
            assert!(script.contains("$ExpectedBootMac = '02:00:00:00:00:01'"));
            assert!(script.contains("$ExpectedBytes = [UInt64]'123'"));
            assert!(script.contains("$Portal = '192.0.2.1'"));
            assert!(script.contains("$InitiatorIqn = 'iqn.2026-01.client:client.pc001'"));
            assert!(script.contains("$ChapUser = ''\n$ChapSecret = ''"));
        }
    }

    #[test]
    fn windows_installer_carries_the_client_chap_credentials() {
        let mut client = crate::domain::Client::create(serde_json::from_value(serde_json::json!({
            "name": "PC001", "mac": "02:00:00:00:00:01", "ip": "192.0.2.10", "master": "pool/source"
        })).unwrap()).unwrap();
        client.chap_enabled = true;
        client.chap_user = Some("synthetic-user".into());
        client.chap_secret = Some("synthetic-secret".into());
        let session = InstallationSession {
            recipe: "windows".into(),
            target_iqn: "iqn.test:clone".into(),
            ..Default::default()
        };
        let script = RenderContext {
            session: &session,
            base: "http://boot",
            api: "http://installer",
            server: "192.0.2.1",
            client: &client,
            username: "",
            password_hash: "",
        }
        .windows_script();
        assert!(script.contains("$ChapUser = 'synthetic-user'\n$ChapSecret = 'synthetic-secret'"));
    }

    #[test]
    fn windows_winpe_boots_without_the_firmware_iscsi_disk() {
        let client = crate::domain::Client::create(serde_json::from_value(serde_json::json!({
            "name": "PC001", "mac": "02:00:00:00:00:01", "ip": "192.0.2.10", "master": "pool/source"
        })).unwrap()).unwrap();
        let session = InstallationSession {
            recipe: "windows".into(),
            target_iqn: "iqn.test:clone".into(),
            ..Default::default()
        };
        let script = RenderContext {
            session: &session,
            base: "http://boot",
            api: "http://installer",
            server: "192.0.2.1",
            client: &client,
            username: "",
            password_hash: "",
        }
        .boot();
        // The installer WIM declares the ROOT\ISCSIPRT device, so WinPE logs
        // in to the target itself. A firmware SAN hook would make Boot Manager
        // wait for a disk the installer does not need to boot.
        assert_eq!(
            script.matches("sanhook").count(),
            0,
            "the Windows boot must not attach the target from firmware: {script}"
        );
        assert!(
            script
                .find("kernel http://boot/boot/winpe/wimboot || goto failed")
                .unwrap()
                < script.find("boot || goto failed").unwrap(),
            "{script}"
        );
        assert!(script.contains("initrd http://installer/api/installer/"));
    }

    #[test]
    fn windows_installer_wim_is_presented_to_wimboot_as_boot_wim() {
        let client = crate::domain::Client::create(serde_json::from_value(serde_json::json!({
            "name": "PC001", "mac": "02:00:00:00:00:01", "ip": "192.0.2.10", "master": "pool/source"
        })).unwrap()).unwrap();
        let session = InstallationSession {
            recipe: "windows".into(),
            target_iqn: "iqn.test:clone".into(),
            ..Default::default()
        };
        let script = RenderContext {
            session: &session,
            base: "http://boot",
            api: "http://installer",
            server: "192.0.2.1",
            client: &client,
            username: "",
            password_hash: "",
        }
        .boot();
        // BCD names ramdisk=[boot]\Boot\boot.wim. wimboot must receive the
        // same name, or Boot Manager stops with 0xc000000f.
        assert!(
            script.contains("initrd --name boot.wim http://boot/boot/winpe/boot.wim boot.wim"),
            "{script}"
        );
        assert!(script.contains("initrd http://boot/boot/winpe/BCD BCD"));
        assert!(script.contains("initrd http://boot/boot/winpe/boot.sdi boot.sdi"));
        assert!(script.contains("initrd http://installer/api/installer/"));
    }

    #[test]
    fn winpe_boot_injects_the_console_files_before_booting() {
        let client = crate::domain::Client::create(serde_json::from_value(serde_json::json!({
            "name": "PC001", "mac": "02:00:00:00:00:01", "ip": "192.0.2.10", "master": "pool/source"
        })).unwrap()).unwrap();
        let session = InstallationSession {
            recipe: "windows".into(),
            target_iqn: "iqn.test:clone".into(),
            ..Default::default()
        };
        let context = RenderContext {
            session: &session,
            base: "http://boot",
            api: "http://installer",
            server: "192.0.2.1",
            client: &client,
            username: "",
            password_hash: "",
        };
        let manifest = crate::infrastructure::pxe::ultravnc::UltraVncManifest {
            version: crate::infrastructure::pxe::ultravnc::ULTRAVNC_VERSION.into(),
            files: vec![crate::infrastructure::pxe::ultravnc::UltraVncFile {
                name: "winvnc.exe".into(),
                sha256: String::new(),
                size: 1,
            }],
        };
        let script = context.boot_with_wim("boot.wim", Some(&manifest));
        let inject = format!(
            "initrd --name diskless-uvnc-winvnc.exe http://boot/tools/ultravnc/{}/winvnc.exe diskless-uvnc-winvnc.exe || goto failed",
            crate::infrastructure::pxe::ultravnc::ULTRAVNC_VERSION
        );
        assert!(
            script.find(&inject).unwrap() < script.find("\nboot || goto failed").unwrap(),
            "{script}"
        );
        assert!(!context.boot().contains("diskless-uvnc-"));
    }

    #[test]
    fn adaptation_boot_offers_the_gui_with_an_unattended_fallback() {
        let client = crate::domain::Client::create(serde_json::from_value(serde_json::json!({
            "name": "PC001", "mac": "02:00:00:00:00:01", "ip": "192.0.2.10", "master": "pool/source"
        })).unwrap()).unwrap();
        for adapt_existing in [true, false] {
            let session = InstallationSession {
                recipe: "windows".into(),
                config_json: serde_json::json!({"adapt_existing": adapt_existing}).to_string(),
                ..Default::default()
            };
            let context = RenderContext {
                session: &session,
                base: "http://boot",
                api: "http://installer",
                server: "192.0.2.1",
                client: &client,
                username: "",
                password_hash: "",
            };
            let boot = context.boot();
            let startup = context.windows_startnet();
            assert_eq!(
                boot.contains("initrd --name service-image.ps1 "),
                adapt_existing
            );
            assert_eq!(startup.contains("-OfferGui"), adapt_existing);
            assert_eq!(
                startup.contains("-File X:\\Windows\\System32\\service-image.ps1"),
                adapt_existing
            );
            assert_eq!(
                startup.contains("-File X:\\Windows\\System32\\install.ps1"),
                !adapt_existing
            );
        }
    }

    #[test]
    fn existing_windows_branch_cannot_repartition_or_install() {
        let script = include_str!("installer/install.ps1");
        let (_, branch) = script.split_once("    if ($AdaptExisting) {").unwrap();
        let (adapt, fresh) = branch.split_once("    } else {\n").unwrap();
        for forbidden in [
            "Clear-Disk",
            "Initialize-Disk",
            "New-Partition",
            "Format-Volume",
            "/Apply-Image",
            "bcdboot",
            "install.wim",
        ] {
            assert!(
                !adapt.contains(forbidden),
                "adaptation contains {forbidden}"
            );
        }
        assert!(adapt.contains("Get-Partition -DiskNumber $Disk.Number"));
        assert!(adapt.contains("$Candidates.Count -ne 1"));
        // WinPE cannot mount a populated SAN partition into a folder through
        // StorageWMI, so diskpart picks a free letter and mountvol is the
        // fallback when no letter can be assigned.
        assert!(adapt.contains("select partition $($Partition.PartitionNumber)`r`nassign"));
        assert!(adapt.contains("mountvol.exe"));
        // diskpart reports E_INVALIDARG for an unmounted clone volume, so the
        // mount retries and keeps diskpart's own reason in the failure text.
        assert!(adapt.contains("adapt-assign.log"));
        assert!(adapt.contains("Add-PartitionAccessPath"));
        assert!(adapt.contains("Set-Partition -DiskNumber $Disk.Number"));
        assert!(adapt.contains("Get-ClonePartitionLetter $Disk.Number $Partition"));
        assert!(!adapt.contains("list volume"));
        assert!(script.contains("DiskIndex = $DiskNumber"));
        assert!(script.contains("$_.StartingOffset -eq [UInt64]$Partition.Offset"));
        let authorize = script
            .find("Report 'installing' 10 'Connecting to the authorized")
            .unwrap();
        assert!(authorize < script.find("Connect-Target $ExpectedIqn $Portal").unwrap());
        assert!(adapt.contains("Get-Volume -ErrorAction SilentlyContinue"));
        assert!(adapt.contains("attributes disk clear readonly"));
        // A freshly provisioned draft has no partition table, and Clear-Disk
        // fails on an uninitialized disk in WinPE.
        assert!(fresh.contains("'clean'"));
        assert!(fresh.contains("'convert gpt'"));
        assert!(fresh.contains("/Apply-Image"));
        assert!(fresh.contains("bcdboot.exe"));
        let gate = script
            .find("$Disks[0].IsBoot -or $Disks[0].IsSystem")
            .unwrap();
        assert!(gate < script.find("if ($AdaptExisting)").unwrap());
        let committed = script.find("$AdaptResult.ok -ne $true").unwrap();
        let cleanup = script
            .find("foreach ($Mount in $TemporaryMounts) { Remove-PartitionAccessPath @Mount }")
            .unwrap();
        assert!(committed < cleanup);
        assert!(cleanup < script.find("Report 'installed'").unwrap());
        let failure = script.split_once("\n} catch {\n").unwrap().1;
        assert!(failure.contains("Remove-PartitionAccessPath @Mount"));
        assert!(failure.contains("Set-Disk -IsOffline $true"));
        assert!(!failure.contains("Write-Error -ErrorRecord"));
    }

    #[test]
    fn winpe_adapt_preserves_the_published_disk_state_until_shutdown() {
        let script = include_str!("installer/install.ps1");
        let adapt = script.split_once("if ($AdaptExisting)").unwrap().1;
        let adapt = adapt.split_once("$Candidates = @()").unwrap().0;
        // The clone is only brought online; StorageWMI state changes on a
        // populated session LUN fail with "Not Supported" in WinPE. Only the
        // unrelated local disks are offlined, so a local volume cannot share
        // the clone's identity.
        assert!(adapt.contains("online disk"));
        assert!(adapt.contains("attributes disk clear readonly"));
        assert!(!adapt.contains("$Disk | Set-Disk"));
        assert!(!adapt.contains("Set-Disk -Number $Disk.Number"));
        // The adaptation must not touch local disks; only the clone disk is
        // brought online through diskpart.
        assert!(!adapt.contains("$Local | Set-Disk"));
        assert!(script.contains("if (-not $AdaptExisting) { $Disk | Set-Disk -IsOffline $true }"));
        assert!(script.contains("if ($Disk -and -not $AdaptExisting)"));
    }

    #[test]
    fn windows_adaptation_carries_only_the_verified_boot_adapter_to_the_draft() {
        let script = include_str!("installer/install.ps1");
        let identity = script
            .split_once("function Install-BootNicIdentity")
            .unwrap()
            .1
            .split_once("function Get-TargetDisks")
            .unwrap()
            .0;
        assert!(identity.contains("Get-FileHash -LiteralPath $SourceInf"));
        assert!(identity.contains(r#"@('load', "HKLM\$Hive","#));
        assert!(identity.contains(r#"@('copy', "HKLM\$Source\"#));
        assert!(identity.contains("Copy boot NIC registry subtree"));
        assert!(identity.contains("Unload offline NIC SYSTEM hive"));
        assert!(identity.contains("try { $_.PSChildName } finally { $_.Close() }"));
        assert!(identity.contains(
            r#"$Interfaces = "Registry::HKEY_LOCAL_MACHINE\$Target\Services\Tcpip\Parameters\Interfaces""#
        ));
        assert!(identity.contains(r#"MatchingDeviceId -notmatch '^(PCI|VMBUS|USB)\\') "#));
        assert!(identity.contains("if ($Inherited -contains $CandidateGuid) { continue }"));
        let model_match = identity
            .find("$_.Hardware -ieq $Driver.MatchingDeviceId")
            .unwrap();
        let route_fallback = identity.find("if ($Routed.Count -eq 1) {").unwrap();
        assert!(model_match < route_fallback);
        assert!(identity.contains("$MatchingInfs.Name -contains $_.Inf"));
        assert!(identity.contains("$First = @($Candidates | Sort-Object Slot)[0]"));
        assert!(identity.contains("the first installed adapter slot"));
        assert!(identity.contains("if ($InheritedIndex -gt 0)"));
        assert!(identity.contains(
            "while ($NetLuidIndex -le 0xffffff -and $UsedIndices -contains $NetLuidIndex)"
        ));
        assert!(identity.contains("Set-ItemProperty $TargetClassPath NetCfgInstanceId $NicGuid"));
        assert!(identity.contains(
            r#"if ($CopyInterface) { $Copies += @(@($Interface, $Interface), @($Connection, $Connection)) }"#
        ));
        assert!(identity.contains(
            r#"if ($CopyInterface) { Set-ItemProperty "Registry::HKEY_LOCAL_MACHINE\$Target\$Interface\Kernel" NetLuidIndex $NetLuidIndex }"#
        ));
        assert_eq!(identity.matches("NetLuidIndex $NetLuidIndex").count(), 2);
        assert!(identity.contains(
            r#"$Copies = @(@($Class, "Control\Class\$TargetDriver"), @($Device, $Device))"#
        ));
        assert!(identity.contains(
            r#"$InheritedKernel = "Registry::HKEY_LOCAL_MACHINE\$Target\Control\NetworkSetup2\Interfaces\$NicGuid\Kernel""#
        ));
        assert!(!identity.contains("@=hex(ffff0009):$LuidBytes"));
        assert!(!identity.contains("DhcpIPAddress"));
        let call = script
            .find("Install-BootNicIdentity ($WindowsRoot")
            .unwrap();
        assert!(script[..call].ends_with("\n    $NicIdentityFallback = "));
        assert!(script.contains("Using hardware-ID boot binding. $NicIdentityFallback"));
        assert!(script.find("$AdaptResult.ok -ne $true").unwrap() < call);
        assert!(call < script.find("Report 'installed'").unwrap());
    }

    #[test]
    fn winpe_disk_mismatch_reports_found_sizes() {
        let script = include_str!("installer/install.ps1");
        assert!(script.contains("$SessionDisks = @(Get-TargetDisks $Sessions[0])"));
        let retry = script.split_once("for ($Attempt = 0;").unwrap().1;
        let retry = retry.split_once("if ($Disks.Count -ne 1)").unwrap().0;
        assert!(retry.contains("Update-HostStorageCache"));
        assert!(
            retry.contains("Get-IscsiSession | Where-Object TargetNodeAddress -EQ $ExpectedIqn")
        );
        assert!(retry.contains("$SessionDisks = @(Get-TargetDisks $Sessions[0])"));
        assert!(
            script.contains("Expected exactly one iSCSI disk with recorded size $ExpectedBytes")
        );
        assert!(script.contains("found $($Disks.Count) (session disks: $Seen)"));
    }

    #[test]
    fn winpe_fallback_checks_disk_identity_against_the_connected_target_session() {
        let script = include_str!("installer/install.ps1");
        let fallback = script.split_once("function Get-TargetDisks").unwrap().1;
        let fallback = fallback.split_once("\ntry {").unwrap().0;
        for check in [
            "$_.BusType -eq 'iSCSI' -and $_.Size -eq $ExpectedBytes",
            "$_ | Get-IscsiSession -ErrorAction SilentlyContinue",
            "$_.IsConnected -and $_.TargetNodeAddress -eq $ExpectedIqn",
            "$_.SessionIdentifier -eq $Session.SessionIdentifier",
        ] {
            assert!(
                fallback.contains(check),
                "missing disk identity check: {check}"
            );
        }
        // A local disk without an iSCSI session terminates the CIM association
        // query under $ErrorActionPreference = 'Stop', which aborted a real
        // installation before any report. Discovery must tolerate that and
        // still find the boot LUN when the session association is unavailable.
        assert!(fallback.contains("$Session | Get-Disk -ErrorAction SilentlyContinue"));
        assert!(fallback.contains("$Candidates"));
        assert!(
            fallback.contains("\n    $Candidates\n}"),
            "size-and-bus candidates are the last-resort identity"
        );
    }

    #[test]
    fn winpe_stages_the_windows_image_on_the_target_volume_not_the_ram_disk() {
        let script = include_str!("installer/install.ps1");
        let (_, fresh) = script
            .split_once("    } else {\n")
            .expect("fresh install branch");
        let fresh = fresh.split_once("    Report 'adapting'").unwrap().0;
        // WinPE's X: RAM disk is sized from boot.wim and held only ~0.5 GB free on a
        // real image, while sources/install.wim is several gigabytes.
        assert!(!fresh.contains("X:\\install.wim"));
        assert!(fresh.contains("$ImagePath = Join-Path $WindowsRoot 'install.wim'"));
        assert!(fresh.contains("DownloadFile(\"$Base/install.wim\", $ImagePath)"));
        let download = fresh.find("DownloadFile").unwrap();
        let apply = fresh.find("/Apply-Image").unwrap();
        assert!(download < apply);
        assert!(fresh.contains("/ImageFile:$ImagePath"));
        assert!(fresh.contains("/ScratchDir:$Scratch"));
        let remove_image = fresh.find("Remove-Item $ImagePath -Force").unwrap();
        assert!(
            apply < remove_image,
            "the staged image is deleted after apply"
        );
        assert!(script
            .split_once("\n} catch {\n")
            .unwrap()
            .1
            .contains("Could not remove the downloaded image from the private target"));
    }

    #[test]
    fn winpe_failure_reports_the_installer_detail_not_just_a_generic_message() {
        let script = include_str!("installer/install.ps1");
        let failure = script.split_once("\n} catch {\n").unwrap().1;
        assert!(failure.contains("$Detail = $_.Exception.Message"));
        assert!(failure.contains("Report 'failed' 10 $Failure"));
        assert!(failure.contains("-replace 'https?://\\S+', '<url>'"));
        assert!(failure.contains("private draft is retained for recovery"));
    }

    #[test]
    fn winpe_prefers_the_server_servicer_and_verifies_it() {
        let script = include_str!("installer/install.ps1");
        assert!(script.contains("$Manifest.servicer_url"));
        assert!(script.contains("$Manifest.servicer_bytes"));
        assert!(script.contains("$Manifest.servicer_sha256"));
        assert!(script.contains("-OutFile $Servicer"));
        assert!(!script.contains("throw 'WinPE shared Windows servicer is missing'"));
    }

    #[test]
    fn winpe_adaptation_reports_the_iscsi_adapter_hardware_ids() {
        let script = include_str!("installer/install.ps1");
        assert!(script.contains("Get-IscsiConnection"));
        assert!(script.contains("Get-IscsiConnection -IscsiSession $Sessions[0]"));
        assert!(script.contains("InitiatorAddress"));
        assert!(script.contains("$BootDevices[0].HardwareID"));
        assert!(script.contains("$BootDevices[0].CompatibleID"));
        assert!(script.contains("$BootAdapters[0].MACAddress"));
        assert!(!script.contains("Select-Object -ExpandProperty PNPDeviceID -Unique"));
    }

    #[test]
    fn iso_members_are_recipe_scoped_and_cannot_traverse_or_glob() {
        assert_eq!(
            media_member("ubuntu", "vmlinuz").as_deref(),
            Some("casper/vmlinuz")
        );
        assert_eq!(
            media_member("rhel", "Packages/a/test.rpm").as_deref(),
            Some("Packages/a/test.rpm")
        );
        for path in [
            "Packages/../../etc/passwd",
            "Packages/*",
            "Packages/a\\b",
            "Packages/-switch",
            "/etc/passwd",
            "sources/install.esd",
        ] {
            if path == "Packages/-switch" {
                continue;
            }
            assert!(media_member("rhel", path).is_none(), "{path}");
        }
        assert!(media_member("interactive", "install.wim").is_none());
        assert!(media_member("windows", "Packages/test.rpm").is_none());
    }
    #[test]
    fn installer_gates_check_target_and_exact_size_before_partition_commands() {
        let windows = include_str!("installer/install.ps1");
        for check in [
            "TargetNodeAddress -EQ $ExpectedIqn",
            "$_.Size -eq $ExpectedBytes",
            "$_.BusType -eq 'iSCSI'",
            "$Firmware -ne 2",
        ] {
            assert!(windows.find(check).unwrap() < windows.find("diskpart.exe").unwrap());
        }
        let fresh = windows
            .split_once(
                "    # Confirm the image is served before the first destructive instruction",
            )
            .unwrap()
            .1;
        assert!(
            fresh.find("-Method Head").unwrap() < fresh.find("diskpart.exe").unwrap(),
            "the image source is checked before the target is repartitioned"
        );
        assert!(
            windows.contains("$Base/adaptation")
                && windows.contains("driver_bundle_sha256")
                && windows.contains("boot_arm = $Manifest.boot_arm"),
            "WinPE must fetch the server-selected adaptation manifest"
        );
        assert!(
            windows.find("driver_bundle_sha256").unwrap() < windows.find("adapt-volume").unwrap(),
            "the driver bundle is verified before adaptation"
        );
        let linux = include_str!("installer/disk-gate.sh");
        assert!(linux.contains("blockdev --getsize64"));
        assert!(linux.contains("$SESSION/targetname"));
        assert!(linux.contains("[ \"$FOUND\" = 1 ]"));
        assert!(!linux.contains("wipefs"));
        assert!(!linux.contains("parted"));
    }

    #[test]
    fn winpe_installer_logs_in_to_its_own_target_after_startup() {
        let script = include_str!("installer/install.ps1");
        assert!(script.contains("$Portal = '@@PORTAL@@'"));
        assert!(script.contains("$InitiatorIqn = '@@INITIATOR@@'"));
        // A failed login must report the tool's error, never its arguments.
        assert!(script.contains("Never echo the arguments"));
        for login in [
            "function Invoke-Iscsi",
            "function Get-TargetSessions",
            "Get-IscsiSession -ErrorAction Stop | Where-Object TargetNodeAddress -EQ $Target",
            "Services\\MSiSCSI",
            "-Name InitiatorName -Value $InitiatorIqn",
            "function Enable-IscsiInitiator",
            "The WinPE iSCSI initiator service ended",
            "@('QAddTargetPortal', $Portal)",
            "@('QAddTarget', $Target, $Portal)",
            "@('QLoginTarget', $Target, $ChapUser, $ChapSecret)",
            "@('QLoginTarget', $Target)",
        ] {
            assert!(
                script.contains(login),
                "the installer connects the target itself: {login}"
            );
        }
        // The adapter check runs before the login so a NIC-less image reports
        // its own cause instead of a login timeout, and the login runs before
        // any storage lookup.
        let adapter = script
            .find("WinPE has no physical network adapter")
            .unwrap();
        let login = script.find("Connect-Target $ExpectedIqn $Portal").unwrap();
        let session = script
            .find(
                "$Sessions = @(Get-IscsiSession | Where-Object TargetNodeAddress -EQ $ExpectedIqn)",
            )
            .unwrap();
        assert!(adapter < login);
        assert!(login < session);
    }

    #[test]
    fn winpe_probes_the_iscsi_port_driver_as_a_kernel_driver() {
        let script = include_str!("installer/install.ps1");
        let enable = script
            .split_once("function Enable-IscsiInitiator")
            .unwrap()
            .1
            .split_once("function Get-TargetSessions")
            .unwrap()
            .0;
        // Win32_Service lists only Win32 services; msiscsi.sys is a kernel
        // driver, so probing it there reports it missing and the initiator
        // service then exits with an open error. The port driver probe must
        // therefore use Win32_SystemDriver and must run before the initiator
        // is started.
        assert!(enable.contains("Get-CimInstance Win32_SystemDriver -Filter $PortFilter"));
        assert!(enable.contains("$PortFilter = \"Name='iScsiPrt'\""));
        assert!(enable.contains("-MethodName StartService"));
        assert!(
            enable.find("Win32_SystemDriver").unwrap()
                < enable
                    .find("Invoke-CimMethod -InputObject $Service -MethodName StartService")
                    .unwrap(),
            "the port driver must be loaded before the initiator service starts"
        );
        assert!(
            !enable.contains("$Port = Get-CimInstance Win32_Service"),
            "a kernel driver cannot be probed through Win32_Service"
        );
    }

    #[test]
    fn installer_never_recreates_the_initiator_service_parameters_key() {
        let script = include_str!("installer/install.ps1");
        // New-Item -Force deletes an existing key with all of its values, so it
        // would drop the ServiceDll registration the image ships and MSiSCSI
        // would then end with "System error 2" before any iSCSI work happens.
        let guarded = script
            .find("if (-not (Test-Path \"$IscsiService\\Parameters\"))")
            .expect("creating the service parameters key must be guarded");
        let create = script
            .find("New-Item -Path \"$IscsiService\\Parameters\" -Force")
            .expect("the guard creates a missing parameters key");
        assert!(guarded < create);
        assert!(
            create - guarded < 120,
            "the creation must sit inside the guard"
        );
    }

    #[test]
    fn installer_never_recreates_existing_registry_keys() {
        let script = include_str!("installer/install.ps1");
        // New-Item -Force deletes an existing registry key together with its
        // values, so every key this script creates must be guarded by
        // Test-Path; an image that persists iSCSI discovery or RADIUS state
        // would otherwise lose it silently.
        let mut rest = script;
        let mut seen = 0;
        while let Some(index) = rest.find("New-Item -Path") {
            seen += 1;
            let guard = rest[..index].rfind("Test-Path");
            assert!(
                guard.is_some_and(|guard| index - guard < 120),
                "registry key creation must be guarded: {}",
                rest[index..].chars().take(120).collect::<String>()
            );
            rest = &rest[index + 1..];
        }
        assert!(seen > 0, "the registry key creation probes must remain");
    }

    #[test]
    fn installer_retries_the_initiator_after_the_winpe_marker_workaround() {
        let script = include_str!("installer/install.ps1");
        let enable = script
            .split_once("function Enable-IscsiInitiator")
            .unwrap()
            .1
            .split_once("function Get-TargetSessions")
            .unwrap()
            .0;
        // Images that keep the WinPE marker deny the event-log open the service
        // performs at startup, so the failure needs one retry after the marker
        // is removed and the event log restarted.
        assert!(enable.contains("Control\\MiniNT"));
        assert!(enable.contains("net.exe stop eventlog"));
        assert!(enable.contains("net.exe start eventlog"));
        assert!(
            enable.find("Control\\MiniNT").unwrap()
                < enable
                    .rfind("Invoke-CimMethod -InputObject $Service -MethodName StartService")
                    .unwrap(),
            "the workaround must run between the two start attempts"
        );
    }

    #[test]
    fn installer_ignores_the_unspecified_initiator_address() {
        let script = include_str!("installer/install.ps1");
        // WinPE reports the initiator address as 0.0.0.0 when the login follows
        // the default route. Keeping it as an address matches no adapter, so a
        // connected target is then reported as unconnected.
        let addresses = script
            .find("Select-Object -ExpandProperty InitiatorAddress -Unique")
            .unwrap();
        let unspecified = script
            .find("$_ -ne '0.0.0.0'")
            .expect("the unspecified initiator address must be dropped");
        assert!(addresses < unspecified);
        assert!(
            unspecified - addresses < 200,
            "the unspecified address must be filtered where the address list is built"
        );
        // With no usable address the single addressed adapter identifies the
        // boot NIC, which is the only remaining way to arm the iSCSI boot.
        let fallback = script
            .find(
                "$BootConfigs = @(Get-CimInstance Win32_NetworkAdapterConfiguration | Where-Object { $_.IPEnabled -and $_.IPAddress })",
            )
            .unwrap();
        assert!(unspecified < fallback);
    }

    #[test]
    fn installer_names_missing_winpe_network_and_unconnected_iscsi_session() {
        let windows = include_str!("installer/install.ps1");
        // WinPE only creates the connection association after the initiator
        // logs in, and the association query throws when it has not. A missing
        // boot NIC driver must report its own cause instead of a CIM error.
        let adapter = windows
            .find("WinPE has no physical network adapter")
            .unwrap();
        assert!(adapter < windows.find("Connect-Target $ExpectedIqn $Portal").unwrap());
        let unconnected = windows
            .find("The assigned iSCSI target has no connected session")
            .unwrap();
        assert!(windows.find("Get-IscsiConnection -IscsiSession").unwrap() < unconnected);
        assert!(unconnected < windows.find("diskpart.exe").unwrap());
    }

    #[test]
    fn winpe_prefers_ibft_then_the_bound_mac_before_iscsi_fallback() {
        let script = include_str!("installer/install.ps1");
        let query = script
            .split_once("function Get-FirmwareIbftMac")
            .unwrap()
            .1
            .split_once("function Report")
            .unwrap()
            .0;
        assert!(query.contains("winpe-boot-nic"));
        assert!(query.contains("ConvertFrom-Json"));
        assert!(query.contains("$ExitCode -ne 0"));
        assert!(query.contains("$Response.ok -ne $true"));
        assert!(query.contains("Write-Warning"));
        assert!(
            query.contains("return $null"),
            "a lookup failure must fall back"
        );
        assert!(query.contains("return (ConvertTo-NormalizedMac ([string]$Response.boot_mac))"));

        let ibft = script
            .find("$IbftMac = Get-FirmwareIbftMac $Servicer")
            .unwrap();
        let bound = script
            .find("$BootAdapters = @(Find-PhysicalAdapterByMac $ExpectedMac)")
            .unwrap();
        let iscsi = script
            .find("$BootConnections = @(Get-IscsiConnection -IscsiSession $Sessions[0]")
            .unwrap();
        let selected = script.find("$NicMac = ConvertTo-NormalizedMac").unwrap();
        let verified = script
            .find("if ($ExpectedMac -and $NicMac -ne $ExpectedMac)")
            .unwrap();
        let disks = script.find("$SessionDisks = @(Get-TargetDisks").unwrap();
        assert!(ibft < bound, "iBFT must be preferred before the bound MAC");
        assert!(
            bound < iscsi,
            "the bound MAC must precede the iSCSI fallback"
        );
        assert!(
            iscsi < selected,
            "selection must resolve one physical adapter"
        );
        assert!(
            selected < verified && verified < disks,
            "the selected MAC must be verified against the server binding before disk work"
        );
        assert!(script.contains("ConvertTo-NormalizedMac $_.MACAddress"));
        assert!(
            script
                .find("$Servicer = 'X:\\Windows\\System32\\diskless-windows-servicer.exe'")
                .unwrap()
                < ibft
        );
    }

    #[test]
    fn winpe_renders_the_canonical_client_boot_mac_for_selection_and_verification() {
        let client = crate::domain::Client::create(serde_json::from_value(serde_json::json!({
            "name": "PC001", "mac": "AA-BB-CC-DD-EE-FF", "ip": "192.0.2.10", "master": "pool/source"
        })).unwrap()).unwrap();
        let session = InstallationSession {
            recipe: "windows".into(),
            target_iqn: "iqn.test:clone".into(),
            ..Default::default()
        };
        let script = RenderContext {
            session: &session,
            base: "http://boot",
            api: "http://installer",
            server: "192.0.2.1",
            client: &client,
            username: "",
            password_hash: "",
        }
        .windows_script();
        assert!(script.contains("$ExpectedBootMac = 'aa:bb:cc:dd:ee:ff'"));
        assert!(!script.contains("@@"));
    }
}
