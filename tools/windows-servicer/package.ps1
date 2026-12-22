# Package the Windows client bundle and the servicing helper artifact.
#
# Expects `cargo build --release --locked` to have run for both
# tools/windows-servicer/Cargo.toml and tools/windows-servicer/early-boot/Cargo.toml.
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
Copy-Item "$release/diskless-windows-servicer.exe", $earlyBoot, install.ps1 $staging

Write-Output 'Packaged target/diskless-windows-client.zip and target/servicer-artifact'
