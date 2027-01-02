# Tests the file handling of answer-file-cleanup.ps1. Runs on Linux too, where a
# folder stands for the Windows drive and a symbolic link for a reparse point.
$ErrorActionPreference = 'Stop'
$Errors = $null
$Tree = [Management.Automation.Language.Parser]::ParseFile((Join-Path $PSScriptRoot 'answer-file-cleanup.ps1'), [ref]$null, [ref]$Errors)
if ($Errors.Count) { throw $Errors[0].Message }
foreach ($Function in $Tree.FindAll({ $args[0] -is [Management.Automation.Language.FunctionDefinitionAst] }, $false)) {
    . ([scriptblock]::Create($Function.Extent.Text))
}
foreach ($List in $Tree.EndBlock.Statements | Where-Object { $_.Extent.Text -match '^\$(AnswerFiles|SetupLogs) = ' }) {
    . ([scriptblock]::Create($List.Extent.Text))
}
$script:Failed = 0
function Assert([string]$What, [bool]$Condition) {
    if (-not $Condition) { $script:Failed++; Write-Host "FAILED: $What" }
}
# The registry, as two tables.
$Service = 'service'; $SetupKey = 'setup'
function Get-ItemProperty([string]$LiteralPath) { [pscustomobject]$script:Registry[$LiteralPath] }
function Set-ItemProperty([string]$LiteralPath, [string]$Name, $Value, $Type) { $script:Registry[$LiteralPath][$Name] = $Value }
function Remove-ItemProperty([string]$LiteralPath, [string]$Name) { $script:Registry[$LiteralPath].Remove($Name) }

$Base = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid())
$Root = Join-Path $Base 'drive'
$Other = Join-Path $Base 'other'
function Write-File([string]$Path, [string]$Text, $Encoding = [Text.Encoding]::ASCII) {
    New-Item -ItemType Directory -Path (Split-Path $Path) -Force | Out-Null
    [IO.File]::WriteAllText($Path, $Text, $Encoding)
}
try {
    $env:SystemDrive = $Root; $env:SystemRoot = "$Root/Windows"
    $Panther = "$Root/Windows/Panther"
    $System = "$Root/Windows/System32/drivers/disk.sys"
    # Each case: what the registry names, and whether the disk must be refused.
    $Cases = [ordered]@{
        'nothing'         = $null, $false
        'fixed'           = '%SystemRoot%\Panther\unattend.xml', $false
        'fixed, any case' = "$Root\windows\PANTHER/Unattend\Unattend.xml", $false
        'system file'     = '%SystemRoot%\System32\drivers\disk.sys', $true
        'setup log'       = '%SystemRoot%\Panther\setupact.log', $true
        'dots'            = '%SystemRoot%\Panther\..\System32\drivers\disk.sys', $true
        'other volume'    = 'D:\unattend.xml', $true
        'network'         = '\\server\share\unattend.xml', $true
        'device'          = '\\?\C:\Windows\Panther\unattend.xml', $true
        'hard link'       = $null, $true
        'linked file'     = $null, $true
        'linked folder'   = $null, $true
    }
    foreach ($Case in $Cases.Keys) {
        $Named, $Expected = $Cases[$Case]
        if (Test-Path $Base) { Remove-Item -LiteralPath $Base -Recurse -Force }
        Write-File $System 'a driver with Password> in it'
        Write-File "$Other/unattend.xml" 'not ours'
        Write-File "$Root/unattend.xml" 'from the media'
        Write-File "$Panther/unattend.xml" 'x'
        Write-File "$Panther/unattend-original.xml" 'x'
        Write-File "$Panther/setupact.log" (('a' * 1048571) + '</Password>')
        Write-File "$Panther/setuperr.log" 'Password policy'
        Write-File "$Panther/UnattendGC/setupact.log" '<Password>x</Password>' ([Text.Encoding]::Unicode)
        Write-File "$Panther/other.xml" '<Password>x</Password>'
        $Kept = @("$Panther/other.xml", "$Panther/setuperr.log", "$Root/unattend.xml", "$Other/unattend.xml", $System)
        $Gone = @("$Panther/unattend.xml", "$Panther/unattend-original.xml", "$Panther/setupact.log", "$Panther/UnattendGC/setupact.log")
        if ($Case -eq 'hard link') {
            New-Item -ItemType HardLink -Path "$Panther/Unattend/unattend.xml" -Target $System -Force | Out-Null
        } elseif ($Case -eq 'linked file') {
            New-Item -ItemType SymbolicLink -Path "$Panther/Unattend/unattend.xml" -Target $System -Force | Out-Null
        } elseif ($Case -eq 'linked folder') {
            New-Item -ItemType SymbolicLink -Path "$Panther/Unattend" -Target $Other | Out-Null
        } else { Write-File "$Panther/Unattend/unattend.xml" 'x'; $Gone += "$Panther/Unattend/unattend.xml" }
        $Before = $Kept | ForEach-Object { [IO.File]::ReadAllText($_) }
        $script:Registry = @{ service = @{ Account = 'lab' }; setup = @{} }
        if ($Named) { $Registry.setup.UnattendFile = $Named }

        $Refused = Clear-AnswerFiles

        Assert "${Case}: result" ($Refused -is [bool] -and $Refused -eq $Expected)
        Assert "${Case}: recorded" ($Registry.service.ContainsKey('Refused') -eq $Expected)
        Assert "${Case}: pointer is gone" (-not $Registry.setup.ContainsKey('UnattendFile'))
        foreach ($Path in $Gone) { Assert "${Case}: $Path is gone" (-not [IO.File]::Exists($Path)) }
        $After = $Kept | ForEach-Object { if ([IO.File]::Exists($_)) { [IO.File]::ReadAllText($_) } else { 'missing' } }
        Assert "${Case}: other files are unchanged" (($Before -join '|') -ceq ($After -join '|'))
        # A restart between the steps finds no pointer, but the record.
        Assert "${Case}: repeated" ((Clear-AnswerFiles) -eq $Expected)
    }
} finally { Remove-Item -LiteralPath $Base -Recurse -Force }
if ($script:Failed) { exit 1 }
Write-Host 'answer-file-cleanup: all checks passed'
