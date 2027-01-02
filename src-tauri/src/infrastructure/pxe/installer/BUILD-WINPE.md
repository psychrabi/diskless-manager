# Dedicated Windows installation and servicing image

This path is separate from the inventory image, whose startup always reboots. On an ADK amd64 build machine, use `copype amd64`, mount `media/sources/boot.wim`, and add the WinPE-WMI, WinPE-NetFX, WinPE-Scripting, WinPE-PowerShell, WinPE-StorageWMI and WinPE-iSCSI optional components (with matching language packages). Include the client's boot NIC driver. The session boot script does not hook the target disk into firmware iBFT: WinPE reaches `startnet.cmd` in seconds and the scoped installer script logs in to the same target with `iscsicli`, so the image needs the iSCSI Initiator component (`iscsicli.exe`). Without it the installer stops with an explicit error instead of a disk that never appears. Use the existing `tools/windows-servicer/client-report/BUILD-WINPE.md` ADK mounting procedure, but do not copy its inventory startup script.

Publish the committed WIM as `boot/winpe/boot.wim` under the configured HTTP boot root, alongside existing `wimboot`, `BCD`, and `boot.sdi`. After checking the modules in that image, create `boot/winpe/installer-v1.json` containing `{"architecture":"amd64","powershell":true,"storage_wmi":true}`. This protected administrator marker attests to image prerequisites; the runtime checks the actual cmdlets again before partitioning.

The published `BCD` must stay the WinPE ramdisk store that wimboot expects: a `{ramdiskoptions}` entry with `ramdisksdipath \Boot\boot.sdi`, and an osloader whose `device` and `osdevice` are both `ramdisk=[boot]\Boot\boot.wim,{ramdiskoptions}` with `winpe Yes`. Session scripts always inject the installer as `boot.wim`, so a BCD that names `boot-installer.wim`, or any path outside wimboot's virtual directories (`\`, `\Boot`, `\Sources`, `\EFI`, ...), is found unreadable once the WIM has loaded and Windows Boot Manager stops with `Status: 0xc000000f` / `Info: A required device isn't connected or can't be accessed`. The server rejects such a store (and a non-WIM `boot.wim`) before creating a session, so a bad asset no longer strands the client in PXE. Verify with `bcdedit /store BCD /enum all` (the same store boots the inventory and provisioning images, so no per-image entry is needed), and use `imgstat` plus `wimboot pause=quiet` on a failing boot to confirm the fetched image was named `boot.wim`. To fix a store that fails the check, in an elevated Deployment Tools prompt:

```powershell
bcdedit /store C:\WinPE_amd64\media\boot\BCD /enum all
bcdedit /store C:\WinPE_amd64\media\boot\BCD /set {ramdiskoptions} ramdisksdipath \Boot\boot.sdi
bcdedit /store C:\WinPE_amd64\media\boot\BCD /set {default} device ramdisk=[boot]\Boot\boot.wim,{ramdiskoptions}
bcdedit /store C:\WinPE_amd64\media\boot\BCD /set {default} osdevice ramdisk=[boot]\Boot\boot.wim,{ramdiskoptions}
bcdedit /store C:\WinPE_amd64\media\boot\BCD /set {default} winpe Yes
```

Copy the corrected `BCD` to `boot/winpe/BCD` under the HTTP boot root, then retry creating the verified image.

Build the shared servicing helper for WinPE with `RUSTFLAGS="-C target-feature=+crt-static" cargo build --manifest-path tools/windows-servicer/Cargo.toml --target x86_64-pc-windows-gnu --release --no-default-features --features winpe`. The server uses the WinPE build’s console executable with the static CRT. Place the resulting `diskless-windows-servicer.exe` under `tools/windows-servicer/` in the HTTP boot root. The server advertises that file's size and SHA-256 in the per-session adaptation manifest and serves it on the scoped, client-address-bound installer route; the installer downloads and verifies it before servicing, so a WinPE image with a stale baked helper cannot silently service a clone with old code. A copy baked into the WinPE image remains a fallback for sessions where the server does not advertise one; keep it current and attest its version and SHA-256 in `installer-v1.json`. Before requesting the adaptation manifest, the installer runs `winpe-boot-nic` from that baked copy to read the firmware iBFT boot NIC MAC and prefers the matching physical adapter. A stale baked helper that predates the command reports it as unknown and the installer falls back to the server-rendered client MAC and then the iSCSI initiator address, so update the baked helper when iBFT selection is desired.

