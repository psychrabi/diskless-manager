#Requires -Version 7.0
$ErrorActionPreference = 'Stop'

$gui = Join-Path $PSScriptRoot 'Build-Win11Pxe-Gui.ps1'
$tokens = $errors = $null
$ast = [Management.Automation.Language.Parser]::ParseFile($gui, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw ($errors -join [Environment]::NewLine) }
$launcher = $ast.Find({
    param($node)
    $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'New-BuildStartInfo'
}, $false)
. ([scriptblock]::Create($launcher.Extent.Text))

$folder = [IO.Directory]::CreateTempSubdirectory('pxe build ')
try {
    $builder = Join-Path $folder.FullName "mock builder's script.ps1"
    @'
param([string]$IsoPath, [long]$SizeBytes, [string[]]$DriverPath, [string[]]$BootAdapterGuid, [switch]$Updates)
@{ IsoPath = $IsoPath; SizeBytes = $SizeBytes; DriverPath = $DriverPath; BootAdapterGuid = $BootAdapterGuid; Updates = $Updates.IsPresent } |
    ConvertTo-Json -Compress
exit 17
'@ | Set-Content -LiteralPath $builder
    $options = @{
        IsoPath = 'C:\Windows images\Win 11 (x64).iso'
        SizeBytes = 128GB
        DriverPath = @('C:\drivers a\first.inf', "C:\driver's folder\second.inf")
        BootAdapterGuid = @('f8e8c679-afe0-4208-8dbc-7ea5f1fba2d9', '0eb0aab1-d7de-4ae7-a3bd-4ca88a876172')
        Updates = $true
    }
    $info = New-BuildStartInfo $builder $options
    $info.FileName = (Get-Process -Id $PID).Path
    $process = [Diagnostics.Process]::Start($info)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit(10000)) { $process.Kill(); throw 'Mock builder timed out.' }
        if ($process.ExitCode -ne 17) { throw "Unexpected exit code $($process.ExitCode). $($stderr.Result)" }
        $actual = $stdout.Result | ConvertFrom-Json -AsHashtable
        foreach ($key in $options.Keys) {
            if (($actual[$key] | ConvertTo-Json -Compress -AsArray) -cne
                ($options[$key] | ConvertTo-Json -Compress -AsArray)) {
                throw "Builder did not receive the expected value for $key."
            }
        }
    } finally { $process.Dispose() }
} finally { $folder.Delete($true) }
'Build launch test passed.'
