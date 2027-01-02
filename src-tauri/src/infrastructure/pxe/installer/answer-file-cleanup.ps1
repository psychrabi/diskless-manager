# Runs as SYSTEM in the installed Windows, once its first-run setup is over.
# SetupComplete.cmd is not used: it can run before the last setup pass has read
# the answer file, and Windows skips it for OEM product keys.
$ErrorActionPreference = 'Stop'
$Log = Join-Path $env:ProgramData 'Diskless Manager\answer-cleanup.log'
$Service = 'HKLM:\SYSTEM\CurrentControlSet\Services\DisklessAnswerCleanup'
$SetupKey = 'HKLM:\SYSTEM\Setup'
$Winlogon = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
function Test-SetupFinished {
    $Setup = Get-ItemProperty -LiteralPath $SetupKey
    $Image = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Setup\State'
    return $Setup.SystemSetupInProgress -eq 0 -and $Setup.OOBEInProgress -ne 1 -and
        $Image.ImageState -eq 'IMAGE_STATE_COMPLETE' -and
        -not (Get-Process -Name 'setup', 'windeploy', 'oobeldr', 'msoobe' -ErrorAction SilentlyContinue)
}
function Test-HoldsPassword([string]$Path) {
    # Every password element of an answer file ends this way. Without its zero
    # bytes, UTF-16 text reads like ASCII.
    $Stream = New-Object IO.FileStream($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, ([IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete))
    try {
        $Buffer = New-Object byte[] 1048576
        $Rest = ''
        while (($Read = $Stream.Read($Buffer, 0, $Buffer.Length)) -gt 0) {
            $Text = $Rest + [Text.Encoding]::GetEncoding(28591).GetString($Buffer, 0, $Read).Replace([string][char]0, '')
            if ($Text.IndexOf('Password>', [StringComparison]::OrdinalIgnoreCase) -ge 0) { return $true }
            $Rest = $Text.Substring([Math]::Max(0, $Text.Length - 8))
        }
        return $false
    } finally { $Stream.Dispose() }
}
# The only files that are ever removed: where the installer and Windows Setup
# write the answer file, and the setup logs, which go if they quote it.
$AnswerFiles = 'Panther\unattend.xml', 'Panther\unattend-original.xml', 'Panther\Unattend\unattend.xml', 'Panther\Unattend\unattend-original.xml'
$SetupLogs = 'Panther\setupact.log', 'Panther\setuperr.log', 'Panther\UnattendGC\setupact.log', 'Panther\UnattendGC\setuperr.log'
function Get-FixedFile([string]$Name) {
    # Plain is false if the path goes through a link, or the file has another name.
    $Path = $env:SystemRoot
    $Plain = $true
    foreach ($Part in $Name.Split('\')) {
        $Path = Join-Path $Path $Part
        try { $Attributes = [IO.File]::GetAttributes($Path) }
        catch [IO.FileNotFoundException], [IO.DirectoryNotFoundException] { return }
        if ($Attributes -band [IO.FileAttributes]::ReparsePoint) { return @{ Path = $Path; Plain = $false } }
    }
    if ((Get-Item -LiteralPath $Path -Force).LinkType) { $Plain = $false }
    return @{ Path = $Path; Plain = $Plain }
}
function Test-FixedName([string]$Value) {
    # A comparison of text: the registry never decides which file is opened.
    $Value = [Environment]::ExpandEnvironmentVariables($Value).Replace('/', '\')
    $Known = $AnswerFiles | ForEach-Object { "$env:SystemRoot\$_".Replace('/', '\') }
    return $Known -contains $Value
}
function Clear-AnswerFiles {
    # Returns whether a possible answer file was left alone. That is recorded
    # first, so a restart cannot forget it; the server then refuses the disk.
    $Refused = (Get-ItemProperty -LiteralPath $Service).Refused -eq 1
    $Named = (Get-ItemProperty -LiteralPath $SetupKey).UnattendFile
    $Files = @(foreach ($Name in $AnswerFiles + $SetupLogs) {
        $File = Get-FixedFile $Name
        if ($File -and ($Name -in $AnswerFiles -or -not $File.Plain -or (Test-HoldsPassword $File.Path))) { $File }
    })
    if (($Named -and -not (Test-FixedName $Named)) -or @($Files | Where-Object { -not $_.Plain }).Count -ne 0) {
        Set-ItemProperty -LiteralPath $Service -Name 'Refused' -Value 1 -Type DWord
        $Refused = $true
    }
    foreach ($File in $Files) { if ($File.Plain) { Remove-AnswerFile $File.Path } }
    if ($null -ne $Named) { Remove-ItemProperty -LiteralPath $SetupKey -Name 'UnattendFile' }
    return $Refused
}
function Remove-AnswerFile([string]$Path) {
    # Deleting alone leaves the content in the free space of the image.
    [IO.File]::SetAttributes($Path, 'Normal')
    $Stream = New-Object IO.FileStream($Path, [IO.FileMode]::Open, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try {
        $Zeros = New-Object byte[] ([int]$Stream.Length)
        $Stream.Write($Zeros, 0, $Zeros.Length)
        $Stream.Flush($true)
    } finally { $Stream.Dispose() }
    Remove-Item -LiteralPath $Path -Force
}
function Protect-AutoLogon([string]$Account) {
    # Windows keeps the sign-in password readable in the registry. Move it to
    # the protected LSA store, and remove the limit on the number of sign-ins.
    $Plain = (Get-ItemProperty -LiteralPath $Winlogon).DefaultPassword
    if ($Plain) {
        Add-Type -TypeDefinition @"
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class DisklessLsa {
    [StructLayout(LayoutKind.Sequential)]
    struct Text { public ushort Length; public ushort MaximumLength; [MarshalAs(UnmanagedType.LPWStr)] public string Buffer; }
    [StructLayout(LayoutKind.Sequential)]
    struct Attributes { public int Length; public IntPtr Root; public IntPtr Name; public uint Flags; public IntPtr Descriptor; public IntPtr Quality; }
    [DllImport("advapi32.dll")] static extern uint LsaOpenPolicy(IntPtr system, ref Attributes attributes, uint access, out IntPtr policy);
    [DllImport("advapi32.dll")] static extern uint LsaStorePrivateData(IntPtr policy, ref Text key, ref Text data);
    [DllImport("advapi32.dll")] static extern uint LsaClose(IntPtr policy);
    [DllImport("advapi32.dll")] static extern int LsaNtStatusToWinError(uint status);
    static Text Make(string value) {
        return new Text { Length = (ushort)(value.Length * 2), MaximumLength = (ushort)(value.Length * 2 + 2), Buffer = value };
    }
    static void Check(uint status) { if (status != 0) throw new Win32Exception(LsaNtStatusToWinError(status)); }
    public static void Store(string name, string value) {
        Attributes attributes = new Attributes { Length = Marshal.SizeOf(typeof(Attributes)) };
        IntPtr policy;
        Check(LsaOpenPolicy(IntPtr.Zero, ref attributes, 0x20, out policy));
        try { Text key = Make(name); Text data = Make(value); Check(LsaStorePrivateData(policy, ref key, ref data)); }
        finally { LsaClose(policy); }
    }
}
"@
        [DisklessLsa]::Store('DefaultPassword', $Plain)
    }
    Set-ItemProperty -LiteralPath $Winlogon -Name 'DefaultUserName' -Value $Account
    # The computer name differs per client, so the account is always local.
    Set-ItemProperty -LiteralPath $Winlogon -Name 'DefaultDomainName' -Value '.'
    Set-ItemProperty -LiteralPath $Winlogon -Name 'AutoAdminLogon' -Value '1'
}
# Setup must stay finished for half a minute before anything is removed.
$Finished = 0
while ($Finished -lt 6) {
    try { if (Test-SetupFinished) { $Finished++ } else { $Finished = 0 } } catch { $Finished = 0 }
    Start-Sleep -Seconds 5
}
while ($true) {
    try {
        $Settings = Get-ItemProperty -LiteralPath $Service
        if (-not (Get-LocalUser | Where-Object { $_.Name -eq $Settings.Account })) { throw 'Windows Setup did not create the local account' }
        if ($Settings.AutoLogon -eq 1) { Protect-AutoLogon $Settings.Account }
        foreach ($Name in @('DefaultPassword', 'AutoLogonCount')) {
            if ((Get-Item -LiteralPath $Winlogon).GetValueNames() -contains $Name) { Remove-ItemProperty -LiteralPath $Winlogon -Name $Name }
        }
        $Refused = Clear-AnswerFiles
        Write-VolumeCache -DriveLetter $env:SystemDrive.Substring(0, 1)
        break
    } catch {
        try { "$(Get-Date -Format s) $($_.Exception.Message)" | Add-Content -LiteralPath $Log } catch { Write-Warning 'Could not write the cleanup log' }
        Start-Sleep -Seconds 15
    }
}
# Only now may Windows report its boot, which shuts it down.
Set-Service -Name 'DisklessManagerReporter' -StartupType Automatic
if ($Refused) {
    # Keeps the record for the server, which checks the disk before it publishes it.
    Set-Service -Name 'DisklessAnswerCleanup' -StartupType Disabled
} else { & "$env:SystemRoot\System32\sc.exe" delete DisklessAnswerCleanup | Out-Null }
Remove-Item -LiteralPath $PSCommandPath -Force
Start-Service -Name 'DisklessManagerReporter'