The session iPXE script uses wimboot to inject `startnet.cmd` and the scoped installer script directly into WinPE's System32. Startup runs `wpeinit`, then the scoped script, which sets the client's initiator name with `iscsicli NodeName`, logs in to the session target, and waits for exactly one session-owned disk. The ISO must contain `sources/install.wim` (ESD-only and split WIM media are rejected). Image index 1 is applied; Windows OOBE remains interactive unless the session has a Windows profile. WinPE's X: RAM disk is sized from `boot.wim` and holds only a fraction of a Windows image, so the installer checks `install.wim` with a HEAD request before repartitioning, then downloads it to the new Windows volume and applies it from there with a scratch directory on that volume. The download needs the image's size in free space on the target, and a failed download leaves the private draft unapplied for recovery. This version supports only UEFI amd64 Windows, and the WinPE image must provide PowerShell, StorageWMI and the iSCSI Initiator. Use interactive mode for BIOS or other Windows media.

No generated ADK files or Windows binaries are distributed. Test on an isolated UEFI machine before production use.

## Service an existing image in WinPE

Build the helper as above. Before committing the dedicated installer WIM, copy both `diskless-windows-servicer-gui.exe` and `diskless-windows-servicer.exe` into its `Windows\System32`. The GUI must come from the `winpe` build; the default-feature GPUI client GUI imports D3D11, DXGI and DirectComposition, which stock WinPE does not provide. Publish the matching console executable to the HTTP boot root as described above. Leave `winpeshl.ini` out of this WIM so WinPE runs the session's injected `startnet.cmd`. [Microsoft's WinPE app startup documentation](https://learn.microsoft.com/en-us/windows-hardware/manufacture/desktop/winpe-create-apps?view=windows-11)

In **Client provisioning**, start **Adapt existing Windows image** for the intended client. Select **Assign to this client after verification** if the client should use the verified image after publication. Boot the client over PXE and select **Service Windows image** in WinPE. When the GUI is absent from the installer WIM, the session runs unattended.

The GUI uses the session's private iSCSI target and the connected NIC's hardware IDs. The helper looks for a compatible installed NIC driver with a registered kernel service and an available binary on the clone. Otherwise, it uses the network driver packages selected by the server from the catalog. Servicing adds the offline boot registry settings and restarts the client. Keep PXE first in the client's boot order so the server can verify the candidate before publishing it.

## iSCSI initiator startup requirements

WinPE keeps the Microsoft iSCSI Initiator service (`MSiSCSI`) demand-start and never loads `msiscsi.sys` on its own, so the installer starts both: it starts the `iScsiPrt` kernel driver through `Win32_SystemDriver` (a `Win32_Service` probe cannot see a kernel driver and leaves it unloaded), then starts the service. Two image conditions still decide whether that start succeeds:

- **WinPE marker and event log.** While `HKLM\SYSTEM\CurrentControlSet\Control\MiniNT` exists, an EventLog service that is already running denies the event-log open the initiator performs during startup, and the service stops with exit code 5 before it touches iSCSI. Images built for this path commonly ship a `startnet.cmd` that removes the marker, restarts the event log (`net stop eventlog`, `net start eventlog`) and then runs `net start msiscsi`. Session boot replaces the image's own `startnet.cmd`, so that workaround never runs on its own in this flow: the installer repeats it on its second start attempt (remove the marker, restart the event log, start the service again). Pre-removing the marker while building the image is safe and lets the first attempt succeed.
- **Service parameters key.** A build step that recreates `HKLM\SYSTEM\CurrentControlSet\Services\MSiSCSI\Parameters` deletes the image's `ServiceDll = %systemroot%\system32\iscsiexe.dll` and `ServiceDllUnloadOnStop` values, because `New-Item -Force` removes an existing key with all of its values; the start then fails with `System error 2`. The installer only creates that key when it is missing, never rewrites its values, and image builds must not delete it either.

The ADK image has no `HKLM\SYSTEM\CurrentControlSet\Enum\ROOT\ISCSIPRT` key, and it does not need one: the `ROOT\ISCSIPRT` port device appears when `msiscsi.sys` loads, which is why the installer loads the driver before starting the service. Patching that key into the WIM by hand does not make the service start — a retained WinPE marker with a running event log, or a dropped `ServiceDll`, still stops it — so leave the offline software hive as the ADK built it and let the installer load the driver.

When the start still fails, the installer's `failed` event names the service state and exit code, the `ROOT\ISCSIPRT` device count before and after, the `iScsiPrt` driver state, the `Enum\Root` contents, the `CurrentVersion\iSCSI` keys, and whether `\\.\ISCSIPRT` exists, so the session event identifies which of the conditions above was not met.

## Optional browser console

## Capture a reference PC

In **Image factory**, select the registered reference PC and choose
**Capture local Windows volume**. Use an amd64 UEFI PC with one accessible NTFS
Windows installation originally installed as `C:` on an internal disk. Fully shut down Windows before PXE
boot, and use a reference installation prepared for cloning. Captured files,
applications and account data will be part of the published image.

Enter a draft size of at least twice the source volume's used space plus 2 GiB.
WinPE stages a temporary WIM and applies it on the same private draft, then
creates UEFI boot files and runs the existing network-boot driver preparation.
Capture uses the Windows volume and builds fresh EFI and MSR partitions on the
draft. Recovery and other source partitions are outside the capture scope.
The dedicated WinPE assets are required. The session does not need an installer
ISO. A normal iSCSI verification boot is required before the image becomes
assignable.

### Capture a whole disk

Choose **Capture whole Windows disk** for an amd64 UEFI reference PC. Select a
cataloged Ubuntu Server 24.04 live ISO. Provide the source disk's whole-disk
name from `/dev/disk/by-id` (without the directory prefix), and a private draft
at least as large as the physical disk. The live environment needs `open-iscsi`,
`curl`, and `sgdisk`. Supported sources are internal GPT SATA, SAS, or NVMe
disks with 512-byte logical sectors. Fully shut down Windows and decrypt
BitLocker before booting the capture environment. The original Windows
installation must use `C:`.

The Linux stage reads the entire disk, including unused ranges and all
partitions, and writes it to the session's verified iSCSI LUN. The copy has the
existing four-hour installation deadline. It assigns new
GPT identities to the draft and relocates the backup GPT if the draft is larger.
The PC reboots into WinPE to rebuild the draft's UEFI boot files and prepare the
boot drivers. Keep PXE first through the subsequent normal iSCSI verification
boot. The source filesystem and partition layout are preserved in the draft;
the draft's boot identifiers change. Verify recovery and auxiliary-partition
behavior on the resulting image before relying on it.

Select **Skip unused NTFS clusters** to transfer less data. The environment also
needs `ntfsclone`, `ntfsresize`, `blkid` and `sort`. Everything outside the NTFS
partitions is still copied in full, then `ntfsclone` copies the allocated
clusters of each NTFS partition. A volume that fails the `ntfsresize` check stops
the capture before anything is written; run `chkdsk` and shut Windows down fully.
Unused clusters are not written on the draft, so each sparse copy needs a fresh
draft. If it is interrupted, close the session and start a new capture. The draft
must still be at least as large as the physical disk.

The installer WIM does not need UltraVNC. At startup the server downloads UltraVNC 1.8.3.2 from the official uvnc.eu mirror, verifies the archive against a pinned SHA-256 and extracts the amd64 server files into `<boot root>/tools/ultravnc/1.8.3.2/`. wimboot injects those files into WinPE at boot, and the installer moves them into `Windows\System32\diskless-ultravnc`, writes `ultravnc.ini` with the session's console password, admits TCP 5900 from the boot server in the WinPE firewall and starts UltraVNC in the WinPE desktop session. A WIM that already carries its own copy in `Windows\System32\diskless-ultravnc` keeps using it; keep that directory free of preconfigured credentials. If the server cannot download UltraVNC, installation still works without a console and the server log says why.

In **Client provisioning**, open **Open WinPE console** on an active Windows installation session. The management server relays the browser connection to the client's TCP port 5900. UltraVNC accepts connections from the configured IPv4 boot server address only. The relay binds to that address. Any WinPE firewall rule should allow TCP 5900 only from that address. Keep VNC traffic on the isolated provisioning network and use HTTPS for management access.

The console process lives in the installer RAM disk and stops when the installer exits or WinPE shuts down. The same WIM can be used without the UltraVNC files for unattended installation without a console.
