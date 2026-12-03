# Building the WinPE inventory image (opt-in, Windows ADK required)

The inventory image (`boot-inventory.wim`) is built by the administrator with
the Windows ADK. No generated WinPE image is committed to this repository.

## Prerequisites

- Windows 10/11 machine with the Windows ADK and WinPE add-on installed.
- The Diskless Manager server address (the inventory POSTs to the enrollment
  listener on port 4237).
- `wimboot` served by the boot server (unchanged from normal provisioning).

## Build steps

Build the headless helper with a static CRT. In PowerShell on the ADK machine,
from the repository root, run:

```powershell
rustup target add x86_64-pc-windows-msvc
$env:RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --locked --release --manifest-path tools/windows-servicer/Cargo.toml --target x86_64-pc-windows-msvc --no-default-features --features winpe
```

Use the resulting `tools/windows-servicer/target/x86_64-pc-windows-msvc/release/diskless-windows-servicer.exe`.
The inventory image uses base WinPE and the client NIC driver. Its runtime does
not require Windows PowerShell or the optional WMI packages.

```powershell
# 1. Stage a WinPE working set (amd64 example).
copype amd64 C:\WinPE_amd64

# 2. Mount the image.
Dism /Mount-Image /ImageFile:C:\WinPE_amd64\media\sources\boot.wim /Index:1 /MountDir:C:\WinPE_amd64\mount

# 3. Add the client NIC driver. WinPE's inbox drivers do not cover virtio
#     (QEMU/KVM) NICs, so without this the image boots with no network and
#     the inventory POST can never reach the server. Use the same driver
#     package the catalog serves to clients.
Dism /Add-Driver /Image:C:\WinPE_amd64\mount /Driver:C:\drivers\NetKVM\w10\amd64 /Recurse

# 4. Stage the headless helper and startup file.
Copy-Item tools\windows-servicer\target\x86_64-pc-windows-msvc\release\diskless-windows-servicer.exe C:\WinPE_amd64\mount\Windows\System32\
Copy-Item tools\windows-servicer\client-report\winpe-startnet.cmd C:\WinPE_amd64\mount\Windows\System32\startnet.cmd

# 5. Bake the server address as host:port of the enrollment listener.
"192.168.1.250:4237" | Set-Content C:\WinPE_amd64\mount\Windows\System32\diskless-server.txt -NoNewline

# 6. Commit and serve as boot-inventory.wim next to the install boot.wim.
Dism /Unmount-Image /MountDir:C:\WinPE_amd64\mount /Commit
Copy-Item C:\WinPE_amd64\media\sources\boot.wim D:\boot-inventory.wim
```

Notes:

- `diskless-server.txt` holds `host:port` of the enrollment listener
  (default port 4237). It carries no credential: the inventory record stays
  pending until the client is assigned, and matching uses hardware IDs.
- Keep this image separate from the install `boot.wim`: its `startnet.cmd`
  always reboots after reporting, so a client can never stall in WinPE.
- The reporter selects the one physical adapter Windows routes to the
  inventory server and maps it by PnP device ID. It fails closed if that route
  cannot be mapped uniquely, and retries the inventory POST three times before
  rebooting.
- Verify on the designated disposable test client only: request an inventory
  boot for its record, confirm the `windows_nic_inventory` row appears, and
  confirm the next boot returns to the normal menu.
- For an existing inventory WIM, rebuild from a clean WinPE working set and
  publish the updated WIM after the disposable-client check. Compare the
  extracted helper checksum with the build to catch stale copies.
