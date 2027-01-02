# Diskless Client for Windows

Diskless Client is the program on a client computer; its Linux counterpart is
[`tools/diskless-client`](../diskless-client/README.md). The Windows executables,
services and folders keep their earlier `diskless-windows-servicer` and
`Diskless Manager` names, because existing images and server settings refer to
them.

A Windows 10/11 client for installing signed Ethernet driver packages and
preparing a reference Windows installation for PXE/iPXE boot over iSCSI.
The build produces `diskless-windows-servicer.exe` (server SSH servicing,
service host, and WinPE entry points) and `diskless-windows-servicer-gui.exe`
(the operator window). The console executable also opens the GUI when run with
no arguments. The `winpe` build provides a native operator window for NIC
inventory and network diagnostics. It can also service an existing Windows image in a private PXE adaptation session. See the [WinPE diagnostics guide](client-report/BUILD-WINPE.md#interactive-winpe-gui) and the [WinPE image servicing guide](../../src-tauri/src/infrastructure/pxe/installer/BUILD-WINPE.md#service-an-existing-image-in-winpe).

## Apply updates while preparing a WIM

For browser operation, install the updated helper and check the worker in the
Windows servicing dialog. Choose **WIM file on worker** and **Add update package**.
Enter the folder and the ordered CAB/MSU filenames with trusted SHA-256 values.
Use **Dry Run** before committing. The worker advertises `wim_updates` and
accepts a dedicated `prepare-updated-wim` JSON command. An older helper cannot
silently skip the requested updates.

### Local CLI alternative

On the Windows servicing host, place trusted CAB or MSU updates next to
`updates.json`. Use an array in prerequisite order, with one object per
package. Replace the placeholder with the expected SHA-256 from a trusted
source. The manifest accepts up to 32 distinct filenames. Use only ASCII
letters, digits, dots, underscores and hyphens.

```json
[{"file":"kb-example.msu","sha256":"<64 hexadecimal characters>"}]
```

```powershell
.\diskless-windows-servicer.exe prepare C:\Images\install.wim C:\Drivers --index 1 --updates C:\Updates\updates.json
```

The helper checks all staged copies before mounting, runs DISM Add-Package
in manifest order, then injects drivers and prepares the SYSTEM hive. A dry
run discards the mount. For a reviewed backup copy, add `--commit` immediately
before `--updates`. Keep the manifest option last. Inspect the JSON result for
`update_packages`, `committed` and the boot plan. A package failure aborts
the transaction. This local option is unavailable on iSCSI and client volumes.
Use packages matching the Windows release, build and architecture.

## Prepare a reference PC

1. Run `diskless-windows-servicer-gui.exe` (or `diskless-windows-servicer.exe`
   with no arguments) on the Windows reference PC. The sidebar opens each page;
   Status stays visible below all of them. Use **Restart elevated**, or
   right-click the executable and choose **Run as administrator**. A server
   connection is not required for local preparation.
2. Extract the NIC vendor's signed driver package into a directory, enter it
   in **Driver directory** on **Drivers and reports**, and click **Install local NIC drivers**. Only
   network-class INFs are installed; Windows PnP performs signature checks.
   Reboot first if installation requests it.
3. On **Diskless boot**, click **Refresh boot adapters** and select the wired PCI Ethernet adapter
   that firmware/iPXE will use. USB, Wi-Fi, and virtual adapters are not offered.
4. Click **Preview preparation** to see the intended registry changes.
   Confirm the checkbox and click **Prepare for diskless boot** to apply them.
5. Keep the recovery-journal location shown in Status. Restart from the local
   disk, then shut Windows down fully. Capture/import that disk image using the
   server's existing image workflow. The client does not upload a live system disk.
6. Assign the image to a disposable server client and boot through PXE/iPXE
   with an iBFT iSCSI handoff. Check Windows boots, networking works, and the
   server sees the intended iSCSI session before wider deployment.

For clients with different NICs, collect their complete driver packages and
use the server's managed Windows image preparation to service the shared
image. Staging a package for an absent device with PnP does not establish an
early-boot binding for that hardware. Local preparation covers the selected
installed adapter, and does not claim universal hardware compatibility.

## Changes and recovery

Preparation reuses the server's boot policy planner. It enables early loading
for the selected NIC, iScsiPrt, NDIS, and TCP/IP; preserves existing NIC BootFlags;
adds the selected NIC's critical-device mapping; enables automatic MSiSCSI
service startup; allows a longer disk timeout; and disables Fast Startup.
It keeps Windows firewall/filter settings and driver signature enforcement.
It does not restart or disconnect the network adapter during preparation.

Before writing, the client saves each original registry value and its type to
`%ProgramData%\DisklessManager-BootBackup-<id>\registry-before.clixml`.
Only administrators and SYSTEM have access. An apply failure attempts to restore
all original values; rollback failures include the recovery-journal path.
Driver installation is separate and is not rolled back by this journal.

If the process or PC is interrupted during preparation, preserve that journal
and restore the affected values using their recorded `path`, `name`, `kind`,
`value`, and `existed` fields before retrying. Do not import the whole SYSTEM
hive of another PC. A journal is local recovery data, not an image to deploy.

## Command line

List adapters:

```powershell
.\diskless-windows-servicer.exe list-boot-nics
```

Preview using an `id` returned by that command (JSON escapes backslashes):

```powershell
@{ adapter_id = 'PCI\VEN_8086&DEV_100E\3&example'; apply = $false } |
    ConvertTo-Json -Compress | .\diskless-windows-servicer.exe prepare-client
```

Set `apply = $true` to perform the previewed operation. The client re-discovers
the adapter and rebuilds the plan before applying; it never accepts arbitrary
registry changes from the CLI. Omitting `apply` means preview.

## Check a Super Client before saving

Before saving a Windows Super Client session, run
`diskless-windows-servicer.exe check-boot-nic` on the Super Client after the
last driver change and before shutting it down. It checks the network boot
flag of the driver carrying the iSCSI system disk and uploads the observation
using the existing reporter configuration. The Save dialog shows the result
and its time. A set flag covers this one driver and setting. Confirm the updated
image boots on matching hardware before wider deployment.

## Persistent agent service

`service install` registers `DisklessManagerAgent` as a delayed automatic
LocalSystem service. The service uploads one client report at service start and
then every `report_interval_minutes` (default 360). This is separate from the
one-shot `DisklessManagerReporter` service that prepared images register.

```powershell
.\diskless-windows-servicer.exe service install --interval-minutes 360
.\diskless-windows-servicer.exe service start
.\diskless-windows-servicer.exe service status
.\diskless-windows-servicer.exe service stop
.\diskless-windows-servicer.exe service uninstall
```

The **Service** page of the graphical tool installs and controls it too.
Install and control the service from an elevated session. Run
`install-client.ps1` first so the client report configuration exists;
`service install` validates it before registering anything. The service reads
`%ProgramData%\Diskless Manager\service.json`; re-running `service install`
preserves values that the flags do not override. Set
`report_interval_minutes` to `0` for a single report at service start, and
`--no-report-on-start` to report only on the interval. Status and the last
report result are written to `service-status.json` beside the configuration;
report details go to `logs\client.log` and the Application event log.

Service mode refuses `installation_verification = true`, because that report
path can shut the machine down. Keep verification on the one-shot
`report-client` path.

## Screen sharing

On a diskless client, the boot reporter starts the `DisklessClientScreen`
service, which shows the screen on the server's Remote page, including the
sign-in screen. It works only from the installed location under Program Files.
The service also reports the computer's details and processor use, and shows
short messages from an administrator in a message box. Windows has no dependable
way to read the temperature without a vendor's driver, so it is not reported.
See [remote consoles](../../docs/architecture/REMOTE-CONSOLE.md#windows-client-console).

## Boot-stage program

`early-boot/` builds `diskless-early-boot.exe`, a separate native-subsystem
program with no dependencies. Windows runs it before services and the sign-in
screen to apply a diskless client's computer name and address. It cannot be
started from a desktop. See
[remote consoles](../../docs/architecture/REMOTE-CONSOLE.md#add-the-console-and-client-setup-to-an-image).

## Build and checks

```powershell
cargo build --release --locked --manifest-path tools\windows-servicer\early-boot\Cargo.toml
cargo test --locked --manifest-path tools\windows-servicer\early-boot\Cargo.toml
cargo build --release --locked --manifest-path tools\windows-servicer\Cargo.toml
cargo test --locked --manifest-path tools\windows-servicer\Cargo.toml
cargo clippy --locked --manifest-path tools\windows-servicer\Cargo.toml --all-targets --all-features -- -D warnings
```

The release executables are
`tools\windows-servicer\target\release\diskless-windows-servicer.exe` and
`tools\windows-servicer\target\release\diskless-windows-servicer-gui.exe`.
The console executable can run directly; the GUI executable opens the worker
window without exposing the CLI. The default build's GUI uses GPUI and needs a
full Windows desktop with D3D11 and DirectComposition. The `winpe` feature
builds the native WinPE dialog; use that binary in WinPE images.

The server hands `/srv/tftp/tools/windows-servicer/diskless-windows-servicer.exe`
to WinPE and to installed clients. WinPE has no Visual C++ runtime and no
graphics libraries, so the default build stops there with exit code
`-1073741515` (0xC0000135). Build that file with the WinPE dialog instead, as the
release does:

```powershell
$env:RUSTFLAGS = '-C target-feature=+crt-static'
cargo build --release --locked --manifest-path tools\windows-servicer\Cargo.toml --no-default-features --features service,winpe --target-dir tools\windows-servicer\target\winpe
```

`install-client.ps1` installs the console executable and configures optional
reporting to Diskless Manager; see
[reporter procedures](client-report/TESTING.md).
The registry planning tests use fake inventories. They do not modify the host.
Real driver installation, registry rollback, GUI behavior, and LAN boot require
the disposable Windows hardware procedure.

## Verifying a build

The GUI header shows the version, the UTC build date, and the SHA-256 of the
running executable; `diskless-windows-servicer.exe version` prints the version
and build date as JSON. Compare the checksum with the `SHA256SUMS.txt` attached
to the GitHub release before trusting a deployment. Releases are published from
tags shaped `release-vX.Y.Z` (for example `release-v1.0.0`), which build the
server archive, the Windows helper, and the Windows client bundle in GitHub
Actions.

## Reference investigation

The workflow was informed by static REA inspection of CCBoot's shipped client
and its published documentation. See [the evidence record](REA-NOTES.md).
The implementation uses this project's own boot policy and Windows tools;
no CCBoot executable, driver, or UI resource is included.
