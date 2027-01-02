# Package the Windows client bundle and the servicing helper artifact.
#
# Expects `cargo build --release --locked` to have run for both
# tools/windows-servicer/Cargo.toml and tools/windows-servicer/early-boot/Cargo.toml,
# and once more for the WinPE helper: static C runtime, `--no-default-features
# --features service,winpe --target-dir target/winpe`.
# Writes:
#   target/diskless-windows-client.zip  (helper, GUI, install scripts, docs)
#   target/servicer-artifact/           (diskless-windows-servicer.exe, diskless-early-boot.exe, install.ps1)
# CI and the release workflow both call this so they ship the same layout.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$release = 'target/release'
foreach ($exe in 'diskless-windows-servicer.exe', 'diskless-windows-servicer-gui.exe') {
    if (-not (Test-Path "$release/$exe")) { throw "missing build output $release/$exe" }
}
$earlyBoot = 'early-boot/target/release/diskless-early-boot.exe'
if (-not (Test-Path $earlyBoot)) { throw "missing build output $earlyBoot" }

$winpeHelper = 'target/winpe/release/diskless-windows-servicer.exe'
if (-not (Test-Path $winpeHelper)) { throw "missing build output $winpeHelper" }
# The servicing helper runs in WinPE, which does not start a program that needs
# these libraries (exit code 0xC0000135). Import names are plain ASCII.
$imports = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes((Resolve-Path $winpeHelper)))
foreach ($dll in 'VCRUNTIME140', 'MSVCP140', 'api-ms-win-crt-', 'dcomp.dll', 'd3d11.dll', 'dxgi.dll', 'dwmapi.dll') {
    if ($imports.IndexOf($dll, [StringComparison]::OrdinalIgnoreCase) -ge 0) { throw "$winpeHelper needs $dll, which WinPE does not have" }
}

$bundle = 'target/client-bundle'
Remove-Item -Recurse -Force $bundle -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path "$bundle/client-report" | Out-Null
Copy-Item "$release/diskless-windows-servicer.exe", "$release/diskless-windows-servicer-gui.exe" $bundle
Copy-Item install-client.ps1, uninstall-client.ps1, README.md, REA-NOTES.md $bundle
Copy-Item client-report/TESTING.md "$bundle/client-report"
Compress-Archive -Path "$bundle/*" -DestinationPath target/diskless-windows-client.zip -Force

$staging = 'target/servicer-artifact'
Remove-Item -Recurse -Force $staging -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $staging | Out-Null
Copy-Item $winpeHelper, $earlyBoot, install.ps1 $staging

Write-Output 'Packaged target/diskless-windows-client.zip and target/servicer-artifact'
