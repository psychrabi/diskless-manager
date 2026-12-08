# Windows 11 PXE Image Builder

Run the GUI on Windows with PowerShell 7 and the Hyper-V PowerShell cmdlets available. Keep a local copy of [lan-ipxe](https://github.com/jm2/lan-ipxe) with its companion scripts.

From an elevated PowerShell window in this repository, run:

```powershell
pwsh -STA -File .\tools\win11-pxe\Build-Win11Pxe-Gui.ps1
```

1. Select `build_win11pxe.ps1` from the lan-ipxe checkout, a Windows 11 x64 ISO, and an output VHDX path.
2. Set the image index and virtual disk size. For local drivers, select one or more INF files or enter one extracted driver folder per line. Optional boot NIC GUIDs identify working adapters on this Windows host. Separate multiple GUIDs with commas.
3. Select **Build image**. The builder's output includes the path to its JSON report. Keep the GUI open while the builder works and detaches the disk.

The GUI passes the selected options through to the upstream builder. Its default unattended setup creates a passwordless local administrator with automatic logon. Validate cold boot on the intended hardware before using the image.
